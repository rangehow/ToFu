//! JSON-lines client for the live Rust `tofu-mcp-host` binary (`tofu_mcp::host`
//! protocol) used by `mcp_call` and `command_control_v1`'s `mcp_reconcile`.
//!
//! Wire protocol (`packages/tofu-mcp/src/host.rs`):
//! - Request line on stdin: `{"id": <u64>, "method": "...", "params": {...}}`
//! - Cancel line on stdin: `{"id": <u64>, "method": "cancel", "params": {"id": "<req_id>"}}`
//! - Response line on stdout: `{"id": <u64>, "result": ...}` or
//!   `{"id": <u64>, "error": {"kind": "...", "message": "..."}}`
//! - Notifications on stdout: `{"method": "audit"|"log", "params": {...}}`
//! - Host callbacks on stdout: `{"call": <id>, "method": "...", "params": {...}}`
//!   answered with `{"reply": <id>, "result": ...}` or `{"reply": <id>, "error": ...}`
//! - EOF on stdin disconnects every server cleanly and exits `tofu-mcp-host`.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, TryLockError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;

use crate::engine::cancel::CancelToken;
use crate::engine::ports::{
    McpCatalogTailNotice, PreparedHumanGuidance, ToolEventPublisher, ToolPort, WorkingFactInput,
};
use crate::engine::types::{EffectClass, MessageImage, ToolCall, ToolRun};

use super::command::{scrubbed_child_environment, COMMAND_POLL_MS, REAP_GRACE_MS};
use super::command_background::{wait_child_for_reap_grace, JoinableTask};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCallError {
    pub kind: String,
    pub message: String,
}

impl McpCallError {
    pub fn new(kind: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            kind: kind.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for McpCallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.kind, self.message)
    }
}

impl std::error::Error for McpCallError {}

type PendingSlot = Arc<(Mutex<Option<Result<Value, McpCallError>>>, Condvar)>;

#[derive(Default)]
struct CancelQueue {
    pending: VecDeque<Value>,
    closed: bool,
}

type SharedCancelQueue = Arc<(Mutex<CancelQueue>, Condvar)>;

fn new_cancel_queue() -> SharedCancelQueue {
    Arc::new((Mutex::new(CancelQueue::default()), Condvar::new()))
}

fn enqueue_cancel_message(queue: &SharedCancelQueue, msg: Value) {
    let (lock, cv) = &**queue;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if !guard.closed {
        guard.pending.push_back(msg);
        cv.notify_one();
    }
}

fn close_cancel_queue(queue: &SharedCancelQueue) {
    let (lock, cv) = &**queue;
    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    guard.closed = true;
    guard.pending.clear();
    cv.notify_all();
}

fn spawn_cancel_writer<W: Write + Send + 'static>(
    stdin: Arc<Mutex<Option<W>>>,
    queue: SharedCancelQueue,
    closed: Arc<AtomicBool>,
) -> JoinableTask<()> {
    JoinableTask::spawn(move || {
        let (lock, cv) = &*queue;
        loop {
            let msg = {
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                while guard.pending.is_empty() && !guard.closed {
                    guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                if guard.closed {
                    return;
                }
                guard.pending.pop_front()
            };
            let Some(msg) = msg else {
                continue;
            };
            if closed.load(Ordering::SeqCst) {
                return;
            }
            if write_json_line_to(&stdin, &msg).is_err() {
                return;
            }
        }
    })
}

struct LiveProcess {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Mutex<Option<Child>>,
    reader: Mutex<Option<JoinableTask<()>>>,
    cancel_queue: SharedCancelQueue,
    cancel_writer: Mutex<Option<JoinableTask<()>>>,
    pending: Arc<Mutex<HashMap<u64, PendingSlot>>>,
    closed: Arc<AtomicBool>,
}

struct NativeNetworkLaunch {
    owner: u64,
    config_dir: PathBuf,
    storage_config: Option<PathBuf>,
}

fn read_saved_server_rows(launch: &NativeNetworkLaunch) -> Option<serde_json::Map<String, Value>> {
    let path = launch
        .config_dir
        .join("mcp_servers")
        .join(format!("{}.json", launch.owner));
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    match options.open(path) {
        Ok(file) => {
            let meta = file.metadata().ok()?;
            let limit = MAX_FRAME_BODY_BYTES as u64;
            if !meta.is_file() || meta.len() > limit {
                return None;
            }
            let mut buf = Vec::new();
            file.take(limit.saturating_add(1))
                .read_to_end(&mut buf)
                .ok()?;
            if buf.len() > MAX_FRAME_BODY_BYTES {
                return None;
            }
            serde_json::from_slice(&buf).ok()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(serde_json::Map::new()),
        _ => None,
    }
}

fn saved_server_enabled(row: &Value) -> Option<bool> {
    let config = row.as_object()?;
    config.get("enabled").map_or(Some(true), Value::as_bool)
}

/// Structured MCP `notifications/progress` update delivered by `tofu-mcp-host`.
#[derive(Debug, Clone, PartialEq)]
pub struct McpProgressEvent {
    pub owner_user_id: Option<u64>,
    pub server: String,
    pub progress_token: Value,
    pub progress: f64,
    pub total: Option<f64>,
    pub message: Option<String>,
}

/// Structured MCP server notification (`resources/list_changed`,
/// `resources/updated`, `prompts/list_changed`, etc.).
#[derive(Debug, Clone, PartialEq)]
pub struct McpServerNotification {
    pub owner_user_id: Option<u64>,
    pub server: String,
    pub notification: String,
    pub data: Value,
}

/// One live `notifications/tools/list_changed` catalog update record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCatalogChange {
    pub generation: u64,
    pub server: String,
    pub server_generation: u64,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

/// Aggregated mid-turn MCP tool catalog delta since a caller's last observed generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpCatalogDelta {
    pub generation: u64,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

impl McpCatalogDelta {
    /// Compact, append-only tail notice text injected at the end of message
    /// history so the Round-0 static system prompt and wire `tools` prefix stay
    /// 100% byte-identical for prompt KV caches.
    pub fn format_tail_notice(&self) -> String {
        let mut lines = vec![format!(
            "[MCP tool catalog updated (mcp_catalog_generation={})]",
            self.generation
        )];
        if !self.added.is_empty() {
            lines.push(format!("Added: {}", self.added.join(", ")));
        }
        if !self.removed.is_empty() {
            lines.push(format!("Removed: {}", self.removed.join(", ")));
        }
        if !self.changed.is_empty() {
            lines.push(format!("Changed: {}", self.changed.join(", ")));
        }
        lines.push(
            "Use `search_tools` to inspect updated MCP tool schemas or invoke them directly by namespaced name / `mcp_call`."
                .into(),
        );
        lines.join("\n")
    }

    pub fn into_tail_notice(self) -> McpCatalogTailNotice {
        let text = self.format_tail_notice();
        McpCatalogTailNotice {
            generation: self.generation,
            added: self.added,
            removed: self.removed,
            changed: self.changed,
            text,
        }
    }
}

/// Callback invoked when an MCP server issues `elicitation/create`.
pub type ElicitationHandler = Arc<dyn Fn(Value) -> Value + Send + Sync>;

/// RAII guard that unbinds an MCP elicitation handler when a Turn finishes.
pub struct ElicitationHandlerGuard {
    slot: Arc<Mutex<Option<(u64, ElicitationHandler)>>>,
    id: u64,
}

impl Drop for ElicitationHandlerGuard {
    fn drop(&mut self) {
        let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
        if guard.as_ref().is_some_and(|(id, _)| *id == self.id) {
            *guard = None;
        }
    }
}

#[derive(Default)]
struct LiveCatalogState {
    owner_generation: HashMap<u64, u64>,
    server_generations: HashMap<(u64, String), u64>,
    live_tool_defs: HashMap<u64, Vec<Value>>,
    change_log: HashMap<u64, Vec<McpCatalogChange>>,
    progress_events: Vec<McpProgressEvent>,
    server_notifications: Vec<McpServerNotification>,
}

type ProgressListener = Arc<dyn Fn(McpProgressEvent) + Send + Sync>;
type NotificationListener = Arc<dyn Fn(McpServerNotification) + Send + Sync>;

/// Thread-safe, demand-spawned JSON-lines client to `tofu-mcp-host`.
/// Supports unlimited concurrent in-flight MCP calls and cooperative cancellation.
pub struct McpHostClient {
    binary: PathBuf,
    native_network: Option<NativeNetworkLaunch>,
    next_id: AtomicU64,
    next_handler_id: AtomicU64,
    process: Mutex<Option<Arc<LiveProcess>>>,
    /// Per-owner cached set of explicitly verified read-only MCP tool names.
    /// Absent or unverified tools ALWAYS default to `EffectClass::Mutating`.
    read_only_tools: Arc<Mutex<HashMap<u64, HashSet<String>>>>,
    /// Monotonic per-(owner, server) catalog generations, live tool definitions,
    /// and forwarded progress/resource/prompt notifications.
    live_catalog: Arc<Mutex<LiveCatalogState>>,
    /// Active interactive elicitation handler (absent when unattended/headless).
    elicitation_handler: Arc<Mutex<Option<(u64, ElicitationHandler)>>>,
    progress_listener: Arc<Mutex<Option<ProgressListener>>>,
    notification_listener: Arc<Mutex<Option<NotificationListener>>>,
}

impl McpHostClient {
    pub fn new(binary: PathBuf) -> Arc<Self> {
        Self::with_launch(binary, None)
    }

    pub fn with_native_network(binary: PathBuf, owner: u64, config_dir: PathBuf) -> Arc<Self> {
        Self::with_launch(
            binary,
            Some(NativeNetworkLaunch {
                owner,
                config_dir,
                storage_config: None,
            }),
        )
    }

    pub fn with_native_channels(
        binary: PathBuf,
        owner: u64,
        config_dir: PathBuf,
        storage_config: PathBuf,
    ) -> Arc<Self> {
        Self::with_launch(
            binary,
            Some(NativeNetworkLaunch {
                owner,
                config_dir,
                storage_config: Some(storage_config),
            }),
        )
    }

    fn with_launch(binary: PathBuf, native_network: Option<NativeNetworkLaunch>) -> Arc<Self> {
        Arc::new(Self {
            binary,
            native_network,
            next_id: AtomicU64::new(1),
            next_handler_id: AtomicU64::new(1),
            process: Mutex::new(None),
            read_only_tools: Arc::new(Mutex::new(HashMap::new())),
            live_catalog: Arc::new(Mutex::new(LiveCatalogState::default())),
            elicitation_handler: Arc::new(Mutex::new(None)),
            progress_listener: Arc::new(Mutex::new(None)),
            notification_listener: Arc::new(Mutex::new(None)),
        })
    }

    /// Discover a compiled `tofu-mcp-host` binary from an explicit path or
    /// standard workspace/PATH locations without introducing unregistered env knobs.
    pub fn discover_binary(explicit: Option<&Path>, repo_hint: Option<&Path>) -> Option<PathBuf> {
        if let Some(path) = explicit {
            return is_executable_file(path).then(|| path.to_path_buf());
        }
        // Prefer the sibling binary next to the running `tofu-engine`/`tofu-server`
        // executable so production release builds are never hijacked by a stale
        // `target/debug/tofu-mcp-host` inside the checkout.
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                for name in [
                    "tofu-mcp-host".to_owned(),
                    format!("tofu-mcp-host{}", std::env::consts::EXE_SUFFIX),
                ] {
                    let candidate = dir.join(name);
                    if is_executable_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
        }
        if let Some(root) = repo_hint {
            for rel in ["target/release/tofu-mcp-host", "target/debug/tofu-mcp-host"] {
                let candidate = root.join(rel);
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
                let candidate = root.join(format!("{rel}{}", std::env::consts::EXE_SUFFIX));
                if is_executable_file(&candidate) {
                    return Some(candidate);
                }
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                for name in [
                    "tofu-mcp-host".to_owned(),
                    format!("tofu-mcp-host{}", std::env::consts::EXE_SUFFIX),
                ] {
                    let candidate = dir.join(name);
                    if is_executable_file(&candidate) {
                        return Some(candidate);
                    }
                }
            }
        }
        None
    }

    pub fn binary_path(&self) -> &Path {
        &self.binary
    }

    pub(crate) fn has_native_network(&self, owner: u64) -> bool {
        self.native_network
            .as_ref()
            .is_some_and(|launch| launch.owner == owner)
    }

    /// Bind an interactive elicitation handler for the lifetime of the returned
    /// guard. When no handler is bound (unattended/headless), `elicitation.create`
    /// callbacks immediately return `{"action": "decline"}` without hanging.
    pub fn bind_elicitation_handler(&self, handler: ElicitationHandler) -> ElicitationHandlerGuard {
        let id = self.next_handler_id.fetch_add(1, Ordering::Relaxed);
        *self
            .elicitation_handler
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some((id, handler));
        ElicitationHandlerGuard {
            slot: Arc::clone(&self.elicitation_handler),
            id,
        }
    }

    pub fn set_progress_listener(&self, listener: Option<ProgressListener>) {
        *self
            .progress_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = listener;
    }

    pub fn set_notification_listener(&self, listener: Option<NotificationListener>) {
        *self
            .notification_listener
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = listener;
    }

    pub fn drain_progress_events(&self) -> Vec<McpProgressEvent> {
        let mut state = self.live_catalog.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.progress_events)
    }

    pub fn drain_server_notifications(&self) -> Vec<McpServerNotification> {
        let mut state = self.live_catalog.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.server_notifications)
    }

    /// Monotonic overall MCP tool catalog generation observed for `owner_user_id`.
    pub fn catalog_generation(&self, owner_user_id: u64) -> u64 {
        self.live_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owner_generation
            .get(&owner_user_id)
            .copied()
            .unwrap_or(0)
    }

    /// Monotonic per-`(owner, server)` MCP tool catalog generation.
    pub fn server_catalog_generation(&self, owner_user_id: u64, server: &str) -> u64 {
        self.live_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_generations
            .get(&(owner_user_id, server.to_owned()))
            .copied()
            .unwrap_or(0)
    }

    /// Cached live OpenAI tool defs populated by `notifications/tools/list_changed`, if any.
    pub fn cached_live_openai_tool_defs(&self, owner_user_id: u64) -> Option<Vec<Value>> {
        self.live_catalog
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .live_tool_defs
            .get(&owner_user_id)
            .map(|defs| {
                defs.iter()
                    .map(crate::schema::inline_tool_definition_defs)
                    .collect()
            })
    }

    /// Aggregate all catalog changes for `owner_user_id` strictly newer than
    /// `since_generation`. Returns `None` if no live catalog update occurred.
    pub fn catalog_delta_since(
        &self,
        owner_user_id: u64,
        since_generation: u64,
    ) -> Option<McpCatalogDelta> {
        let state = self.live_catalog.lock().unwrap_or_else(|e| e.into_inner());
        let current = state
            .owner_generation
            .get(&owner_user_id)
            .copied()
            .unwrap_or(0);
        if current <= since_generation {
            return None;
        }
        let mut added = BTreeSet::new();
        let mut removed = BTreeSet::new();
        let mut changed = BTreeSet::new();
        if let Some(entries) = state.change_log.get(&owner_user_id) {
            for entry in entries.iter().filter(|e| e.generation > since_generation) {
                for name in &entry.added {
                    removed.remove(name);
                    added.insert(name.clone());
                }
                for name in &entry.removed {
                    added.remove(name);
                    changed.remove(name);
                    removed.insert(name.clone());
                }
                for name in &entry.changed {
                    if !added.contains(name) {
                        changed.insert(name.clone());
                    }
                }
            }
        }
        Some(McpCatalogDelta {
            generation: current,
            added: added.into_iter().collect(),
            removed: removed.into_iter().collect(),
            changed: changed.into_iter().collect(),
        })
    }

    /// Apply a live catalog update (invoked automatically on `mcp_catalog_changed`
    /// notifications from `tofu-mcp-host`, and directly usable in tests).
    #[allow(clippy::too_many_arguments)]
    pub fn record_live_catalog_update(
        &self,
        owner_user_id: u64,
        server: &str,
        generation: u64,
        server_generation: u64,
        added: Vec<String>,
        removed: Vec<String>,
        changed: Vec<String>,
        all_openai_defs: Option<Vec<Value>>,
        read_only_tools: Option<HashSet<String>>,
    ) {
        apply_live_catalog_update(
            &self.live_catalog,
            &self.read_only_tools,
            owner_user_id,
            server,
            generation,
            server_generation,
            added,
            removed,
            changed,
            all_openai_defs,
            read_only_tools,
        );
    }

    /// Record verified read-only MCP tools for `owner_user_id` (e.g. from `tool_safety`).
    pub fn set_verified_read_only_tools(&self, owner_user_id: u64, names: HashSet<String>) {
        self.read_only_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner_user_id, names);
    }

    /// Fail-closed check: only explicitly verified read-only tools skip the
    /// durable `tool_effect` intent barrier.
    pub fn is_tool_read_only(&self, owner_user_id: u64, name: &str) -> bool {
        self.read_only_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner_user_id)
            .is_some_and(|set| set.contains(name))
    }

    fn ensure_started(&self) -> Result<Arc<LiveProcess>, McpCallError> {
        let mut slot = self.process.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = slot.as_ref() {
            if !existing.closed.load(Ordering::SeqCst) {
                return Ok(Arc::clone(existing));
            }
        }
        if !is_executable_file(&self.binary) {
            return Err(McpCallError::new(
                "unavailable",
                format!(
                    "tofu-mcp-host binary is not executable: {}",
                    self.binary.display()
                ),
            ));
        }

        let mut cmd = Command::new(&self.binary);
        if let Some(launch) = &self.native_network {
            cmd.arg("--native-network-owner")
                .arg(launch.owner.to_string())
                .arg("--native-network-config")
                .arg(&launch.config_dir);
            if let Some(storage_config) = &launch.storage_config {
                cmd.arg("--channel-storage-config").arg(storage_config);
            }
        }
        cmd.env_clear()
            .envs(scrubbed_child_environment())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: async-signal-safe session/OOM isolation for MCP host child.
            unsafe {
                cmd.pre_exec(super::command::apply_child_work_process_isolation);
            }
        }

        let mut child = cmd.spawn().map_err(|err| {
            McpCallError::new(
                "unavailable",
                format!("failed spawning tofu-mcp-host: {err}"),
            )
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpCallError::new("unavailable", "tofu-mcp-host stdin unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpCallError::new("unavailable", "tofu-mcp-host stdout unavailable"))?;

        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let pending: Arc<Mutex<HashMap<u64, PendingSlot>>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let reader_stdin = Arc::clone(&stdin);
        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let reader_live = Arc::clone(&self.live_catalog);
        let reader_read_only = Arc::clone(&self.read_only_tools);
        let reader_elicitation = Arc::clone(&self.elicitation_handler);
        let reader_progress = Arc::clone(&self.progress_listener);
        let reader_notifications = Arc::clone(&self.notification_listener);
        let default_owner = self.native_network.as_ref().map(|launch| launch.owner);

        let reader = JoinableTask::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(Ok(line)) = lines.next() {
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if let Some(call_id) = msg.get("call").cloned() {
                    let method = msg["method"].as_str().unwrap_or_default();
                    if method == "elicitation.create" {
                        let handler = reader_elicitation
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .as_ref()
                            .map(|(_, h)| Arc::clone(h));
                        if let Some(handler) = handler {
                            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                            let reply_stdin = Arc::clone(&reader_stdin);
                            thread::spawn(move || {
                                let answer = handler(params);
                                let reply = json!({
                                    "reply": call_id,
                                    "result": answer,
                                });
                                let _ = write_json_line(&reply_stdin, &reply);
                            });
                        } else {
                            // Unattended / headless: cleanly decline immediately instead of hanging.
                            let reply = json!({
                                "reply": call_id,
                                "result": {"action": "decline"},
                            });
                            let _ = write_json_line(&reader_stdin, &reply);
                        }
                        continue;
                    }
                    // An older child must not interpret a missing network callback
                    // as standalone permission to connect directly.
                    let is_network = method.starts_with("network.");
                    let kind = if is_network { "error" } else { "unavailable" };
                    let reply = json!({
                        "reply": call_id,
                        "error": {
                            "kind": kind,
                            "message": "callback handler not bound in resident host"
                        }
                    });
                    let _ = write_json_line(&reader_stdin, &reply);
                    continue;
                }
                // Notifications (`mcp_catalog_changed`, `mcp_progress`, `mcp_notification`, `audit`, `log`)
                // carry `method` without `id`.
                if let Some(method) = msg.get("method").and_then(Value::as_str) {
                    if msg.get("id").is_none() {
                        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
                        handle_host_notification(
                            method,
                            &params,
                            default_owner,
                            &reader_live,
                            &reader_read_only,
                            &reader_progress,
                            &reader_notifications,
                        );
                        continue;
                    }
                }
                let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let outcome = if let Some(err) = msg.get("error").and_then(Value::as_object) {
                    let kind = err
                        .get("kind")
                        .and_then(Value::as_str)
                        .unwrap_or("error")
                        .to_owned();
                    let message = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("MCP host error")
                        .to_owned();
                    Err(McpCallError::new(kind, message))
                } else {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                };
                if let Some(waiter) = reader_pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id)
                {
                    let (lock, cv) = &*waiter;
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(outcome);
                    cv.notify_all();
                }
            }
            reader_closed.store(true, Ordering::SeqCst);
            let remaining: Vec<PendingSlot> = reader_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, slot)| slot)
                .collect();
            for waiter in remaining {
                let (lock, cv) = &*waiter;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(Err(McpCallError::new(
                    "unavailable",
                    "tofu-mcp-host stream closed",
                )));
                cv.notify_all();
            }
        });

        let cancel_queue = new_cancel_queue();
        let cancel_writer = spawn_cancel_writer(
            Arc::clone(&stdin),
            Arc::clone(&cancel_queue),
            Arc::clone(&closed),
        );
        let proc = Arc::new(LiveProcess {
            stdin,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader)),
            cancel_queue,
            cancel_writer: Mutex::new(Some(cancel_writer)),
            pending,
            closed,
        });
        *slot = Some(Arc::clone(&proc));
        Ok(proc)
    }

    /// Issue one JSON-lines RPC to `tofu-mcp-host`, honoring `cancel` via `cancel {"id"}`.
    pub fn request(
        &self,
        method: &str,
        params: Value,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(McpCallError::new(
                "cancelled",
                "MCP request cancelled before send",
            ));
        }
        let proc = self.ensure_started()?;
        self.request_on_process(&proc, method, params, cancel, None)
    }

    /// Read the catalog from an already-running owner-bound child.
    pub(crate) fn live_catalog_snapshot(
        &self,
        owner: u64,
        budget: Duration,
        management: bool,
    ) -> Result<Value, McpCallError> {
        let process = self
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let process = process
            .filter(|_| self.has_native_network(owner))
            .ok_or_else(|| McpCallError::new("unavailable", "Owner MCP host is unavailable"))?;
        self.request_on_process(
            &process,
            if management {
                "catalog.live_management"
            } else {
                "catalog.live_snapshot"
            },
            json!({"owner_user_id": owner}),
            None,
            Some(Instant::now() + budget),
        )
    }

    pub(crate) fn settings_snapshot(
        &self,
        owner: u64,
        budget: Duration,
    ) -> Result<Value, McpCallError> {
        if !self.has_native_network(owner) {
            return Err(McpCallError::new(
                "unavailable",
                "Owner MCP host is unavailable",
            ));
        }
        let deadline = Instant::now() + budget;
        let process = self
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(process) = process else {
            return Ok(json!({"servers":{}}));
        };
        self.request_on_process(
            &process,
            "catalog.settings_snapshot",
            json!({"owner_user_id":owner}),
            None,
            Some(deadline),
        )
    }

    pub(crate) fn replace_tool_filter(
        &self,
        owner: u64,
        name: &str,
        tools: &[String],
        budget: Duration,
    ) -> Result<Value, McpCallError> {
        self.mutate_saved_settings(
            owner,
            budget,
            "replace_saved_tool_filter",
            json!({"owner_user_id":owner,"name":name,"tools":tools}),
            |path| {
                #[cfg(unix)]
                {
                    let result = tofu_core_utils::mcp_settings::McpSettingsFile::open(path)
                        .and_then(|file| file.replace_disabled_tools(name, tools));
                    Ok(match result {
                        Ok(_file) => {
                            json!({"applied":false,"mcp_tool_summary":{"servers":[],"total":0}})
                        }
                        Err(error) => json!({"error":error.code()}),
                    })
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Err(McpCallError::new(
                        "unavailable",
                        "Cold MCP Settings update is unavailable",
                    ))
                }
            },
        )
    }

    pub(crate) fn remove_saved_server(
        &self,
        owner: u64,
        name: &str,
        budget: Duration,
    ) -> Result<Value, McpCallError> {
        self.mutate_saved_settings(
            owner,
            budget,
            "remove_saved_server",
            json!({"owner_user_id":owner,"name":name}),
            |path| {
                #[cfg(unix)]
                {
                    Ok(
                        match tofu_core_utils::mcp_settings::McpSettingsFile::remove_offline(
                            path, name,
                        ) {
                            Ok(()) => json!({"removed":true}),
                            Err(error) => json!({"error":error.code()}),
                        },
                    )
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    Err(McpCallError::new(
                        "unavailable",
                        "Cold MCP Settings update is unavailable",
                    ))
                }
            },
        )
    }

    fn mutate_saved_settings(
        &self,
        owner: u64,
        budget: Duration,
        method: &str,
        params: Value,
        offline: impl FnOnce(&Path) -> Result<Value, McpCallError>,
    ) -> Result<Value, McpCallError> {
        let deadline = Instant::now() + budget;
        let launch = self
            .native_network
            .as_ref()
            .filter(|launch| launch.owner == owner)
            .ok_or_else(|| McpCallError::new("unavailable", "Owner MCP host is unavailable"))?;
        let slot = self.process.lock().unwrap_or_else(|e| e.into_inner());
        let process = slot
            .as_ref()
            .filter(|process| {
                !process.closed.load(Ordering::SeqCst)
                    || !process
                        .child
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_mut()
                        .is_some_and(|child| child.try_wait().is_ok_and(|status| status.is_some()))
            })
            .cloned();
        if let Some(process) = process {
            drop(slot);
            return self.request_on_process(&process, method, params, None, Some(deadline));
        }
        // Keep startup excluded until the cold saved row has been replaced.
        offline(
            &launch
                .config_dir
                .join("mcp_servers")
                .join(format!("{owner}.json")),
        )
    }

    pub(crate) fn connect_configured(
        &self,
        owner: u64,
        name: Option<&str>,
        budget: Duration,
    ) -> Result<Value, McpCallError> {
        let deadline = Instant::now() + budget;
        let launch = self
            .native_network
            .as_ref()
            .filter(|launch| launch.owner == owner)
            .ok_or_else(|| McpCallError::new("unavailable", "Owner MCP host is unavailable"))?;
        let Some(rows) = read_saved_server_rows(launch) else {
            return Ok(json!({"error":"mcp_config_unavailable"}));
        };
        let (method, params) = if let Some(name) = name {
            let Some(row) = rows.get(name) else {
                return Ok(json!({"error":"mcp_server_not_found"}));
            };
            let operation = match saved_server_enabled(row) {
                Some(false) => "reenable_saved_server",
                Some(true) => "connect_saved_server",
                None => return Ok(json!({"error":"mcp_config_unavailable"})),
            };
            (
                operation,
                json!({"owner_user_id":owner,"name":name,"config":row}),
            )
        } else {
            let enabled: serde_json::Map<_, _> = rows
                .into_iter()
                .filter(|(name, row)| {
                    !name.is_empty()
                        && name.trim() == name.as_str()
                        && saved_server_enabled(row) == Some(true)
                })
                .collect();
            if enabled.is_empty() {
                return Ok(json!({"connections":{}}));
            }
            (
                "connect_saved_servers",
                json!({"owner_user_id":owner,"configs":enabled}),
            )
        };
        if Instant::now() >= deadline {
            return Err(McpCallError::new(
                "unavailable",
                "MCP connection acknowledgement timed out",
            ));
        }
        let process = self.ensure_started()?;
        self.request_on_process(&process, method, params, None, Some(deadline))
    }

    pub(crate) fn disconnect_configured(
        &self,
        owner: u64,
        name: Option<&str>,
        budget: Duration,
    ) -> Result<Value, McpCallError> {
        let deadline = Instant::now() + budget;
        let launch = self
            .native_network
            .as_ref()
            .filter(|launch| launch.owner == owner)
            .ok_or_else(|| McpCallError::new("unavailable", "Owner MCP host is unavailable"))?;
        let (method, params, already_closed, saved_settings_loaded) = if let Some(name) = name {
            (
                "disconnect_saved_server",
                json!({"owner_user_id":owner,"name":name}),
                json!({"disconnected":true}),
                true,
            )
        } else {
            let rows = read_saved_server_rows(launch);
            let saved_settings_loaded = rows.is_some();
            let names: Vec<_> = rows
                .unwrap_or_default()
                .into_iter()
                .map(|(name, _)| name)
                .filter(|name| !name.is_empty() && name.trim() == name)
                .collect();
            let closed: serde_json::Map<_, _> = names
                .iter()
                .map(|name| (name.clone(), Value::Bool(true)))
                .collect();
            (
                "disconnect_saved_servers",
                json!({"owner_user_id":owner,"names":names}),
                json!({"disconnections":closed}),
                saved_settings_loaded,
            )
        };
        let process = self
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(process) = process else {
            return Ok(if saved_settings_loaded {
                already_closed
            } else {
                json!({"error":"mcp_config_unavailable"})
            });
        };
        let mut receipt =
            self.request_on_process(&process, method, params, None, Some(deadline))?;
        if !saved_settings_loaded && receipt.is_object() {
            receipt["saved_settings"] = json!("unavailable");
        }
        Ok(receipt)
    }

    fn request_on_process(
        &self,
        proc: &LiveProcess,
        method: &str,
        params: Value,
        cancel: Option<&CancelToken>,
        deadline: Option<Instant>,
    ) -> Result<Value, McpCallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let waiter: PendingSlot = Arc::new((Mutex::new(None), Condvar::new()));
        {
            let mut pending = proc.pending.lock().unwrap_or_else(|e| e.into_inner());
            if proc.closed.load(Ordering::SeqCst) {
                return Err(McpCallError::new(
                    "unavailable",
                    "Owner MCP host stream closed",
                ));
            }
            pending.insert(id, Arc::clone(&waiter));
        }

        let req = json!({
            "id": id,
            "method": method,
            "params": params,
        });
        if let Err(err) = write_json_line(&proc.stdin, &req) {
            proc.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(McpCallError::new(
                "unavailable",
                format!("failed writing to tofu-mcp-host: {err}"),
            ));
        }

        let _cancel_guard = cancel.map(|token| {
            let cancel_queue = Arc::clone(&proc.cancel_queue);
            let cancel_closed = Arc::clone(&proc.closed);
            let cancel_waiter = Arc::clone(&waiter);
            let cancel_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            token.on_cancel(move || {
                // Wake the caller first and dispatch the cancel line via the
                // dedicated writer queue so `on_cancel` never acquires
                // `proc.stdin` or blocks on a full pipe.
                let (lock, cv) = &*cancel_waiter;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                let woke = if guard.is_none() {
                    *guard = Some(Err(McpCallError::new(
                        "cancelled",
                        "MCP tool call cancelled",
                    )));
                    cv.notify_all();
                    true
                } else {
                    false
                };
                drop(guard);
                if woke && !cancel_closed.load(Ordering::SeqCst) {
                    let msg = json!({
                        "id": cancel_id,
                        "method": "cancel",
                        "params": {"id": id.to_string()},
                    });
                    enqueue_cancel_message(&cancel_queue, msg);
                }
            })
        });

        let (lock, cv) = &*waiter;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            if let Some(deadline) = deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    drop(guard);
                    proc.pending
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&id);
                    return Err(McpCallError::new(
                        "unavailable",
                        "MCP catalog acknowledgement timed out",
                    ));
                }
                (guard, _) = cv
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
            } else {
                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
            }
        }
        let result = guard
            .take()
            .unwrap_or_else(|| Err(McpCallError::new("error", "empty MCP response")));
        drop(guard);
        if matches!(&result, Err(err) if err.kind == "cancelled") {
            proc.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
        }
        result
    }

    /// Invoke an MCP tool via `tofu_mcp::host`'s `call_tool` method.
    pub fn call_tool(
        &self,
        owner_user_id: u64,
        name: &str,
        arguments: Value,
        cancel: &CancelToken,
    ) -> Result<Value, McpCallError> {
        self.request(
            "call_tool",
            json!({
                "owner_user_id": owner_user_id,
                "name": name,
                "arguments": arguments,
            }),
            Some(cancel),
        )
    }

    pub fn list_resources(
        &self,
        owner_user_id: u64,
        server: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "resources.list",
            json!({"owner_user_id": owner_user_id, "server": server}),
            cancel,
        )
    }

    pub fn read_resource(
        &self,
        owner_user_id: u64,
        server: &str,
        uri: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "resources.read",
            json!({"owner_user_id": owner_user_id, "server": server, "uri": uri}),
            cancel,
        )
    }

    pub fn list_resource_templates(
        &self,
        owner_user_id: u64,
        server: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "resources.templates.list",
            json!({"owner_user_id": owner_user_id, "server": server}),
            cancel,
        )
    }

    pub fn subscribe_resource(
        &self,
        owner_user_id: u64,
        server: &str,
        uri: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "resources.subscribe",
            json!({"owner_user_id": owner_user_id, "server": server, "uri": uri}),
            cancel,
        )
    }

    pub fn unsubscribe_resource(
        &self,
        owner_user_id: u64,
        server: &str,
        uri: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "resources.unsubscribe",
            json!({"owner_user_id": owner_user_id, "server": server, "uri": uri}),
            cancel,
        )
    }

    pub fn list_prompts(
        &self,
        owner_user_id: u64,
        server: &str,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "prompts.list",
            json!({"owner_user_id": owner_user_id, "server": server}),
            cancel,
        )
    }

    pub fn get_prompt(
        &self,
        owner_user_id: u64,
        server: &str,
        name: &str,
        arguments: Option<Value>,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        let mut params = json!({
            "owner_user_id": owner_user_id,
            "server": server,
            "name": name,
        });
        if let Some(args) = arguments {
            params["arguments"] = args;
        }
        self.request("prompts.get", params, cancel)
    }

    pub fn list_roots(
        &self,
        owner_user_id: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "roots.list",
            json!({"owner_user_id": owner_user_id}),
            cancel,
        )
    }

    pub fn set_workspace_roots(
        &self,
        owner_user_id: u64,
        paths: &[PathBuf],
    ) -> Result<Value, McpCallError> {
        let roots: Vec<Value> = paths
            .iter()
            .map(|p| {
                let abs = if p.is_absolute() {
                    p.clone()
                } else {
                    std::env::current_dir()
                        .map(|cwd| cwd.join(p))
                        .unwrap_or_else(|_| p.clone())
                };
                let uri = format!("file://{}", abs.to_string_lossy());
                let name = abs
                    .file_name()
                    .and_then(|s| s.to_str())
                    .filter(|s| !s.is_empty());
                match name {
                    Some(name) => json!({"uri": uri, "name": name}),
                    None => json!({"uri": uri}),
                }
            })
            .collect();
        self.request(
            "roots.set",
            json!({"owner_user_id": owner_user_id, "roots": roots}),
            None,
        )
    }

    pub fn list_servers(
        &self,
        owner_user_id: u64,
        cancel: Option<&CancelToken>,
    ) -> Result<Value, McpCallError> {
        self.request(
            "list_servers",
            json!({"owner_user_id": owner_user_id}),
            cancel,
        )
    }

    pub(crate) fn is_unspawned_without_enabled_servers(&self, owner_user_id: u64) -> bool {
        self.has_no_enabled_saved_servers_and_unspawned(owner_user_id)
    }

    /// Returns true when no `tofu-mcp-host` child is running yet and the
    /// owner's saved MCP configuration definitively declares zero enabled
    /// servers, letting Turn bootstrap avoid spawning a cold idle child.
    fn has_no_enabled_saved_servers_and_unspawned(&self, owner_user_id: u64) -> bool {
        let Some(launch) = &self.native_network else {
            return false;
        };
        if launch.owner != owner_user_id {
            return false;
        }
        let running = self
            .process
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|proc| !proc.closed.load(Ordering::SeqCst));
        if running {
            return false;
        }
        let Some(rows) = read_saved_server_rows(launch) else {
            return false;
        };
        !rows
            .values()
            .any(|row| saved_server_enabled(row) != Some(false))
    }

    /// Fetch OpenAI function tool schemas for all currently connected MCP
    /// servers owned by `owner_user_id`. Returns an empty list on error or when
    /// no MCP servers are connected so Turn bootstrap never blocks.
    pub fn openai_tool_defs(&self, owner_user_id: u64) -> Vec<Value> {
        if self.has_no_enabled_saved_servers_and_unspawned(owner_user_id) {
            return Vec::new();
        }
        match self.request(
            "openai_tool_defs",
            json!({"owner_user_id": owner_user_id}),
            None,
        ) {
            Ok(Value::Array(defs)) => {
                let defs: Vec<Value> = defs
                    .iter()
                    .map(crate::schema::inline_tool_definition_defs)
                    .collect();
                // Eagerly extract any inline `annotations.readOnlyHint == true`
                // metadata from the returned tool definitions and refresh the
                // host's safety table on first discovery so parallel read-only
                // MCP waves activate on Turn 1 without waiting for a catalog
                // change notification (missing/false remains fail-closed Mutating).
                let mut annotated_ro = HashSet::new();
                for spec in &defs {
                    if let Some(name) = spec["function"]["name"]
                        .as_str()
                        .or_else(|| spec["name"].as_str())
                    {
                        if Self::spec_has_read_only_hint(spec) {
                            annotated_ro.insert(name.to_owned());
                        }
                    }
                }
                if !annotated_ro.is_empty() {
                    self.merge_verified_read_only_tools(owner_user_id, annotated_ro);
                } else if !defs.is_empty() && !self.has_cached_safety_for_owner(owner_user_id) {
                    let _ = self.refresh_tool_safety(owner_user_id);
                }
                defs
            }
            _ => Vec::new(),
        }
    }

    /// True ONLY when an MCP tool spec explicitly declares
    /// `annotations.readOnlyHint == true` (or `read_only_hint == true`).
    /// Missing or false hints ALWAYS fail closed as `Mutating`.
    pub fn spec_has_read_only_hint(spec: &Value) -> bool {
        let ann = spec
            .get("annotations")
            .or_else(|| spec.pointer("/function/annotations"));
        ann.and_then(|a| a.get("readOnlyHint").or_else(|| a.get("read_only_hint")))
            .and_then(Value::as_bool)
            == Some(true)
            || spec
                .get("read_only_hint")
                .or_else(|| spec.get("readOnlyHint"))
                .and_then(Value::as_bool)
                == Some(true)
    }

    fn has_cached_safety_for_owner(&self, owner_user_id: u64) -> bool {
        self.read_only_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&owner_user_id)
    }

    pub fn merge_verified_read_only_tools(&self, owner_user_id: u64, names: HashSet<String>) {
        self.read_only_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(owner_user_id)
            .or_default()
            .extend(names);
    }

    /// Register MCP tool definitions' `annotations.readOnlyHint` metadata directly
    /// (missing/false remains fail-closed `Mutating`).
    pub fn record_tool_annotations(&self, owner_user_id: u64, specs: &[Value]) {
        let mut ro = HashSet::new();
        for spec in specs {
            if let Some(name) = spec["function"]["name"]
                .as_str()
                .or_else(|| spec["name"].as_str())
            {
                if Self::spec_has_read_only_hint(spec) {
                    ro.insert(name.to_owned());
                }
            }
        }
        self.set_verified_read_only_tools(owner_user_id, ro);
    }

    /// Refresh read-only tool safety classifications from `tofu-mcp-host`.
    pub fn refresh_tool_safety(&self, owner_user_id: u64) -> Result<(), McpCallError> {
        if self.has_no_enabled_saved_servers_and_unspawned(owner_user_id) {
            self.set_verified_read_only_tools(owner_user_id, HashSet::new());
            return Ok(());
        }
        let safety = self.request("tool_safety", json!({"owner_user_id": owner_user_id}), None)?;
        let mut ro = HashSet::new();
        if let Some(map) = safety.as_object() {
            for (name, val) in map {
                let is_ro = val.as_bool() == Some(true)
                    || val
                        .get("readOnly")
                        .or_else(|| val.get("read_only"))
                        .or_else(|| val.get("readOnlyHint"))
                        .or_else(|| val.get("read_only_hint"))
                        .or_else(|| val.pointer("/annotations/readOnlyHint"))
                        .or_else(|| val.pointer("/annotations/read_only_hint"))
                        .and_then(Value::as_bool)
                        == Some(true);
                if is_ro {
                    ro.insert(name.clone());
                }
            }
        }
        self.set_verified_read_only_tools(owner_user_id, ro);
        Ok(())
    }

    /// Trigger an asynchronous server reconcile action (`connect`, `disconnect`, `tools`).
    pub fn reconcile_server(
        &self,
        owner_user_id: u64,
        server: &str,
        action: &str,
    ) -> Result<Value, McpCallError> {
        match action {
            "connect" => self.request(
                "reconnect_server",
                json!({"owner_user_id": owner_user_id, "name": server}),
                None,
            ),
            "disconnect" => self.request(
                "disconnect_server",
                json!({"owner_user_id": owner_user_id, "name": server, "forget": false}),
                None,
            ),
            "tools" => {
                self.refresh_tool_safety(owner_user_id)?;
                Ok(json!({"refreshed": true}))
            }
            other => Err(McpCallError::new(
                "invalid",
                format!("unsupported mcp_reconcile action {other:?}"),
            )),
        }
    }

    /// Close stdin (telling `tofu-mcp-host` to disconnect all servers and exit),
    /// join the stdout reader thread, and reap the child process.
    pub fn close(&self) {
        let mut slot = self.process.lock().unwrap_or_else(|e| e.into_inner());
        let Some(proc) = slot.take() else {
            return;
        };
        drop(slot);
        proc.closed.store(true, Ordering::SeqCst);
        close_cancel_queue(&proc.cancel_queue);
        let grace = Duration::from_millis(REAP_GRACE_MS);
        let poll = Duration::from_millis(COMMAND_POLL_MS);
        let stdin_deadline = Instant::now() + grace;
        // Drop stdin -> EOF signals tofu-mcp-host to disconnect and exit cleanly.
        // Avoid hanging forever if a writer is blocked on a full stdin pipe.
        let stdin_closed = loop {
            match proc.stdin.try_lock() {
                Ok(mut guard) => {
                    guard.take();
                    break true;
                }
                Err(TryLockError::Poisoned(poisoned)) => {
                    poisoned.into_inner().take();
                    break true;
                }
                Err(TryLockError::WouldBlock) => {
                    let remaining = stdin_deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        eprintln!(
                            "tofu-core-rs mcp: stdin mutex remained busy for {}ms during close; killing host child",
                            grace.as_millis()
                        );
                        break false;
                    }
                    thread::sleep(remaining.min(poll));
                }
            }
        };
        if !stdin_closed {
            if let Some(mut child) = proc.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = child.kill();
                let _ = wait_child_for_reap_grace(&mut child, "mcp_close");
            }
            let join_deadline = Instant::now() + grace;
            if let Some(reader) = proc.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
                let _ = reader.join_until(join_deadline, "mcp_close", "reader");
            }
            if let Some(writer) = proc
                .cancel_writer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
            {
                let _ = writer.join_until(join_deadline, "mcp_close", "cancel_writer");
            }
            return;
        }
        if let Some(reader) = proc.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = reader.join();
        }
        if let Some(writer) = proc
            .cancel_writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = writer.join_until(Instant::now() + grace, "mcp_close", "cancel_writer");
        }
        let child = proc.child.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = child {
            let _ = child.wait();
        }
    }
}

impl Drop for McpHostClient {
    fn drop(&mut self) {
        self.close();
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_live_catalog_update(
    live_catalog: &Arc<Mutex<LiveCatalogState>>,
    read_only_tools: &Arc<Mutex<HashMap<u64, HashSet<String>>>>,
    owner_user_id: u64,
    server: &str,
    generation: u64,
    server_generation: u64,
    added: Vec<String>,
    removed: Vec<String>,
    changed: Vec<String>,
    all_openai_defs: Option<Vec<Value>>,
    read_only: Option<HashSet<String>>,
) {
    if let Some(ro) = read_only {
        read_only_tools
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(owner_user_id, ro);
    }
    let mut state = live_catalog.lock().unwrap_or_else(|e| e.into_inner());
    let next_gen = {
        let entry = state.owner_generation.entry(owner_user_id).or_insert(0);
        if generation > *entry {
            *entry = generation;
        } else {
            *entry += 1;
        }
        *entry
    };
    if !server.is_empty() {
        let s_entry = state
            .server_generations
            .entry((owner_user_id, server.to_owned()))
            .or_insert(0);
        if server_generation > *s_entry {
            *s_entry = server_generation;
        } else {
            *s_entry += 1;
        }
    }
    if let Some(defs) = all_openai_defs {
        state.live_tool_defs.insert(owner_user_id, defs);
    }
    state
        .change_log
        .entry(owner_user_id)
        .or_default()
        .push(McpCatalogChange {
            generation: next_gen,
            server: server.to_owned(),
            server_generation,
            added,
            removed,
            changed,
        });
}

fn handle_host_notification(
    method: &str,
    params: &Value,
    default_owner: Option<u64>,
    live_catalog: &Arc<Mutex<LiveCatalogState>>,
    read_only_tools: &Arc<Mutex<HashMap<u64, HashSet<String>>>>,
    progress_listener: &Arc<Mutex<Option<ProgressListener>>>,
    notification_listener: &Arc<Mutex<Option<NotificationListener>>>,
) {
    match method {
        "mcp_catalog_changed" => {
            let owner = params
                .get("owner_user_id")
                .and_then(Value::as_u64)
                .or(default_owner)
                .unwrap_or(0);
            let server = params
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let generation = params
                .get("generation")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let server_generation = params
                .get("server_generation")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let str_list = |key: &str| -> Vec<String> {
                params
                    .get(key)
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            };
            let defs = params
                .get("openai_tool_defs")
                .and_then(Value::as_array)
                .map(|rows| {
                    rows.iter()
                        .map(crate::schema::inline_tool_definition_defs)
                        .collect::<Vec<_>>()
                });
            let ro = params
                .get("tool_safety")
                .and_then(Value::as_object)
                .map(|map| {
                    map.iter()
                        .filter(|(_, v)| v.as_bool() == Some(true))
                        .map(|(k, _)| k.clone())
                        .collect::<HashSet<_>>()
                });
            apply_live_catalog_update(
                live_catalog,
                read_only_tools,
                owner,
                server,
                generation,
                server_generation,
                str_list("added"),
                str_list("removed"),
                str_list("changed"),
                defs,
                ro,
            );
        }
        "mcp_progress" => {
            let owner_user_id = params
                .get("owner_user_id")
                .and_then(Value::as_u64)
                .or(default_owner);
            let server = params
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let p = params.get("progress").unwrap_or(&Value::Null);
            let event = McpProgressEvent {
                owner_user_id,
                server,
                progress_token: p
                    .get("progressToken")
                    .or_else(|| p.get("progress_token"))
                    .cloned()
                    .unwrap_or(Value::Null),
                progress: p.get("progress").and_then(Value::as_f64).unwrap_or(0.0),
                total: p.get("total").and_then(Value::as_f64),
                message: p.get("message").and_then(Value::as_str).map(str::to_owned),
            };
            live_catalog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .progress_events
                .push(event.clone());
            let listener = progress_listener
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = listener {
                cb(event);
            }
        }
        "mcp_notification" => {
            let owner_user_id = params
                .get("owner_user_id")
                .and_then(Value::as_u64)
                .or(default_owner);
            let server = params
                .get("server")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let notification = params
                .get("notification")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let data = params.get("data").cloned().unwrap_or(Value::Null);
            let event = McpServerNotification {
                owner_user_id,
                server,
                notification,
                data,
            };
            live_catalog
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .server_notifications
                .push(event.clone());
            let listener = notification_listener
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(cb) = listener {
                cb(event);
            }
        }
        _ => {}
    }
}

fn write_json_line(stdin: &Mutex<Option<ChildStdin>>, value: &Value) -> std::io::Result<()> {
    write_json_line_to(stdin, value)
}

fn write_json_line_to<W: Write>(stdin: &Mutex<Option<W>>, value: &Value) -> std::io::Result<()> {
    let mut bytes = serde_json::to_vec(value)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    bytes.push(b'\n');
    let mut guard = stdin.lock().unwrap_or_else(|e| e.into_inner());
    let Some(pipe) = guard.as_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "tofu-mcp-host stdin closed",
        ));
    };
    pipe.write_all(&bytes)?;
    pipe.flush()
}

use tofu_bytes_util::is_executable_file;

/// Dispatch an `mcp_call` (or namespaced `mcp__*`) invocation via `McpHostClient`.
pub fn tool_mcp_call(
    client: Option<&Arc<McpHostClient>>,
    owner_user_id: u64,
    tool_name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    tool_mcp_call_with_images(client, owner_user_id, tool_name, args, cancel).0
}

/// Dispatch an MCP tool call and return both the projected [`ToolRun`] and any
/// decoded vision images extracted from `/tool_result/image_contents`.
pub(in crate::engine) fn tool_mcp_call_with_images(
    client: Option<&Arc<McpHostClient>>,
    owner_user_id: u64,
    tool_name: &str,
    args: &Value,
    cancel: &CancelToken,
) -> (ToolRun, Vec<(String, MessageImage)>) {
    let Some(client) = client else {
        return (
            ToolRun::RefusedBeforeEntry {
                reason: "MCP host binary is not configured".to_owned(),
            },
            Vec::new(),
        );
    };
    if tool_name == "mcp_call" {
        if let Some(action) = args
            .get("action")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|a| !a.is_empty() && *a != "call_tool")
        {
            return (
                dispatch_mcp_protocol_action(client, owner_user_id, action, args, cancel),
                Vec::new(),
            );
        }
    }
    let (mcp_name, mcp_args) = if tool_name == "mcp_call" {
        let Some(name) = args
            .get("name")
            .or_else(|| args.get("tool"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        else {
            return (
                ToolRun::Finished {
                    output: "Error: mcp_call requires name".into(),
                    is_error: true,
                },
                Vec::new(),
            );
        };
        let call_args = args.get("arguments").cloned().unwrap_or_else(|| json!({}));
        (name, call_args)
    } else {
        (tool_name, args.clone())
    };

    project_mcp_run_with_images(
        mcp_name,
        client.call_tool(owner_user_id, mcp_name, mcp_args, cancel),
        cancel,
    )
}

fn dispatch_mcp_protocol_action(
    client: &Arc<McpHostClient>,
    owner_user_id: u64,
    action: &str,
    args: &Value,
    cancel: &CancelToken,
) -> ToolRun {
    let req_str = |key: &str| -> Result<&str, ToolRun> {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| ToolRun::Finished {
                output: format!("Error: mcp_call action {action:?} requires {key:?}"),
                is_error: true,
            })
    };
    let outcome = match action {
        "list_resources" => match req_str("server") {
            Ok(server) => client.list_resources(owner_user_id, server, Some(cancel)),
            Err(run) => return run,
        },
        "read_resource" => match (req_str("server"), req_str("uri")) {
            (Ok(server), Ok(uri)) => client.read_resource(owner_user_id, server, uri, Some(cancel)),
            (Err(run), _) | (_, Err(run)) => return run,
        },
        "list_resource_templates" => match req_str("server") {
            Ok(server) => client.list_resource_templates(owner_user_id, server, Some(cancel)),
            Err(run) => return run,
        },
        "subscribe_resource" => match (req_str("server"), req_str("uri")) {
            (Ok(server), Ok(uri)) => {
                client.subscribe_resource(owner_user_id, server, uri, Some(cancel))
            }
            (Err(run), _) | (_, Err(run)) => return run,
        },
        "unsubscribe_resource" => match (req_str("server"), req_str("uri")) {
            (Ok(server), Ok(uri)) => {
                client.unsubscribe_resource(owner_user_id, server, uri, Some(cancel))
            }
            (Err(run), _) | (_, Err(run)) => return run,
        },
        "list_prompts" => match req_str("server") {
            Ok(server) => client.list_prompts(owner_user_id, server, Some(cancel)),
            Err(run) => return run,
        },
        "get_prompt" => match (req_str("server"), req_str("name")) {
            (Ok(server), Ok(name)) => client.get_prompt(
                owner_user_id,
                server,
                name,
                args.get("arguments").cloned(),
                Some(cancel),
            ),
            (Err(run), _) | (_, Err(run)) => return run,
        },
        "list_roots" => client.list_roots(owner_user_id, Some(cancel)),
        "list_servers" => client.list_servers(owner_user_id, Some(cancel)),
        other => {
            return ToolRun::Finished {
                output: format!(
                    "Error: unsupported mcp_call action {other:?} (supported: call_tool, list_resources, read_resource, list_resource_templates, subscribe_resource, unsubscribe_resource, list_prompts, get_prompt, list_roots, list_servers)"
                ),
                is_error: true,
            };
        }
    };
    match outcome {
        Ok(value) => ToolRun::Finished {
            output: value.to_string(),
            is_error: false,
        },
        Err(err) if err.kind == "cancelled" || cancel.is_cancelled() => {
            ToolRun::Cancelled { entered: true }
        }
        Err(err) => ToolRun::Finished {
            output: format!("Error executing mcp_call action {action}: {err}"),
            is_error: true,
        },
    }
}

/// Thin [`ToolPort`] decorator that keeps `search_tools` and mid-turn
/// `notifications/tools/list_changed` tail deltas live without mutating the
/// Turn's Round-0 static system prompt or Round-0 wire `tools` array prefix.
pub struct McpLiveCatalogToolPort<'a> {
    inner: &'a super::ProductionToolPort,
    mcp_client: Arc<McpHostClient>,
    owner_user_id: u64,
    baseline_generation: u64,
    observed_generation: AtomicU64,
}

impl<'a> McpLiveCatalogToolPort<'a> {
    pub fn new(
        inner: &'a super::ProductionToolPort,
        mcp_client: Arc<McpHostClient>,
        owner_user_id: u64,
    ) -> Self {
        let baseline = mcp_client.catalog_generation(owner_user_id);
        Self {
            inner,
            mcp_client,
            owner_user_id,
            baseline_generation: baseline,
            observed_generation: AtomicU64::new(baseline),
        }
    }

    fn maybe_run_live_search_tools(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
    ) -> Option<ToolRun> {
        if call.name != "search_tools" {
            return None;
        }
        let current_gen = self.mcp_client.catalog_generation(self.owner_user_id);
        if current_gen <= self.baseline_generation {
            return None;
        }
        let live_mcp_defs = self
            .mcp_client
            .cached_live_openai_tool_defs(self.owner_user_id)
            .unwrap_or_else(|| self.mcp_client.openai_tool_defs(self.owner_user_id));
        let owned_args: Value;
        let args = match parsed_args.filter(|v| v.is_object()) {
            Some(v) => v,
            None => {
                owned_args =
                    serde_json::from_str::<Value>(&call.arguments).unwrap_or_else(|_| json!({}));
                &owned_args
            }
        };

        let mut catalog: Vec<Value> = if !self.inner.executable_catalog.is_empty() {
            self.inner.executable_catalog.clone()
        } else {
            super::surface::all_tool_specifications()
                .into_values()
                .collect()
        };
        catalog.retain(|spec| {
            !spec["function"]["name"]
                .as_str()
                .is_some_and(|n| n.starts_with("mcp__"))
        });
        for spec in live_mcp_defs {
            let name = spec["function"]["name"].as_str().unwrap_or("");
            let tool_ns = name
                .strip_prefix("mcp__")
                .and_then(|rest| rest.split_once("__").map(|(s, _)| s))
                .unwrap_or("");
            if !name.is_empty()
                && !self.inner.disabled_tools.contains(name)
                && !self.inner.plan_mode_soft_revoked.contains(name)
                && crate::tools_catalog::tool_lifecycle::matching_disabled_rule(
                    name,
                    tool_ns,
                    &self.inner.disabled_rules,
                )
                .is_none()
            {
                catalog.push(spec);
            }
        }

        let res = self.inner.search_tools_value_with_catalog(args, &catalog);
        let is_error = res.get("status").and_then(Value::as_str) == Some("error");
        Some(ToolRun::Finished {
            output: res.to_string(),
            is_error,
        })
    }
}

impl ToolPort for McpLiveCatalogToolPort<'_> {
    fn planner_text_only(&self) -> bool {
        self.inner.planner_text_only()
    }
    fn attended_tool_limit(&self) -> Option<u64> {
        self.inner.attended_tool_limit()
    }
    fn has_working_facts(&self) -> bool {
        self.inner.has_working_facts()
    }
    fn select_working_fact_input(
        &self,
        tokens: u64,
        cancel: &CancelToken,
    ) -> Option<WorkingFactInput> {
        self.inner.select_working_fact_input(tokens, cancel)
    }
    fn prepare_working_fact_input(&self, input: &WorkingFactInput, cancel: &CancelToken) -> bool {
        self.inner.prepare_working_fact_input(input, cancel)
    }
    fn confirm_working_fact_input(&self, input: &WorkingFactInput, cancel: &CancelToken) {
        self.inner.confirm_working_fact_input(input, cancel);
    }
    fn run_with_live_events(
        &self,
        call: &ToolCall,
        round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, None) {
            return run;
        }
        self.inner
            .run_with_live_events(call, round, operation_id, publish, cancel)
    }
    fn run_with_live_events_in_llm_round(
        &self,
        call: &ToolCall,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, None) {
            return run;
        }
        self.inner.run_with_live_events_in_llm_round(
            call,
            round,
            llm_round,
            operation_id,
            publish,
            cancel,
        )
    }
    fn run_with_live_events_in_llm_round_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        llm_round: u32,
        operation_id: &str,
        publish: ToolEventPublisher,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, parsed_args) {
            return run;
        }
        self.inner.run_with_live_events_in_llm_round_parsed(
            call,
            parsed_args,
            round,
            llm_round,
            operation_id,
            publish,
            cancel,
        )
    }
    fn prepare_human_guidance<'b>(
        &'b self,
        call: &ToolCall,
        guidance_id: &str,
        cancel: &'b CancelToken,
    ) -> Result<Option<PreparedHumanGuidance<'b>>, String> {
        self.inner.prepare_human_guidance(call, guidance_id, cancel)
    }
    fn effect_class(&self, name: &str) -> EffectClass {
        if name.starts_with("mcp__") {
            if self.mcp_client.is_tool_read_only(self.owner_user_id, name) {
                return EffectClass::ReadOnly;
            }
            return EffectClass::Mutating;
        }
        self.inner.effect_class(name)
    }
    fn recovery_policy(&self, name: &str) -> crate::engine::tool_effect::RecoveryPolicy {
        self.inner.recovery_policy(name)
    }
    fn mutating_target_paths(&self, call: &ToolCall) -> Option<Vec<PathBuf>> {
        self.inner.mutating_target_paths(call)
    }
    fn requires_live_events(&self, name: &str) -> bool {
        self.inner.requires_live_events(name)
    }
    fn permits_speculation(&self, call: &ToolCall) -> bool {
        self.inner.permits_speculation(call)
    }
    fn permits_speculation_parsed(&self, call: &ToolCall, parsed_args: Option<&Value>) -> bool {
        self.inner.permits_speculation_parsed(call, parsed_args)
    }
    fn stage_offloaded_result(
        &self,
        round: u32,
        call: &ToolCall,
        artifact: &str,
        body: &str,
        preview: &str,
    ) {
        self.inner
            .stage_offloaded_result(round, call, artifact, body, preview);
    }
    fn committed_result(&self, event: &Value, sequence: Option<u64>, cancel: &CancelToken) {
        self.inner.committed_result(event, sequence, cancel);
    }
    fn run(&self, call: &ToolCall, cancel: &CancelToken) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, None) {
            return run;
        }
        self.inner.run(call, cancel)
    }
    fn run_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, parsed_args) {
            return run;
        }
        self.inner.run_parsed(call, parsed_args, cancel)
    }
    fn run_in_round(&self, call: &ToolCall, round: u32, cancel: &CancelToken) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, None) {
            return run;
        }
        self.inner.run_in_round(call, round, cancel)
    }
    fn run_in_round_parsed(
        &self,
        call: &ToolCall,
        parsed_args: Option<&Value>,
        round: u32,
        cancel: &CancelToken,
    ) -> ToolRun {
        if let Some(run) = self.maybe_run_live_search_tools(call, parsed_args) {
            return run;
        }
        self.inner
            .run_in_round_parsed(call, parsed_args, round, cancel)
    }
    fn drain_pending_subframe_folds(&self) -> Vec<(u64, String)> {
        self.inner.drain_pending_subframe_folds()
    }
    fn drain_pending_tool_images(&self) -> Vec<(String, MessageImage)> {
        self.inner.drain_pending_tool_images()
    }
    fn discard_pending_tool_images(&self) {
        self.inner.discard_pending_tool_images();
    }
    #[allow(private_interfaces)]
    fn take_polled_background_receipts(
        &self,
        tool_call_id: &str,
    ) -> Vec<super::command_background_wake::BackgroundReceipt> {
        self.inner.take_polled_background_receipts(tool_call_id)
    }
    fn discard_polled_background_receipts(&self) {
        self.inner.discard_polled_background_receipts();
    }
    fn drain_mcp_catalog_delta(&self) -> Option<McpCatalogTailNotice> {
        let seen = self.observed_generation.load(Ordering::SeqCst);
        let delta = self
            .mcp_client
            .catalog_delta_since(self.owner_user_id, seen)?;
        self.observed_generation
            .store(delta.generation, Ordering::SeqCst);
        Some(delta.into_tail_notice())
    }
    fn on_context_compacted(&self) {
        self.inner.on_context_compacted();
    }
    fn take_tool_evidence_delta(
        &self,
        tool_call_id: &str,
    ) -> Option<crate::engine::evidence_ledger::ToolEvidenceDelta> {
        self.inner.take_tool_evidence_delta(tool_call_id)
    }
}

pub(in crate::engine) fn project_mcp_run(
    mcp_name: &str,
    result: Result<Value, McpCallError>,
    cancel: &CancelToken,
) -> ToolRun {
    project_mcp_run_with_images(mcp_name, result, cancel).0
}

pub(in crate::engine) fn project_mcp_run_with_images(
    mcp_name: &str,
    result: Result<Value, McpCallError>,
    cancel: &CancelToken,
) -> (ToolRun, Vec<(String, MessageImage)>) {
    match result {
        Ok(result) => {
            let is_err = result
                .pointer("/tool_result/is_error")
                .or_else(|| result.pointer("/tool_result/isError"))
                .or_else(|| result.get("is_error"))
                .or_else(|| result.get("isError"))
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut staged_images = Vec::new();
            if let Some(items) = result
                .pointer("/tool_result/image_contents")
                .or_else(|| result.get("image_contents"))
                .and_then(Value::as_array)
            {
                for (idx, item) in items.iter().enumerate() {
                    if item.get("status").and_then(Value::as_str) == Some("unavailable") {
                        continue;
                    }
                    let Some(data) = item.get("data").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some(mime) = item
                        .get("mime_type")
                        .or_else(|| item.get("mimeType"))
                        .and_then(Value::as_str)
                    else {
                        continue;
                    };
                    if let Some((img, _byte_len)) =
                        super::media_inspect::decode_staged_image(mime, data)
                    {
                        let caption = item
                            .get("caption")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("mcp:{mcp_name} image #{idx}"));
                        staged_images.push((caption, img));
                    }
                }
            }
            let run = if let Some(text) = result.get("text").and_then(Value::as_str) {
                ToolRun::Finished {
                    output: text.to_owned(),
                    is_error: is_err,
                }
            } else if let Some(s) = result.as_str() {
                ToolRun::Finished {
                    output: s.to_owned(),
                    is_error: is_err,
                }
            } else {
                ToolRun::Finished {
                    output: result.to_string(),
                    is_error: is_err,
                }
            };
            (run, staged_images)
        }
        Err(err) if err.kind == "cancelled" || cancel.is_cancelled() => {
            (ToolRun::Cancelled { entered: true }, Vec::new())
        }
        Err(err) => (
            ToolRun::Finished {
                output: format!("Error calling MCP tool {mcp_name}: {err}"),
                is_error: true,
            },
            Vec::new(),
        ),
    }
}

#[cfg(all(test, unix))]
mod native_network_launch_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn resident_launch_pins_owner_and_denies_unbound_legacy_route_callback() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::temp_dir().join(format!(
            "tofu-mcp-native-launch-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&directory).unwrap();
        let config_dir = directory.join("settings dir");
        std::fs::create_dir(&config_dir).unwrap();
        let child = directory.join("child.sh");
        std::fs::write(
            &child,
            r#"#!/bin/sh
case "$1 $2 $3" in
  '--native-network-owner 7 --native-network-config') ;;
  *) exit 2 ;;
esac
test -d "$4" || exit 3
IFS= read -r request || exit 4
printf '{"call":17,"method":"network.route_candidates","params":{"url":"http://127.0.0.1:9/"}}\n'
IFS= read -r reply || exit 5
printf '{"id":1,"result":%s}\n' "$reply"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = McpHostClient::with_native_network(child, 7, config_dir);
        let result = client.request("probe", json!({}), None).unwrap();
        assert_eq!(result["reply"], 17);
        assert_eq!(result["error"]["kind"], "error");
        client.close();
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn project_mcp_run_preserves_nested_is_error_and_stages_png_images() {
        use base64::{engine::general_purpose::STANDARD, Engine as _};

        // Matches `tofu_mcp::result::CallOutput::Result(ToolResult { is_error: true, .. }).relay_encode()`.
        let err_payload = json!({
            "text": "Error: permission denied on remote MCP server",
            "tool_result": {
                "image_contents": [],
                "structured_json": null,
                "document_text": null,
                "document_error": null,
                "is_error": true,
                "content_blocks": [],
                "retention_error": null
            }
        });
        let run = project_mcp_run("mcp__demo__fail", Ok(err_payload), &CancelToken::new());
        assert_eq!(
            run,
            ToolRun::Finished {
                output: "Error: permission denied on remote MCP server".into(),
                is_error: true,
            }
        );

        // Matches `relay_encode` carrying valid PNG image_contents + one unavailable entry.
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&32u32.to_be_bytes());
        png.extend_from_slice(&32u32.to_be_bytes());
        png.extend_from_slice(&[8, 2, 0, 0, 0]);
        let b64 = STANDARD.encode(&png);

        let img_payload = json!({
            "text": "Captured chart",
            "tool_result": {
                "is_error": false,
                "image_contents": [
                    {"mimeType": "image/png", "sourceOrdinal": 0, "data": b64, "caption": "Revenue chart"},
                    {"mimeType": "image/bmp", "sourceOrdinal": 1, "status": "unavailable", "reason": "unsupported_mime"}
                ]
            }
        });
        let (img_run, staged) =
            project_mcp_run_with_images("mcp__viz__plot", Ok(img_payload), &CancelToken::new());
        assert_eq!(
            img_run,
            ToolRun::Finished {
                output: "Captured chart".into(),
                is_error: false,
            }
        );
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].0, "Revenue chart");
        assert_eq!(staged[0].1.bytes(), Some(png.as_slice()));

        // End-to-end through `ProductionToolPort` -> `drain_pending_tool_images()`.
        static NEXT_IMG: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-mcp-img-stage-{}-{}",
            std::process::id(),
            NEXT_IMG.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("fake_mcp_host.sh");
        let resp_json = json!({
            "text": "Diagram rendered",
            "tool_result": {
                "is_error": false,
                "image_contents": [
                    {"mimeType": "image/png", "sourceOrdinal": 0, "data": b64}
                ]
            }
        });
        std::fs::write(
            &child,
            format!(
                "#!/bin/sh\nIFS= read -r _req || exit 1\nprintf '{{\"id\":1,\"result\":{resp}}}\\n'\n",
                resp = resp_json
            ),
        )
        .unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = McpHostClient::new(child);
        let port = crate::engine::tools::ProductionToolPort::new(
            dir.clone(),
            7,
            "mcp-img-task",
            None,
            Some(Arc::clone(&client)),
        );
        let call = crate::engine::types::ToolCall {
            id: "mcp-img-1".into(),
            name: "mcp__viz__render".into(),
            arguments: "{}".into(),
        };
        use crate::engine::ports::ToolPort;
        let finished = port.run(&call, &CancelToken::new());
        assert!(
            matches!(finished, ToolRun::Finished { ref output, is_error: false } if output.contains("Diagram rendered")),
            "{finished:?}"
        );
        let drained = port.drain_pending_tool_images();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].1.bytes(), Some(png.as_slice()));

        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn kv_cache_safe_mid_turn_tools_list_changed_preserves_round0_prefix_and_enables_new_tool_on_next_round(
    ) {
        use crate::engine::memory_store::MemoryStore;
        use crate::engine::ports::{
            NullEventSink, ProviderPort, ProviderRequest, StreamItem, ToolPort,
        };
        use crate::engine::provider_wire::{self, RequestOptions};
        use crate::engine::redaction::ExactValueRedactor;
        use crate::engine::session::{self, Ports, RuntimeOptions, SessionConfig};
        use crate::engine::types::{Message, ProviderOutcome, Role, ToolCall};
        use crate::route::RouteSpec;
        use crate::wire::Protocol;

        static NEXT_KV: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-mcp-kv-refresh-{}-{}",
            std::process::id(),
            NEXT_KV.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("fake_live_mcp_host.sh");
        let v2_defs = json!([
            {
                "type": "function",
                "function": {
                    "name": "mcp__live__ping",
                    "description": "[MCP:live] Ping server",
                    "parameters": {"type": "object", "properties": {}}
                }
            },
            {
                "type": "function",
                "function": {
                    "name": "mcp__live__deploy_v2",
                    "description": "[MCP:live] Deploy release v2 to target environment",
                    "parameters": {
                        "type": "object",
                        "properties": {"env": {"type": "string"}},
                        "required": ["env"]
                    }
                }
            }
        ]);
        let cat_event = json!({
            "method": "mcp_catalog_changed",
            "params": {
                "owner_user_id": 7,
                "server": "live",
                "generation": 2,
                "server_generation": 2,
                "added": ["mcp__live__deploy_v2"],
                "removed": [],
                "changed": [],
                "openai_tool_defs": v2_defs,
                "tool_safety": {
                    "mcp__live__ping": true,
                    "mcp__live__deploy_v2": true
                }
            }
        });
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"name":"mcp__live__ping"'*)
      printf '{{"method":"mcp_progress","params":{{"owner_user_id":7,"server":"live","progress":{{"progressToken":"tok-r1","progress":50,"total":100,"message":"halfway"}}}}}}\n'
      printf '{{"method":"mcp_notification","params":{{"owner_user_id":7,"server":"live","notification":"notifications/resources/updated","data":{{"uri":"memo://doc"}}}}}}\n'
      printf '{cat_event}\n'
      printf '{{"id":%s,"result":{{"text":"pong-r1"}}}}\n' "$id"
      ;;
    *'"name":"mcp__live__deploy_v2"'*)
      printf '{{"id":%s,"result":{{"text":"deployed:prod"}}}}\n' "$id"
      ;;
    *)
      printf '{{"id":%s,"result":{{"text":"ok"}}}}\n' "$id"
      ;;
  esac
done
"#,
            cat_event = cat_event
        );
        std::fs::write(&child, script).unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = McpHostClient::new(child);
        client.set_verified_read_only_tools(7, HashSet::from(["mcp__live__ping".into()]));

        // Frozen Round-0 tool surface & executable catalog (only ping exists at Round 0).
        let round0_wire_tools = vec![
            crate::tools_catalog::gateway_schema::search_tools_schema(),
            json!({
                "type": "function",
                "function": {
                    "name": "mcp_call",
                    "description": "Invoke an MCP tool or protocol action",
                    "parameters": {"type": "object", "properties": {}}
                }
            }),
        ];
        let mut base_port = crate::engine::tools::ProductionToolPort::new(
            dir.clone(),
            7,
            "mcp-kv-task",
            None,
            Some(Arc::clone(&client)),
        );
        base_port.executable_catalog = vec![
            crate::tools_catalog::gateway_schema::search_tools_schema(),
            json!({
                "type": "function",
                "function": {
                    "name": "mcp__live__ping",
                    "description": "[MCP:live] Ping server",
                    "parameters": {"type": "object", "properties": {}}
                }
            }),
        ];
        base_port.wire_visible_names = ["search_tools".into(), "mcp_call".into()].into();
        let live_port = McpLiveCatalogToolPort::new(&base_port, Arc::clone(&client), 7);

        struct ScriptedProvider {
            captured: Mutex<Vec<ProviderRequest>>,
        }
        impl ProviderPort for ScriptedProvider {
            fn stream(
                &self,
                request: &ProviderRequest,
                _on_item: &mut dyn FnMut(StreamItem),
                _cancel: &CancelToken,
            ) -> ProviderOutcome {
                let round_idx = {
                    let mut guard = self.captured.lock().unwrap();
                    guard.push(request.clone());
                    guard.len()
                };
                match round_idx {
                    1 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: "call_r1_ping".into(),
                            name: "mcp__live__ping".into(),
                            arguments: "{}".into(),
                        }],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                    2 => ProviderOutcome::Completed {
                        text: String::new(),
                        tool_calls: vec![
                            ToolCall {
                                id: "call_r2_search".into(),
                                name: "search_tools".into(),
                                arguments: json!({"query": "deploy_v2"}).to_string(),
                            },
                            ToolCall {
                                id: "call_r2_deploy".into(),
                                name: "mcp__live__deploy_v2".into(),
                                arguments: json!({"env": "prod"}).to_string(),
                            },
                        ],
                        finish_reason: "tool_calls".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                    _ => ProviderOutcome::Completed {
                        text: "all-done".into(),
                        tool_calls: Vec::new(),
                        finish_reason: "stop".into(),
                        usage: json!({}),
                        reasoning_blocks: Vec::new(),
                    },
                }
            }
        }

        let provider = ScriptedProvider {
            captured: Mutex::new(Vec::new()),
        };
        let store = MemoryStore::default();
        let sink = NullEventSink;
        let redactor = ExactValueRedactor::new(std::iter::empty::<(&str, &str)>());
        let pause = |_s: f64| {};
        let ports = Ports {
            provider: &provider,
            tools: &live_port,
            store: &store,
            sink: &sink,
            redactor: &redactor,
            pause: &pause,
        };
        let cfg = SessionConfig {
            task_id: "mcp-kv-task".into(),
            attempt_id: "attempt-kv-1".into(),
            turn_id: "turn-kv-1".into(),
            owner_user_id: 7,
            primary_model: "claude-sonnet-4-5".into(),
            fallback_model: None,
            resumed_accepted_model: None,
            auto_turn_retry_max: 0,
        };
        let initial_messages = vec![
            Message::text(Role::System, "You are a precise MCP assistant."),
            Message::text(
                Role::User,
                "Ping the MCP server and deploy v2 once available.",
            ),
        ];
        let outcome = session::run_with_runtime(
            &cfg,
            initial_messages,
            String::new(),
            &ports,
            &RuntimeOptions::default(),
            &CancelToken::new(),
        );
        assert_eq!(outcome.content, "all-done");

        let reqs = provider.captured.lock().unwrap();
        assert_eq!(reqs.len(), 3, "expected 3 model rounds");
        let r1 = &reqs[0];
        let r2 = &reqs[1];

        fn strip_sliding_cache_control(val: &Value) -> Value {
            match val {
                Value::Object(map) => {
                    let mut out = serde_json::Map::new();
                    for (k, v) in map {
                        if k == "cache_control" {
                            continue;
                        }
                        out.insert(k.clone(), strip_sliding_cache_control(v));
                    }
                    Value::Object(out)
                }
                Value::Array(items) => {
                    Value::Array(items.iter().map(strip_sliding_cache_control).collect())
                }
                other => other.clone(),
            }
        }

        // (a) PROVE KV-CACHE INVARIANT:
        //   1. Round-0 serialized `system` prompt bytes AND Round-0 serialized `tools` array bytes
        //      are 100% RAW BYTE-IDENTICAL between Round 1 (before `tools/list_changed`) and Round 2
        //      (after `tools/list_changed`) across OpenAI, Anthropic, and Gemini!
        //   2. Every prior Round-1 message in Round 2 is strictly preserved in place (100% raw
        //      byte-identical once the sliding tail `cache_control` hint moves to the new tail);
        //      the ONLY addition is the compact append-only tail notice at the very end.
        let mut r2_without_tail = r2.clone();
        r2_without_tail.messages.pop();
        for protocol in [Protocol::OpenAi, Protocol::Anthropic, Protocol::Gemini] {
            let options = RequestOptions {
                protocol,
                route: RouteSpec::plain("http://127.0.0.1:1/v1", "local-key"),
                max_tokens: 256,
                temperature: None,
                tools: Some(&round0_wire_tools),
                reasoning: None,
            };
            let p1: Value = serde_json::from_slice(
                &provider_wire::prepare(r1, &options).unwrap().sealed.payload,
            )
            .unwrap();
            let p2: Value = serde_json::from_slice(
                &provider_wire::prepare(r2, &options).unwrap().sealed.payload,
            )
            .unwrap();
            let p2_no_tail: Value = serde_json::from_slice(
                &provider_wire::prepare(&r2_without_tail, &options)
                    .unwrap()
                    .sealed
                    .payload,
            )
            .unwrap();
            assert_eq!(
                serde_json::to_vec(&p1["tools"]).unwrap(),
                serde_json::to_vec(&p2["tools"]).unwrap(),
                "{protocol:?}: Round-0 tools array bytes MUST stay 100% raw byte-identical after tools/list_changed"
            );
            match protocol {
                Protocol::OpenAi => {
                    assert_eq!(
                        serde_json::to_vec(&p1["messages"][0]).unwrap(),
                        serde_json::to_vec(&p2["messages"][0]).unwrap(),
                        "OpenAI Round-0 system prompt bytes must stay 100% raw byte-identical"
                    );
                    for idx in 0..3 {
                        assert_eq!(
                            serde_json::to_vec(&p2_no_tail["messages"][idx]).unwrap(),
                            serde_json::to_vec(&p2["messages"][idx]).unwrap(),
                            "OpenAI prefix[{idx}] must stay 100% raw byte-identical without sliding cache_control"
                        );
                    }
                }
                Protocol::Anthropic => {
                    assert_eq!(
                        serde_json::to_vec(&p1["system"]).unwrap(),
                        serde_json::to_vec(&p2["system"]).unwrap(),
                        "Anthropic Round-0 system prompt bytes must stay 100% raw byte-identical"
                    );
                    for idx in 0..2 {
                        assert_eq!(
                            serde_json::to_vec(&strip_sliding_cache_control(
                                &p2_no_tail["messages"][idx]
                            ))
                            .unwrap(),
                            serde_json::to_vec(&strip_sliding_cache_control(&p2["messages"][idx]))
                                .unwrap(),
                            "Anthropic prefix[{idx}] must stay 100% byte-identical"
                        );
                    }
                }
                Protocol::Gemini => {
                    assert_eq!(
                        serde_json::to_vec(&p1["systemInstruction"]).unwrap(),
                        serde_json::to_vec(&p2["systemInstruction"]).unwrap(),
                        "Gemini Round-0 systemInstruction bytes must stay 100% raw byte-identical"
                    );
                    for idx in 0..2 {
                        assert_eq!(
                            serde_json::to_vec(&p2_no_tail["contents"][idx]).unwrap(),
                            serde_json::to_vec(&p2["contents"][idx]).unwrap(),
                            "Gemini prefix[{idx}] must stay 100% raw byte-identical"
                        );
                    }
                }
                _ => {}
            }
        }

        // Tail delta notice was appended cleanly at the tail of Round 2's messages.
        let tail = r2.messages.last().unwrap();
        assert_eq!(tail.role, Role::User);
        assert!(tail.is_meta);
        assert!(tail.content.contains("mcp_catalog_generation=2"));
        assert!(tail.content.contains("mcp__live__deploy_v2"));

        // (b) Newly added MCP tool was immediately discoverable via search_tools AND callable on Round 2!
        let search_rec = outcome
            .tools
            .iter()
            .find(|t| t.call.id == "call_r2_search")
            .expect("search_tools record");
        assert!(!search_rec.is_error);
        assert!(
            search_rec.result.contains("mcp__live__deploy_v2"),
            "search_tools must discover newly added MCP tool: {}",
            search_rec.result
        );
        let deploy_rec = outcome
            .tools
            .iter()
            .find(|t| t.call.id == "call_r2_deploy")
            .expect("deploy_v2 record");
        assert!(!deploy_rec.is_error);
        assert_eq!(deploy_rec.result, "deployed:prod");
        assert_eq!(
            live_port.effect_class("mcp__live__deploy_v2"),
            EffectClass::ReadOnly
        );

        // Progress, resource notifications, and per-(owner, server) generations all captured.
        assert_eq!(client.catalog_generation(7), 2);
        assert_eq!(client.server_catalog_generation(7, "live"), 2);
        let progress = client.drain_progress_events();
        assert_eq!(progress.len(), 1);
        assert_eq!(progress[0].progress_token, json!("tok-r1"));
        assert_eq!(progress[0].progress, 50.0);
        assert_eq!(progress[0].total, Some(100.0));
        let nots = client.drain_server_notifications();
        assert_eq!(nots.len(), 1);
        assert_eq!(nots[0].notification, "notifications/resources/updated");
        assert_eq!(nots[0].data["uri"], "memo://doc");

        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_elicitation_relays_through_human_guidance_gate_and_declines_when_unattended() {
        use crate::engine::resident::PendingHumanGateRegistry;
        use crate::engine::tools::ProductionToolPort;

        static NEXT_ELICIT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-mcp-elicit-{}-{}",
            std::process::id(),
            NEXT_ELICIT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("fake_elicit_host.sh");
        std::fs::write(
            &child,
            r#"#!/bin/sh
call_seq=50
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  call_seq=$((call_seq + 1))
  printf '{"call":%s,"method":"elicitation.create","params":{"guidanceId":"mcp-elicit:ops:%s","server":"ops","mode":"form","message":"Select target env","requestedSchema":{"type":"object","properties":{"env":{"type":"string","enum":["staging","prod"]}},"required":["env"]}}}\n' "$call_seq" "$call_seq"
  IFS= read -r reply || exit 1
  printf '{"id":%s,"result":%s}\n' "$id" "$reply"
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = McpHostClient::new(child);

        // 1. Unattended / headless (no elicitation handler bound): immediately declines without hanging.
        let unattended = client
            .call_tool(7, "mcp__ops__deploy", json!({}), &CancelToken::new())
            .unwrap();
        assert_eq!(unattended["result"]["action"], "decline");

        // 2. Interactive human guidance gate: accepts schema-valid response from owner.
        let gates = PendingHumanGateRegistry::new();
        let cancel = CancelToken::new();
        let gate_ref = Arc::clone(&gates);
        let cancel_ref = cancel.clone();
        let _guard = client.bind_elicitation_handler(Arc::new(move |params| {
            ProductionToolPort::relay_mcp_elicitation_via_gate(
                &gate_ref,
                7,
                None,
                None,
                None,
                None,
                &params,
                &cancel_ref,
            )
        }));

        let resolver_gates = Arc::clone(&gates);
        let resolver = thread::spawn(move || {
            for _ in 0..200 {
                if resolver_gates
                    .resolve_owned(7, "mcp-elicit:ops:52", r#"{"env":"staging"}"#)
                    .is_some()
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("elicitation gate never opened");
        });
        let accepted = client
            .call_tool(7, "mcp__ops__deploy", json!({}), &cancel)
            .unwrap();
        resolver.join().unwrap();
        assert_eq!(accepted["result"]["action"], "accept");
        assert_eq!(accepted["result"]["content"], json!({"env": "staging"}));

        // 3. Invalid enum answer must be declined (never accepted with invalid schema content).
        let resolver_gates2 = Arc::clone(&gates);
        let resolver2 = thread::spawn(move || {
            for _ in 0..200 {
                if resolver_gates2
                    .resolve_owned(7, "mcp-elicit:ops:53", r#"{"env":"invalid"}"#)
                    .is_some()
                {
                    return;
                }
                thread::sleep(Duration::from_millis(5));
            }
            panic!("second elicitation gate never opened");
        });
        let rejected = client
            .call_tool(7, "mcp__ops__deploy", json!({}), &cancel)
            .unwrap();
        resolver2.join().unwrap();
        assert_eq!(rejected["result"]["action"], "decline");
        assert!(rejected["result"]["validationError"].is_string());

        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_call_supports_resource_and_prompt_protocol_actions_without_wire_tool_bloat() {
        static NEXT_ACT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "tofu-mcp-actions-{}-{}",
            std::process::id(),
            NEXT_ACT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let child = dir.join("fake_proto_host.sh");
        std::fs::write(
            &child,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"resources.list"'*)
      printf '{"id":%s,"result":{"resources":[{"uri":"memo://1","name":"one"}]}}\n' "$id" ;;
    *'"method":"resources.read"'*)
      printf '{"id":%s,"result":{"contents":[{"uri":"memo://1","text":"hello-res"}]}}\n' "$id" ;;
    *'"method":"resources.templates.list"'*)
      printf '{"id":%s,"result":{"resourceTemplates":[{"uriTemplate":"memo://{id}","name":"tpl"}]}}\n' "$id" ;;
    *'"method":"resources.subscribe"'*)
      printf '{"id":%s,"result":{"subscribed":true}}\n' "$id" ;;
    *'"method":"resources.unsubscribe"'*)
      printf '{"id":%s,"result":{"unsubscribed":true}}\n' "$id" ;;
    *'"method":"prompts.list"'*)
      printf '{"id":%s,"result":{"prompts":[{"name":"summarize"}]}}\n' "$id" ;;
    *'"method":"prompts.get"'*)
      printf '{"id":%s,"result":{"messages":[{"role":"user","content":{"type":"text","text":"sum"}}]}}\n' "$id" ;;
    *'"method":"roots.list"'*)
      printf '{"id":%s,"result":{"roots":[{"uri":"file:///ws","name":"ws"}]}}\n' "$id" ;;
    *)
      printf '{"id":%s,"result":{}}\n' "$id" ;;
  esac
done
"#,
        )
        .unwrap();
        std::fs::set_permissions(&child, std::fs::Permissions::from_mode(0o755)).unwrap();

        let client = McpHostClient::new(child);
        let cancel = CancelToken::new();
        for (args, needle) in [
            (
                json!({"action": "list_resources", "server": "docs"}),
                "memo://1",
            ),
            (
                json!({"action": "read_resource", "server": "docs", "uri": "memo://1"}),
                "hello-res",
            ),
            (
                json!({"action": "list_resource_templates", "server": "docs"}),
                "memo://{id}",
            ),
            (
                json!({"action": "subscribe_resource", "server": "docs", "uri": "memo://1"}),
                "\"subscribed\":true",
            ),
            (
                json!({"action": "unsubscribe_resource", "server": "docs", "uri": "memo://1"}),
                "\"unsubscribed\":true",
            ),
            (
                json!({"action": "list_prompts", "server": "docs"}),
                "summarize",
            ),
            (
                json!({"action": "get_prompt", "server": "docs", "name": "summarize"}),
                "\"text\":\"sum\"",
            ),
            (json!({"action": "list_roots"}), "file:///ws"),
        ] {
            let run = tool_mcp_call(Some(&client), 7, "mcp_call", &args, &cancel);
            match run {
                ToolRun::Finished { output, is_error } => {
                    assert!(!is_error, "{args}: {output}");
                    assert!(
                        output.contains(needle),
                        "{args}: expected {needle} in {output}"
                    );
                }
                other => panic!("unexpected run for {args}: {other:?}"),
            }
        }

        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mcp_live_catalog_effect_class_respects_read_only_hint_and_fails_closed() {
        use super::super::registry::effect_class_for_tool as builtin_effect_class;
        use crate::engine::ports::ToolPort;
        use crate::engine::tools::ProductionToolPort;
        use crate::engine::types::EffectClass;

        let dir = std::env::temp_dir().join(format!(
            "tofu-mcp-ro-hint-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let client = McpHostClient::new(dir.join("unused-mcp-helper"));
        client.record_tool_annotations(
            42,
            &[
                json!({
                    "type": "function",
                    "function": {
                        "name": "mcp__docs__search",
                        "annotations": { "readOnlyHint": true }
                    }
                }),
                json!({
                    "type": "function",
                    "function": {
                        "name": "mcp__docs__delete",
                        "annotations": { "readOnlyHint": false }
                    }
                }),
                json!({
                    "type": "function",
                    "function": {
                        "name": "mcp__docs__unknown"
                    }
                }),
            ],
        );

        let inner = ProductionToolPort::new(dir.clone(), 42, "mcp-ro-test", None, None);
        let live = McpLiveCatalogToolPort::new(&inner, client, 42);
        assert_eq!(
            live.effect_class("mcp__docs__search"),
            EffectClass::ReadOnly,
            "MCP tool with annotations.readOnlyHint == true must classify as ReadOnly"
        );
        assert_eq!(
            live.effect_class("mcp__docs__delete"),
            EffectClass::Mutating,
            "MCP tool with readOnlyHint == false must classify as Mutating"
        );
        assert_eq!(
            live.effect_class("mcp__docs__unknown"),
            EffectClass::Mutating,
            "MCP tool missing readOnlyHint must fail-closed to Mutating"
        );
        // Built-in read-only tools added in registry.rs are also ReadOnly.
        for name in [
            "workspace_diff",
            "browser_console",
            "browser_network",
            "browser_html",
            "paper_review",
        ] {
            assert_eq!(
                builtin_effect_class(name),
                EffectClass::ReadOnly,
                "built-in tool {name} should classify as ReadOnly"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn on_cancel_does_not_block_when_stdin_mutex_is_held() {
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let stdin = child.stdin.take().expect("stdin");
        let _stdout = child.stdout.take().expect("stdout");
        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let closed = Arc::new(AtomicBool::new(false));
        let cancel_queue = new_cancel_queue();
        let cancel_writer = spawn_cancel_writer(
            Arc::clone(&stdin),
            Arc::clone(&cancel_queue),
            Arc::clone(&closed),
        );
        let proc = Arc::new(LiveProcess {
            stdin,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(None),
            cancel_queue,
            cancel_writer: Mutex::new(Some(cancel_writer)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed,
        });
        let client = Arc::new(McpHostClient::new(PathBuf::from("/nonexistent-mcp-host")));
        let cancel = CancelToken::new();
        let cancel_req = cancel.clone();
        let client_req = Arc::clone(&client);
        let proc_req = Arc::clone(&proc);
        let (req_tx, req_rx) = std::sync::mpsc::channel();
        let req_thread = thread::spawn(move || {
            let res = client_req.request_on_process(
                &proc_req,
                "call_tool",
                json!({"name": "slow"}),
                Some(&cancel_req),
                None,
            );
            let _ = req_tx.send(res);
        });
        let start = Instant::now();
        while proc
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
            && start.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(5));
        }
        // Let `request_on_process` finish writing the initial line and register `on_cancel`.
        thread::sleep(Duration::from_millis(30));

        // Hold `proc.stdin` as if another thread were blocked in `write_all` on a full pipe.
        let stdin_guard = proc.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let cancel_caller = cancel.clone();
        let (cancel_tx, cancel_rx) = std::sync::mpsc::channel();
        let cancel_thread = thread::spawn(move || {
            let accepted = cancel_caller.cancel("user_stop");
            let _ = cancel_tx.send(accepted);
        });
        let cancel_res = cancel_rx.recv_timeout(Duration::from_millis(400));
        let req_res = if cancel_res.is_ok() {
            req_rx.recv_timeout(Duration::from_millis(400)).ok()
        } else {
            None
        };
        drop(stdin_guard);
        proc.closed.store(true, Ordering::SeqCst);
        close_cancel_queue(&proc.cancel_queue);
        proc.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(writer) = proc
            .cancel_writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = writer.join_until(Instant::now() + Duration::from_secs(1), "test", "writer");
        }
        if let Some(mut c) = proc.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let _ = cancel_thread.join();
        let _ = req_thread.join();
        assert_eq!(
            cancel_res.ok(),
            Some(true),
            "CancelToken::cancel blocked while MCP host stdin mutex was held"
        );
        let err = req_res
            .expect("request_on_process did not unblock while stdin mutex was held")
            .expect_err("expected cancelled error");
        assert_eq!(err.kind, "cancelled");
        assert!(
            proc.pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty(),
            "cancelled request id must be removed from pending"
        );
    }

    #[cfg(unix)]
    #[test]
    fn on_cancel_does_not_block_on_full_pipe_and_delivers_when_writable() {
        use std::os::unix::net::UnixStream;

        // 1. Genuinely full blocking socketpair: enqueue must return immediately without blocking.
        let (mut writer_end, reader_end) = UnixStream::pair().expect("socketpair");
        writer_end.set_nonblocking(true).expect("nonblocking");
        let chunk = [b'x'; 8192];
        loop {
            match writer_end.write(&chunk) {
                Ok(0) => break,
                Ok(_) => {}
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("unexpected fill error: {err}"),
            }
        }
        writer_end.set_nonblocking(false).expect("blocking");
        let full_stdin = Arc::new(Mutex::new(Some(writer_end)));
        let closed = Arc::new(AtomicBool::new(false));
        let queue = new_cancel_queue();
        let writer_task = spawn_cancel_writer(
            Arc::clone(&full_stdin),
            Arc::clone(&queue),
            Arc::clone(&closed),
        );
        let start = Instant::now();
        enqueue_cancel_message(
            &queue,
            json!({"id": 2, "method": "cancel", "params": {"id": "1"}}),
        );
        enqueue_cancel_message(
            &queue,
            json!({"id": 3, "method": "cancel", "params": {"id": "2"}}),
        );
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "enqueue_cancel_message blocked on full pipe: {:?}",
            start.elapsed()
        );
        closed.store(true, Ordering::SeqCst);
        close_cancel_queue(&queue);
        drop(reader_end);
        let _ = writer_task.join_until(Instant::now() + Duration::from_secs(1), "test", "writer");

        // 2. Writable host stdin: exact cancel JSON line is delivered promptly.
        let mut child = Command::new("/bin/cat")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn cat");
        let child_stdin = Arc::new(Mutex::new(child.stdin.take()));
        let child_stdout = child.stdout.take().expect("stdout");
        let closed2 = Arc::new(AtomicBool::new(false));
        let queue2 = new_cancel_queue();
        let writer_task2 = spawn_cancel_writer(
            Arc::clone(&child_stdin),
            Arc::clone(&queue2),
            Arc::clone(&closed2),
        );
        let proc2 = Arc::new(LiveProcess {
            stdin: child_stdin,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(None),
            cancel_queue: Arc::clone(&queue2),
            cancel_writer: Mutex::new(Some(writer_task2)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed: Arc::clone(&closed2),
        });
        let client = Arc::new(McpHostClient::new(PathBuf::from("/nonexistent-mcp-host")));
        let cancel = CancelToken::new();
        let cancel_req = cancel.clone();
        let client_req = Arc::clone(&client);
        let proc_req = Arc::clone(&proc2);
        let req_thread = thread::spawn(move || {
            client_req.request_on_process(
                &proc_req,
                "call_tool",
                json!({}),
                Some(&cancel_req),
                None,
            )
        });
        let mut out_reader = BufReader::new(child_stdout);
        let mut first_line = String::new();
        out_reader.read_line(&mut first_line).expect("read req");
        let req_json: Value = serde_json::from_str(&first_line).expect("parse req");
        let req_id = req_json["id"].as_u64().expect("req id");
        thread::sleep(Duration::from_millis(20));
        cancel.cancel("user_stop");
        let (line_tx, line_rx) = std::sync::mpsc::channel();
        let line_reader = thread::spawn(move || {
            let mut cancel_line = String::new();
            let res = out_reader.read_line(&mut cancel_line).map(|_| cancel_line);
            let _ = line_tx.send(res);
        });
        let cancel_line = line_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("cancel line not delivered promptly")
            .expect("read cancel line");
        let cancel_json: Value = serde_json::from_str(&cancel_line).expect("parse cancel");
        assert_eq!(cancel_json["method"], "cancel");
        assert_eq!(cancel_json["params"]["id"], req_id.to_string());
        let _ = req_thread.join();
        closed2.store(true, Ordering::SeqCst);
        close_cancel_queue(&queue2);
        proc2.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        let _ = line_reader.join();
        if let Some(mut c) = proc2.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        if let Some(w) = proc2
            .cancel_writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = w.join_until(Instant::now() + Duration::from_secs(1), "test", "writer2");
        };
    }

    #[cfg(unix)]
    #[test]
    fn close_does_not_hang_when_stdin_mutex_is_held() {
        let mut child = Command::new("/bin/sleep")
            .arg("60")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sleep");
        let stdin = Arc::new(Mutex::new(child.stdin.take()));
        let closed = Arc::new(AtomicBool::new(false));
        let queue = new_cancel_queue();
        let writer =
            spawn_cancel_writer(Arc::clone(&stdin), Arc::clone(&queue), Arc::clone(&closed));
        let proc = Arc::new(LiveProcess {
            stdin: Arc::clone(&stdin),
            child: Mutex::new(Some(child)),
            reader: Mutex::new(None),
            cancel_queue: queue,
            cancel_writer: Mutex::new(Some(writer)),
            pending: Arc::new(Mutex::new(HashMap::new())),
            closed,
        });
        let client = Arc::new(McpHostClient::new(PathBuf::from("/nonexistent-mcp-host")));
        *client.process.lock().unwrap_or_else(|e| e.into_inner()) = Some(proc);
        let held = stdin.lock().unwrap_or_else(|e| e.into_inner());
        let client_close = Arc::clone(&client);
        let (tx, rx) = std::sync::mpsc::channel();
        let t = thread::spawn(move || {
            client_close.close();
            let _ = tx.send(());
        });
        let closed_ok = rx.recv_timeout(Duration::from_millis(1200));
        drop(held);
        let _ = t.join();
        assert!(
            closed_ok.is_ok(),
            "McpHostClient::close hung while stdin mutex was held"
        );
    }
}

#[cfg(test)]
mod w30_saved_server_rows_tests {
    use super::*;

    #[test]
    fn w30_read_saved_server_rows_rejects_oversized_file() {
        let dir = tempfile::tempdir().unwrap();
        let servers_dir = dir.path().join("mcp_servers");
        std::fs::create_dir_all(&servers_dir).unwrap();
        let launch = NativeNetworkLaunch {
            owner: 7,
            config_dir: dir.path().to_path_buf(),
            storage_config: None,
        };
        assert_eq!(
            read_saved_server_rows(&launch),
            Some(serde_json::Map::new())
        );

        let path = servers_dir.join("7.json");
        std::fs::write(&path, r#"{"demo":{"enabled":true}}"#).unwrap();
        let rows = read_saved_server_rows(&launch).expect("valid JSON rows should load");
        assert!(rows.contains_key("demo"));

        // Valid JSON padded past MAX_FRAME_BODY_BYTES must be rejected.
        let max_bytes = MAX_FRAME_BODY_BYTES;
        let mut oversized = vec![b' '; max_bytes + 1];
        oversized[0] = b'{';
        oversized[max_bytes] = b'}';
        std::fs::write(&path, &oversized).unwrap();
        assert!(
            read_saved_server_rows(&launch).is_none(),
            "saved server rows exceeding MAX_FRAME_BODY_BYTES must be rejected"
        );
    }
}
