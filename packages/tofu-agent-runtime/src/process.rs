//! Bounded JSON-RPC 2.0 line transport for a vendor agent CLI.
//!
//! The child is an owned process group. Requests, server requests and
//! notifications share one reader; a malformed or oversized frame fails the
//! transport instead of being skipped silently. No credential material is
//! logged or placed in an error message.

use crate::approval::{ApprovalBroker, ApprovalDecision, ApprovalEvent, ApprovalMode, ServerReply};
use crate::contracts::RuntimeError;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DEFAULT_MAX_LINE_BYTES: usize = 1024 * 1024;
pub const DEFAULT_NOTIFICATION_BUFFER: usize = 1024;
const TERMINATE_GRACE: Duration = Duration::from_millis(1000);
const TERMINATE_POLL: Duration = Duration::from_millis(10);

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn push_unique_dir(dirs: &mut Vec<PathBuf>, dir: PathBuf) {
    if !dir.as_os_str().is_empty() && !dirs.iter().any(|existing| existing == &dir) {
        dirs.push(dir);
    }
}

/// Non-secret user/toolchain directory env vars consulted by [`resolve_cli_executable`]
/// when a long-lived daemon inherits a stale ephemeral shell `PATH` (for example
/// `fnm_multishells/<pid>/bin` after its spawning shell exits).
pub(crate) const TOOLCHAIN_ENV_VARS: &[&str] = &[
    "XDG_DATA_HOME",
    "FNM_DIR",
    "NVM_DIR",
    "PNPM_HOME",
    "VOLTA_HOME",
    "BUN_INSTALL",
];

/// Single authority for locating an external agent CLI (`codex`, `claude`, `opencode`, `agy`).
///
/// Honors a non-empty `explicit` path strictly (never silently substituting a different binary).
/// Otherwise searches `environment["PATH"]` first, then standard stable user and toolchain
/// manager `bin` directories derived from `environment` (never probing unpassed host globals).
pub(crate) fn resolve_cli_executable(
    explicit: &str,
    executable_name: &str,
    environment: &BTreeMap<String, String>,
) -> Option<PathBuf> {
    resolve_cli_executable_with_extra_dirs(explicit, executable_name, environment, &[])
}

pub(crate) fn resolve_cli_executable_with_extra_dirs(
    explicit: &str,
    executable_name: &str,
    environment: &BTreeMap<String, String>,
    extra_home_bins: &[&str],
) -> Option<PathBuf> {
    let trimmed = explicit.trim();
    if !trimmed.is_empty() {
        let path = PathBuf::from(trimmed);
        return path.is_file().then_some(path);
    }
    if executable_name.trim().is_empty() {
        return None;
    }

    let env_dir = |key: &str| -> Option<&Path> {
        environment
            .get(key)
            .map(|value| value.trim())
            .filter(|value| !value.is_empty())
            .map(Path::new)
    };

    let mut search = Vec::new();
    if let Some(path_env) = environment.get("PATH") {
        for dir in std::env::split_paths(path_env) {
            push_unique_dir(&mut search, dir);
        }
    }
    let home = env_dir("HOME");
    let xdg_data = env_dir("XDG_DATA_HOME");
    if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".local/bin"));
        push_unique_dir(&mut search, h.join(".opencode/bin"));
        for rel in extra_home_bins {
            let clean = rel.trim().trim_start_matches('/');
            if !clean.is_empty() {
                push_unique_dir(&mut search, h.join(clean));
            }
        }
    }
    if let Some(fnm) = env_dir("FNM_DIR") {
        push_unique_dir(&mut search, fnm.join("aliases/default/bin"));
    }
    if let Some(xdg) = xdg_data {
        push_unique_dir(&mut search, xdg.join("fnm/aliases/default/bin"));
    }
    if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".local/share/fnm/aliases/default/bin"));
        push_unique_dir(&mut search, h.join(".fnm/aliases/default/bin"));
    }
    if let Some(pnpm) = env_dir("PNPM_HOME") {
        push_unique_dir(&mut search, pnpm.to_path_buf());
    }
    if let Some(xdg) = xdg_data {
        push_unique_dir(&mut search, xdg.join("pnpm"));
    }
    if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".local/share/pnpm"));
    }
    if let Some(volta) = env_dir("VOLTA_HOME") {
        push_unique_dir(&mut search, volta.join("bin"));
    } else if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".volta/bin"));
    }
    if let Some(nvm) = env_dir("NVM_DIR") {
        push_unique_dir(&mut search, nvm.join("current/bin"));
    } else if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".nvm/current/bin"));
    }
    if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".npm-global/bin"));
    }
    if let Some(bun) = env_dir("BUN_INSTALL") {
        push_unique_dir(&mut search, bun.join("bin"));
    } else if let Some(h) = home {
        push_unique_dir(&mut search, h.join(".bun/bin"));
    }
    #[cfg(unix)]
    push_unique_dir(&mut search, PathBuf::from("/usr/local/bin"));

    search
        .into_iter()
        .map(|dir| dir.join(executable_name))
        .find(|candidate| is_executable_file(candidate))
}

/// Ensure a resolved CLI executable's parent directory is present in `environment["PATH"]`
/// so wrapper shebangs such as `#!/usr/bin/env node` find their matching sibling runtime
/// even when the executable was recovered outside a stale daemon `PATH`.
pub(crate) fn ensure_executable_dir_in_path(
    executable: &Path,
    environment: &mut BTreeMap<String, String>,
) {
    let Some(parent) = executable.parent().filter(|dir| dir.is_absolute()) else {
        return;
    };
    let mut dirs: Vec<PathBuf> = environment
        .get("PATH")
        .map(|value| std::env::split_paths(value).collect())
        .unwrap_or_default();
    if dirs.iter().any(|dir| dir == parent) {
        return;
    }
    dirs.insert(0, parent.to_path_buf());
    if let Ok(joined) = std::env::join_paths(&dirs) {
        if let Some(text) = joined.to_str() {
            environment.insert("PATH".to_string(), text.to_string());
        }
    }
}

fn extract_retry_after_ms(data: Option<&Value>) -> Option<u64> {
    let map = data?.as_object()?;
    if let Some(ms) = map
        .get("retryAfterMs")
        .or_else(|| map.get("retry_after_ms"))
        .and_then(Value::as_u64)
        .filter(|ms| *ms > 0)
    {
        return Some(ms);
    }
    map.get("retryAfterSeconds")
        .or_else(|| map.get("retry_after_seconds"))
        .and_then(Value::as_u64)
        .filter(|secs| *secs > 0)
        .map(|secs| secs.saturating_mul(1_000))
}

/// Map a vendor JSON-RPC error object to a typed local error.
///
/// Inspects structured `error.data` fields (`errorName`, `type`, `status`,
/// `retryAfterMs`, `details`) before falling back to local pattern matching on
/// `error.message`. Raw vendor text is NEVER forwarded (diagnostics boundary).
fn classify_rpc_error_value(error: &Value) -> RuntimeError {
    let code = error.get("code").and_then(Value::as_i64).unwrap_or(0);
    let message = error.get("message").and_then(Value::as_str).unwrap_or("");
    let data = error.get("data");
    classify_rpc_error_parts(code, message, data)
}

#[cfg(test)]
fn classify_rpc_error(code: i64, message: &str) -> RuntimeError {
    classify_rpc_error_parts(code, message, None)
}

fn classify_rpc_error_parts(code: i64, message: &str, data: Option<&Value>) -> RuntimeError {
    let retry_after_ms = extract_retry_after_ms(data);
    let data_obj = data.and_then(Value::as_object);
    let error_name = data_obj
        .and_then(|map| {
            map.get("errorName")
                .or_else(|| map.get("type"))
                .or_else(|| map.get("error"))
                .or_else(|| map.get("code"))
                .and_then(Value::as_str)
        })
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    // Priority 1: authoritative vendor-structured errorName (e.g. OpenCode ACP
    // `ACPServiceFailureError` carries `data.errorName = "provider.go-limit"`).
    match error_name.as_str() {
        "provider.free-limit" | "freeusagelimiterror" => {
            return RuntimeError::unavailable_with_retry("free_limit_exceeded", retry_after_ms);
        }
        "provider.go-limit" | "gousagelimiterror" => {
            return RuntimeError::unavailable_with_retry("go_limit_exceeded", retry_after_ms);
        }
        "provider.budget-limit" | "provider.model-budget-limit" | "budgetlimiterror" => {
            return RuntimeError::unavailable_with_retry("budget_limit_exceeded", retry_after_ms);
        }
        "provider.quota"
        | "provider.chatgpt-limit"
        | "provider.chatgpt-workspace-limit"
        | "insufficient_quota"
        | "quota_exceeded" => {
            return RuntimeError::unavailable_with_retry("quota_exceeded", retry_after_ms);
        }
        "provider.rate-limit" | "rate_limit_exceeded" => {
            return RuntimeError::unavailable_with_retry("rate_limit_exceeded", retry_after_ms);
        }
        "provider.auth" | "provider.go-access" => {
            return RuntimeError::auth_required("runtime_auth_required");
        }
        "provider.timeout" => {
            return RuntimeError::unavailable_with_retry("upstream_timeout", retry_after_ms);
        }
        "provider.transport" => {
            return RuntimeError::unavailable_with_retry("upstream_network_error", retry_after_ms);
        }
        "provider.internal" | "serverunavailable" => {
            return RuntimeError::unavailable_with_retry("upstream_internal_error", retry_after_ms);
        }
        "provider.content-filter" => {
            return RuntimeError::unavailable("content_filter");
        }
        "provider.invalid-request" => {
            return RuntimeError::unavailable("invalid_request");
        }
        "provider.invalid-output" => {
            return RuntimeError::unavailable("invalid_output");
        }
        "provider.no-route" | "provider.unknown" => {
            return RuntimeError::unavailable("model_unavailable");
        }
        "provider.unsupported-operation" => {
            return RuntimeError::unsupported("provider_operation");
        }
        "output-limit" => {
            return RuntimeError::unavailable("model_limit");
        }
        "permission.rejected" => {
            return RuntimeError::unavailable("permission_rejected");
        }
        "catalognotready" => {
            return RuntimeError::unavailable_with_retry("catalog_not_ready", retry_after_ms);
        }
        _ => {}
    }

    // Priority 2: local text classification over message + nested data detail
    // (never forwarded; catches CLIs or versions that omit `data.errorName`).
    let nested_detail = data_obj
        .and_then(|map| {
            map.get("details")
                .or_else(|| map.get("message"))
                .and_then(Value::as_str)
        })
        .unwrap_or("");
    let lower = if nested_detail.is_empty() {
        message.to_ascii_lowercase()
    } else {
        format!(
            "{} {}",
            message.to_ascii_lowercase(),
            nested_detail.to_ascii_lowercase()
        )
    };
    if lower.contains("freeusagelimit") || lower.contains("free usage limit") {
        return RuntimeError::unavailable_with_retry("free_limit_exceeded", retry_after_ms);
    }
    if lower.contains("gousagelimit")
        || lower.contains("go usage limit")
        || (lower.contains("opencode go") && lower.contains("usage limit"))
    {
        return RuntimeError::unavailable_with_retry("go_limit_exceeded", retry_after_ms);
    }
    if lower.contains("budgetlimit")
        || lower.contains("budget limit")
        || lower.contains("workspace usage limit")
        || lower.contains("spend limit for this model")
    {
        return RuntimeError::unavailable_with_retry("budget_limit_exceeded", retry_after_ms);
    }
    if lower.contains("insufficient_quota")
        || lower.contains("quota exceeded")
        || lower.contains("quota_exceeded")
        || lower.contains("usage limit reached")
        || lower.contains("credit balance is too low")
    {
        return RuntimeError::unavailable_with_retry("quota_exceeded", retry_after_ms);
    }
    if lower.contains("rate limit")
        || lower.contains("rate-limit")
        || lower.contains("rate_limit")
        || lower.contains("too many requests")
    {
        return RuntimeError::unavailable_with_retry("rate_limit_exceeded", retry_after_ms);
    }
    if code == -32602
        && (lower.contains("model not found")
            || data_obj.is_some_and(|map| map.contains_key("modelId")))
    {
        return RuntimeError::unavailable("model_unavailable");
    }
    if lower.contains("content filter")
        || lower.contains("content_filter")
        || lower.contains("content policy")
    {
        return RuntimeError::unavailable("content_filter");
    }
    // Leave JSON-RPC `-32000` (ACP AUTH_REQUIRED) as `Rpc { code: -32000 }` so
    // `AcpRuntime` methods (`authenticate_and_probe`, `logout`, `open_session`,
    // `run_turn`) apply vendor-specific login state handling; non-`-32000`
    // wrapped provider auth errors become typed `AuthRequired` directly.
    if code != -32000
        && (lower.contains("authentication required")
            || lower.contains("not logged in")
            || lower.contains("login required")
            || lower.contains("invalid api key"))
    {
        return RuntimeError::auth_required("runtime_auth_required");
    }

    // Priority 3: structured HTTP status carried in `error.data.status`.
    if let Some(status) = data_obj.and_then(|map| {
        map.get("status")
            .or_else(|| map.get("statusCode"))
            .or_else(|| map.get("httpStatus"))
            .and_then(Value::as_u64)
    }) {
        match status {
            401 => return RuntimeError::auth_required("runtime_auth_required"),
            402 => {
                return RuntimeError::unavailable_with_retry("quota_exceeded", retry_after_ms);
            }
            429 => {
                return RuntimeError::unavailable_with_retry("rate_limit_exceeded", retry_after_ms);
            }
            408 | 504 => {
                return RuntimeError::unavailable_with_retry("upstream_timeout", retry_after_ms);
            }
            500..=599 => {
                return RuntimeError::unavailable_with_retry(
                    "upstream_internal_error",
                    retry_after_ms,
                );
            }
            _ => {}
        }
    }

    RuntimeError::Rpc { code }
}

#[derive(Clone)]
pub struct CancelHandle {
    cancel_tx: SyncSender<Incoming>,
    subscribers: SubscriberMap,
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingMap,
    approvals: Arc<ApprovalBroker>,
    next_id: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    jsonrpc: Option<String>,
    lifetime_cancelled: Arc<AtomicBool>,
    one_shot: bool,
}

impl CancelHandle {
    /// Wake the active request and signal the turn loop to send its native
    /// interrupt/cancel. Safe to call from a control request on another thread.
    pub fn request_cancel(&self) {
        if self.one_shot {
            self.lifetime_cancelled.store(true, Ordering::SeqCst);
        }
        let _ = self.cancel_tx.try_send(Incoming::Cancelled);
        {
            let subscribers = self
                .subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for (_, sender) in subscribers.values() {
                let _ = sender.try_send(Incoming::Cancelled);
            }
        }
        self.approvals.cancel_all();
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for (_, sender) in pending.drain() {
            let _ = sender.send(Err(RuntimeError::Cancelled));
        }
    }

    /// Resolve one forwarded approval. Returns false when the id is no longer
    /// pending (already cancelled, resolved, or belonging to another runtime).
    pub fn resolve_approval(&self, approval_id: u64, decision: ApprovalDecision) -> bool {
        self.approvals.resolve(approval_id, decision)
    }

    /// Send one request without taking the runtime's session lock. Used for
    /// concurrent control operations such as `turn/steer` while `run_turn`
    /// owns the turn loop on another thread.
    pub fn request(&self, method: &str, params: Value) -> Result<Value, RuntimeError> {
        self.request_with_deadline(method, params, None)
    }

    fn request_with_deadline(
        &self,
        method: &str,
        params: Value,
        deadline: Option<Instant>,
    ) -> Result<Value, RuntimeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(RuntimeError::unavailable("agent_cli_closed"));
        }
        if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
            return Err(RuntimeError::unavailable("agent_cli_request_timeout"));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (sender, receiver) = mpsc::channel();
        {
            let mut pending = self
                .pending
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if self.lifetime_cancelled.load(Ordering::SeqCst) {
                return Err(RuntimeError::Cancelled);
            }
            pending.insert(id, sender);
        }
        let result = write_message(
            &self.stdin,
            self.jsonrpc.as_deref(),
            serde_json::json!({"id": id, "method": method, "params": params}),
        )
        .and_then(|()| match deadline {
            Some(deadline) => {
                match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(value) => value,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        Err(RuntimeError::unavailable("agent_cli_request_timeout"))
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        Err(RuntimeError::unavailable("agent_cli_closed"))
                    }
                }
            }
            None => receiver
                .recv()
                .unwrap_or_else(|_| Err(RuntimeError::unavailable("agent_cli_closed"))),
        });
        if result.is_err() {
            self.pending
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&id);
        }
        result
    }

    pub fn notify(&self, method: &str, params: Option<Value>) -> Result<(), RuntimeError> {
        if self.closed.load(Ordering::SeqCst) {
            return Err(RuntimeError::unavailable("agent_cli_closed"));
        }
        let mut message = serde_json::json!({"method": method});
        if let Some(params) = params {
            message["params"] = params;
        }
        write_message(&self.stdin, self.jsonrpc.as_deref(), message)
    }
}

#[derive(Debug)]
pub enum Incoming {
    Notification(Value),
    Response {
        id: u64,
        result: Result<Value, RuntimeError>,
    },
    Approval(ApprovalEvent),
    Cancelled,
    Closed,
}

type ServerHandler =
    dyn Fn(&str, &Value) -> Result<ServerReply, RuntimeError> + Send + Sync + 'static;
type PendingMap = Arc<Mutex<HashMap<u64, mpsc::Sender<Result<Value, RuntimeError>>>>>;
type SubscriberMap = Arc<Mutex<HashMap<String, (u64, SyncSender<Incoming>)>>>;

/// Per-thread multiplexed notification/approval subscription on a shared
/// [`JsonLineProcess`]. Dropping the subscription unregisters only its own
/// registration id so sibling threads are never disturbed.
pub struct ThreadSubscription {
    thread_id: String,
    sub_id: u64,
    receiver: Receiver<Incoming>,
    subscribers: SubscriberMap,
    closed: Arc<AtomicBool>,
    lifetime_cancelled: Arc<AtomicBool>,
}

impl ThreadSubscription {
    pub fn recv(&self) -> Result<Incoming, RuntimeError> {
        if self.lifetime_cancelled.load(Ordering::SeqCst) {
            return Err(RuntimeError::Cancelled);
        }
        match self.receiver.recv() {
            Ok(Incoming::Closed) | Err(_) => {
                if self.closed.load(Ordering::SeqCst) {
                    Err(RuntimeError::unavailable("agent_cli_closed"))
                } else {
                    Ok(Incoming::Closed)
                }
            }
            Ok(message) => Ok(message),
        }
    }
}

impl Drop for ThreadSubscription {
    fn drop(&mut self) {
        let mut subscribers = self
            .subscribers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if subscribers
            .get(&self.thread_id)
            .is_some_and(|(id, _)| *id == self.sub_id)
        {
            subscribers.remove(&self.thread_id);
        }
    }
}

struct ReaderShared {
    stdin: Arc<Mutex<ChildStdin>>,
    messages: SyncSender<Incoming>,
    subscribers: SubscriberMap,
    pending: PendingMap,
    streaming: Arc<Mutex<Option<u64>>>,
    closed: Arc<AtomicBool>,
    server_handler: Option<Arc<ServerHandler>>,
    approvals: Arc<ApprovalBroker>,
    approval_mode: ApprovalMode,
    jsonrpc: Option<String>,
}

pub struct JsonLineProcess {
    child: Mutex<Option<Child>>,
    stdin: Arc<Mutex<ChildStdin>>,
    messages: Mutex<Receiver<Incoming>>,
    cancel_tx: SyncSender<Incoming>,
    subscribers: SubscriberMap,
    next_sub_id: AtomicU64,
    pending: PendingMap,
    streaming: Arc<Mutex<Option<u64>>>,
    next_id: Arc<AtomicU64>,
    cancel_requested: AtomicBool,
    lifetime_cancelled: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    approvals: Arc<ApprovalBroker>,
    reader: Mutex<Option<JoinHandle<()>>>,
    streaming_writer: Mutex<Option<JoinHandle<()>>>,
    jsonrpc: Option<String>,
}

impl JsonLineProcess {
    pub fn spawn(
        executable: &str,
        arguments: &[String],
        cwd: &str,
        environment: Option<&BTreeMap<String, String>>,
        jsonrpc_version: Option<&str>,
        server_handler: Option<Arc<ServerHandler>>,
        approval_mode: ApprovalMode,
    ) -> Result<Self, RuntimeError> {
        if executable.trim().is_empty() {
            return Err(RuntimeError::unavailable("agent_cli_missing"));
        }
        let mut command = Command::new(executable);
        command
            .args(arguments)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        if let Some(environment) = environment {
            command.env_clear();
            for (name, value) in environment {
                command.env(name, value);
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = ChildGroupGuard::new(
            command
                .spawn()
                .map_err(|_| RuntimeError::unavailable("agent_cli_spawn_failed"))?,
        );
        let stdin = child
            .child_mut()
            .and_then(|c| c.stdin.take())
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_stdin_missing"))?;
        let stdout = child
            .child_mut()
            .and_then(|c| c.stdout.take())
            .ok_or_else(|| RuntimeError::unavailable("agent_cli_stdout_missing"))?;
        let (message_tx, messages) = mpsc::sync_channel(DEFAULT_NOTIFICATION_BUFFER);
        let subscribers: SubscriberMap = Arc::new(Mutex::new(HashMap::new()));
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let streaming = Arc::new(Mutex::new(None));
        let closed = Arc::new(AtomicBool::new(false));
        let approvals = Arc::new(ApprovalBroker::default());
        let stdin = Arc::new(Mutex::new(stdin));
        let version = jsonrpc_version.map(str::to_string);
        let shared = Arc::new(ReaderShared {
            stdin: Arc::clone(&stdin),
            messages: message_tx.clone(),
            subscribers: Arc::clone(&subscribers),
            pending: Arc::clone(&pending),
            streaming: Arc::clone(&streaming),
            closed: Arc::clone(&closed),
            server_handler,
            approvals: Arc::clone(&approvals),
            approval_mode,
            jsonrpc: version.clone(),
        });
        let reader = std::thread::Builder::new()
            .name("tofu-agent-runtime-reader".to_string())
            .spawn(move || read_loop(stdout, shared))
            .map_err(|_| RuntimeError::unavailable("agent_cli_reader_failed"))?;
        Ok(Self {
            child: Mutex::new(child.into_inner()),
            stdin,
            messages: Mutex::new(messages),
            cancel_tx: message_tx.clone(),
            subscribers,
            next_sub_id: AtomicU64::new(0),
            pending,
            streaming,
            next_id: Arc::new(AtomicU64::new(0)),
            cancel_requested: AtomicBool::new(false),
            lifetime_cancelled: Arc::new(AtomicBool::new(false)),
            closed,
            approvals,
            reader: Mutex::new(Some(reader)),
            streaming_writer: Mutex::new(None),
            jsonrpc: version,
        })
    }

    pub fn pid(&self) -> Option<u32> {
        self.child
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(Child::id)
    }

    pub fn running(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    /// Subscribe to notifications and approval events routed to `thread_id`.
    /// Register before sending `turn/start` so early frames can never race.
    pub fn subscribe_thread(&self, thread_id: &str) -> ThreadSubscription {
        let sub_id = self.next_sub_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (sender, receiver) = mpsc::sync_channel(DEFAULT_NOTIFICATION_BUFFER);
        if self.closed.load(Ordering::SeqCst) {
            let _ = sender.try_send(Incoming::Closed);
        } else {
            self.subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .insert(thread_id.to_string(), (sub_id, sender));
        }
        ThreadSubscription {
            thread_id: thread_id.to_string(),
            sub_id,
            receiver,
            subscribers: Arc::clone(&self.subscribers),
            closed: Arc::clone(&self.closed),
            lifetime_cancelled: Arc::clone(&self.lifetime_cancelled),
        }
    }

    /// Signal cancellation to one subscribed thread without disturbing sibling threads.
    pub fn cancel_thread(&self, thread_id: &str) -> bool {
        let sender = self
            .subscribers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(thread_id)
            .map(|(_, sender)| sender.clone());
        match sender {
            Some(sender) => sender.try_send(Incoming::Cancelled).is_ok(),
            None => false,
        }
    }

    pub fn clear_cancel(&self) {
        self.cancel_requested.store(false, Ordering::SeqCst);
    }

    pub fn request_cancel(&self) {
        self.cancel_requested.store(true, Ordering::SeqCst);
        self.cancel_handle().request_cancel();
    }

    pub fn cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            cancel_tx: self.cancel_tx.clone(),
            subscribers: Arc::clone(&self.subscribers),
            stdin: Arc::clone(&self.stdin),
            pending: Arc::clone(&self.pending),
            approvals: Arc::clone(&self.approvals),
            next_id: Arc::clone(&self.next_id),
            closed: Arc::clone(&self.closed),
            jsonrpc: self.jsonrpc.clone(),
            lifetime_cancelled: Arc::clone(&self.lifetime_cancelled),
            one_shot: false,
        }
    }

    /// Cancel a fresh runtime for the rest of its lifetime, including pre-prompt requests.
    pub(crate) fn lifetime_cancel_handle(&self) -> CancelHandle {
        CancelHandle {
            one_shot: true,
            ..self.cancel_handle()
        }
    }

    pub fn request(&self, method: &str, params: Value) -> Result<Value, RuntimeError> {
        self.cancel_handle().request(method, params)
    }

    /// Limit the response wait and discard any late reply to the expired request.
    pub fn request_until(
        &self,
        method: &str,
        params: Value,
        deadline: Instant,
    ) -> Result<Value, RuntimeError> {
        self.cancel_handle()
            .request_with_deadline(method, params, Some(deadline))
    }

    /// One request whose intermediate notifications are delivered to the
    /// callback while waiting for its response. Only one streaming request may
    /// be active per transport.
    pub fn request_streaming(
        &self,
        method: &str,
        params: Value,
        on_message: &mut dyn FnMut(Incoming),
    ) -> Result<Value, RuntimeError> {
        self.request_streaming_with_deadline(method, params, None, on_message)
    }

    pub(crate) fn request_streaming_with_deadline(
        &self,
        method: &str,
        params: Value,
        deadline: Option<Instant>,
        on_message: &mut dyn FnMut(Incoming),
    ) -> Result<Value, RuntimeError> {
        if !self.running() {
            return Err(RuntimeError::unavailable("agent_cli_closed"));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut streaming = self
                .streaming
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if streaming.is_some() {
                return Err(RuntimeError::protocol(
                    "another streaming request is active",
                ));
            }
            *streaming = Some(id);
        }
        let result = (|| {
            if self.lifetime_cancelled.load(Ordering::SeqCst) {
                return Err(RuntimeError::Cancelled);
            }
            if deadline.is_some_and(|deadline| deadline <= Instant::now()) {
                return Err(RuntimeError::unavailable("agent_cli_request_timeout"));
            }
            let frame = serde_json::json!({
                "id": id, "method": method, "params": params
            });
            if let Some(deadline) = deadline {
                self.start_bounded_stream_write(id, frame, deadline)?;
            } else {
                self.write_message(frame)?;
            }
            loop {
                match self.next_message_with_deadline(deadline)? {
                    Incoming::Response {
                        id: response_id,
                        result,
                    } if response_id == id => {
                        return result;
                    }
                    Incoming::Response { .. } => continue,
                    Incoming::Cancelled => return Err(RuntimeError::Cancelled),
                    Incoming::Closed => return Err(RuntimeError::unavailable("agent_cli_closed")),
                    other @ (Incoming::Notification(_) | Incoming::Approval(_)) => {
                        on_message(other)
                    }
                }
            }
        })();
        if let Ok(mut streaming) = self.streaming.lock() {
            *streaming = None;
        }
        result
    }

    fn start_bounded_stream_write(
        &self,
        id: u64,
        frame: Value,
        deadline: Instant,
    ) -> Result<(), RuntimeError> {
        let mut slot = self
            .streaming_writer
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if slot.as_ref().is_some_and(|writer| !writer.is_finished()) {
            return Err(RuntimeError::unavailable("agent_cli_input_busy"));
        }
        if let Some(previous) = slot.take() {
            let _ = previous.join();
        }
        // A CLI can stop reading without closing stdin. Keep the caller in
        // the deadline/cancellation-aware receive loop even while stdin is full.
        let stdin = Arc::clone(&self.stdin);
        let closed = Arc::clone(&self.closed);
        let cancelled = Arc::clone(&self.lifetime_cancelled);
        let version = self.jsonrpc.clone();
        let events = self.cancel_tx.clone();
        let writer = std::thread::Builder::new()
            .name("tofu-agent-runtime-writer".into())
            .spawn(move || {
                if closed.load(Ordering::SeqCst)
                    || cancelled.load(Ordering::SeqCst)
                    || Instant::now() >= deadline
                {
                    return;
                }
                if let Err(error) = write_message(&stdin, version.as_deref(), frame) {
                    let _ = events.try_send(Incoming::Response {
                        id,
                        result: Err(error),
                    });
                }
            })
            .map_err(|_| RuntimeError::unavailable("agent_cli_writer_failed"))?;
        *slot = Some(writer);
        Ok(())
    }

    pub fn notify(&self, method: &str, params: Option<Value>) -> Result<(), RuntimeError> {
        self.cancel_handle().notify(method, params)
    }

    pub fn next_message(&self) -> Result<Incoming, RuntimeError> {
        self.next_message_with_deadline(None)
    }

    fn next_message_with_deadline(
        &self,
        deadline: Option<Instant>,
    ) -> Result<Incoming, RuntimeError> {
        if self.lifetime_cancelled.load(Ordering::SeqCst) {
            return Err(RuntimeError::Cancelled);
        }
        if self.closed.load(Ordering::SeqCst) {
            return Err(RuntimeError::unavailable("agent_cli_closed"));
        }
        let messages = self
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let received = match deadline {
            Some(deadline) if deadline <= Instant::now() => {
                return Err(RuntimeError::unavailable("agent_cli_request_timeout"));
            }
            Some(deadline) => {
                messages.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            }
            None => messages
                .recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match received {
            Ok(Incoming::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(RuntimeError::unavailable("agent_cli_closed"))
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(RuntimeError::unavailable("agent_cli_request_timeout"))
            }
            Ok(message) => Ok(message),
        }
    }

    /// Messages already buffered; does not wait for the next frame.
    pub fn try_next_message(&self) -> Option<Incoming> {
        match self
            .messages
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .try_recv()
        {
            Ok(Incoming::Closed) | Err(_) => None,
            Ok(message) => Some(message),
        }
    }

    fn write_message(&self, value: Value) -> Result<(), RuntimeError> {
        write_message(&self.stdin, self.jsonrpc.as_deref(), value)
    }

    /// Terminate the child process group and join reader/writer threads through
    /// a shared reference (used by pooled runtimes holding `Arc<JsonLineProcess>`).
    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.approvals.cancel_all();
        {
            let mut subscribers = self
                .subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            for (_, (_, sender)) in subscribers.drain() {
                let _ = sender.try_send(Incoming::Closed);
            }
        }
        let child = self
            .child
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(mut child) = child {
            terminate_group(&mut child);
        }
        let writer = self
            .streaming_writer
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(writer) = writer {
            let _ = writer.join();
        }
        let reader = self
            .reader
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(reader) = reader {
            let _ = reader.join();
        }
    }

    pub fn close(&mut self) {
        self.shutdown();
    }
}

impl Drop for JsonLineProcess {
    fn drop(&mut self) {
        self.close();
    }
}

fn extract_notification_thread_id(value: &Value) -> Option<&str> {
    let params = value.get("params")?;
    params
        .get("threadId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .or_else(|| {
            params
                .get("thread")
                .and_then(|thread| thread.get("id"))
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
        })
}

fn send_server_reply(shared: &ReaderShared, id: Value, response: Option<Value>) -> bool {
    if shared.closed.load(Ordering::SeqCst) {
        return false;
    }
    let mut reply = match response {
        Some(value) => serde_json::json!({"id": id, "result": value}),
        None => serde_json::json!({
            "id": id,
            "error": {"code": -32601, "message": "Method not supported"}
        }),
    };
    if let Some(version) = &shared.jsonrpc {
        if let Value::Object(map) = &mut reply {
            map.insert("jsonrpc".to_string(), Value::String(version.clone()));
        }
    }
    if let Ok(mut line) = serde_json::to_vec(&reply) {
        line.push(b'\n');
        let mut stdin = shared
            .stdin
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if stdin.write_all(&line).and_then(|_| stdin.flush()).is_err() {
            fail_pending(
                &shared.pending,
                &shared.messages,
                &shared.subscribers,
                &shared.closed,
                RuntimeError::unavailable("agent_cli_input_closed"),
            );
            return false;
        }
    }
    true
}

fn route_notification(shared: &ReaderShared, value: Value) -> Result<(), RuntimeError> {
    if let Some(thread_id) = extract_notification_thread_id(&value) {
        let target = {
            let subscribers = shared
                .subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some((_, sender)) = subscribers.get(thread_id) {
                Some(sender.clone())
            } else if subscribers.is_empty() {
                None
            } else {
                // Other multiplexed sessions are active; drop notifications for
                // unsubscribed/already-finished threads instead of polluting siblings.
                return Ok(());
            }
        };
        if let Some(sender) = target {
            if let Err(TrySendError::Full(_)) = sender.try_send(Incoming::Notification(value)) {
                return Err(RuntimeError::protocol(
                    "runtime notification buffer overflowed",
                ));
            }
            return Ok(());
        }
    } else {
        let active: Vec<SyncSender<Incoming>> = {
            let subscribers = shared
                .subscribers
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            subscribers
                .values()
                .map(|(_, sender)| sender.clone())
                .collect()
        };
        if !active.is_empty() {
            for sender in active {
                let _ = sender.try_send(Incoming::Notification(value.clone()));
            }
            return Ok(());
        }
    }
    if let Err(TrySendError::Full(_)) = shared.messages.try_send(Incoming::Notification(value)) {
        return Err(RuntimeError::protocol(
            "runtime notification buffer overflowed",
        ));
    }
    Ok(())
}

fn read_loop(stdout: std::process::ChildStdout, shared: Arc<ReaderShared>) {
    let ReaderShared {
        messages,
        subscribers,
        pending,
        streaming,
        closed,
        server_handler,
        approvals,
        approval_mode,
        ..
    } = &*shared;
    let mut reader = BufReader::new(stdout);
    loop {
        let line =
            match read_bounded_line(&mut reader, DEFAULT_MAX_LINE_BYTES, "agent_cli_read_failed") {
                Ok(Some(line)) => line,
                Ok(None) => break,
                Err(error) => {
                    fail_pending(pending, messages, subscribers, closed, error);
                    return;
                }
            };
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let value: Value = match serde_json::from_slice(&line) {
            Ok(value) => value,
            Err(_) => {
                fail_pending(
                    pending,
                    messages,
                    subscribers,
                    closed,
                    RuntimeError::protocol("invalid runtime frame"),
                );
                return;
            }
        };
        let Some(object) = value.as_object() else {
            fail_pending(
                pending,
                messages,
                subscribers,
                closed,
                RuntimeError::protocol("runtime frame is not an object"),
            );
            return;
        };
        if let Some(method) = object.get("method").and_then(Value::as_str) {
            if let Some(id) = object.get("id").cloned() {
                let result = match &server_handler {
                    Some(handler) => handler(method, object.get("params").unwrap_or(&Value::Null)),
                    None => Err(RuntimeError::protocol("server request is not supported")),
                };
                match result {
                    Ok(ServerReply::Immediate(value)) => {
                        if !send_server_reply(&shared, id, Some(value)) {
                            return;
                        }
                    }
                    Ok(ServerReply::Approval(spec)) => match *approval_mode {
                        ApprovalMode::Deny => {
                            if !send_server_reply(
                                &shared,
                                id,
                                Some(spec.response(&ApprovalDecision::Deny)),
                            ) {
                                return;
                            }
                        }
                        ApprovalMode::Allow => {
                            if !send_server_reply(
                                &shared,
                                id,
                                Some(spec.response(&ApprovalDecision::Allow)),
                            ) {
                                return;
                            }
                        }
                        ApprovalMode::Forward => {
                            let target_tx = spec
                                .summary
                                .get("thread_id")
                                .and_then(Value::as_str)
                                .filter(|tid| !tid.is_empty())
                                .and_then(|tid| {
                                    subscribers
                                        .lock()
                                        .unwrap_or_else(|error| error.into_inner())
                                        .get(tid)
                                        .map(|(_, sender)| sender.clone())
                                })
                                .unwrap_or_else(|| messages.clone());
                            let (approval_id, receiver) = approvals.register();
                            let event = ApprovalEvent {
                                approval_id,
                                method: spec.method.clone(),
                                summary: spec.summary.clone(),
                                options: spec.options.clone(),
                            };
                            if target_tx.try_send(Incoming::Approval(event)).is_err() {
                                let _ = approvals.resolve(approval_id, ApprovalDecision::Deny);
                            }
                            let fallback_deny = spec.response(&ApprovalDecision::Deny);
                            let worker_shared = Arc::clone(&shared);
                            let worker_id = id.clone();
                            let spawned = std::thread::Builder::new()
                                .name("tofu-agent-runtime-approval".to_string())
                                .spawn(move || {
                                    let decision =
                                        receiver.recv().unwrap_or(ApprovalDecision::Deny);
                                    let reply_val = spec.response(&decision);
                                    let _ = send_server_reply(
                                        &worker_shared,
                                        worker_id,
                                        Some(reply_val),
                                    );
                                });
                            if spawned.is_err() {
                                let _ = send_server_reply(&shared, id, Some(fallback_deny));
                            }
                        }
                    },
                    Ok(ServerReply::Deferred(work)) => {
                        let worker_shared = Arc::clone(&shared);
                        let worker_id = id.clone();
                        if std::thread::Builder::new()
                            .name("tofu-agent-runtime-bridge".to_string())
                            .spawn(move || {
                                let response = work().ok();
                                let _ = send_server_reply(&worker_shared, worker_id, response);
                            })
                            .is_err()
                        {
                            let _ = send_server_reply(&shared, id, None);
                        }
                    }
                    Err(_) => {
                        if !send_server_reply(&shared, id, None) {
                            return;
                        }
                    }
                }
            } else if let Err(error) = route_notification(&shared, value) {
                fail_pending(pending, messages, subscribers, closed, error);
                return;
            }
            continue;
        }
        let id = object.get("id").and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<u64>().ok()))
        });
        let Some(id) = id else {
            if let Some(error) = object.get("error") {
                fail_pending(
                    pending,
                    messages,
                    subscribers,
                    closed,
                    classify_rpc_error_value(error),
                );
                return;
            }
            continue;
        };
        let result = if let Some(error) = object.get("error") {
            // Classify structured vendor RPC errors locally into typed kinds
            // (and non-secret retryAfterMs); raw vendor messages are never
            // forwarded (diagnostics boundary).
            Err(classify_rpc_error_value(error))
        } else if let Some(result) = object.get("result") {
            Ok(result.clone())
        } else {
            Err(RuntimeError::protocol("runtime sent an empty response"))
        };
        let streamed = streaming
            .lock()
            .map(|value| *value == Some(id))
            .unwrap_or(false);
        if streamed {
            if let Err(TrySendError::Full(_)) = messages.try_send(Incoming::Response {
                id,
                result: result.clone(),
            }) {
                fail_pending(
                    pending,
                    messages,
                    subscribers,
                    closed,
                    RuntimeError::protocol("runtime notification buffer overflowed"),
                );
                return;
            }
        }
        let sender = pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(result);
        }
    }
    fail_pending(
        pending,
        messages,
        subscribers,
        closed,
        RuntimeError::unavailable("agent_cli_closed"),
    );
}

fn write_message(
    stdin: &Arc<Mutex<ChildStdin>>,
    jsonrpc: Option<&str>,
    value: Value,
) -> Result<(), RuntimeError> {
    let mut value = value;
    if let Some(version) = jsonrpc {
        if let Value::Object(map) = &mut value {
            map.insert("jsonrpc".to_string(), Value::String(version.to_string()));
        }
    }
    let mut line = serde_json::to_vec(&value)
        .map_err(|_| RuntimeError::protocol("could not encode a runtime frame"))?;
    line.push(b'\n');
    let mut stdin = stdin.lock().unwrap_or_else(|error| error.into_inner());
    stdin
        .write_all(&line)
        .and_then(|_| stdin.flush())
        .map_err(|_| RuntimeError::unavailable("agent_cli_input_closed"))
}

fn fail_pending(
    pending: &PendingMap,
    messages: &SyncSender<Incoming>,
    subscribers: &SubscriberMap,
    closed: &Arc<AtomicBool>,
    error: RuntimeError,
) {
    closed.store(true, Ordering::SeqCst);
    let _ = messages.try_send(Incoming::Closed);
    {
        let mut subs = subscribers.lock().unwrap_or_else(|err| err.into_inner());
        for (_, (_, sender)) in subs.drain() {
            let _ = sender.try_send(Incoming::Closed);
        }
    }
    let mut pending = pending.lock().unwrap_or_else(|error| error.into_inner());
    for (_, sender) in pending.drain() {
        let _ = sender.send(Err(error.clone()));
    }
}

pub(crate) fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    max: usize,
    read_err_code: &'static str,
) -> Result<Option<Vec<u8>>, RuntimeError> {
    let mut line = Vec::new();
    let limit = u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1);
    let read = reader
        .by_ref()
        .take(limit)
        .read_until(b'\n', &mut line)
        .map_err(|_| RuntimeError::unavailable(read_err_code))?;
    if read == 0 {
        return Ok(None);
    }
    if line.last() == Some(&b'\n') {
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
    }
    if line.len() > max {
        return Err(RuntimeError::protocol("runtime frame exceeded its limit"));
    }
    Ok(Some(line))
}

/// RAII owner for a freshly spawned process-group leader. Terminates the
/// entire process group and reaps the leader on drop unless disarmed via
/// [`Self::into_inner`] once setup completes.
pub(crate) struct ChildGroupGuard {
    child: Option<Child>,
}

impl ChildGroupGuard {
    pub(crate) fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    pub(crate) fn id(&self) -> Option<u32> {
        self.child.as_ref().map(Child::id)
    }

    pub(crate) fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    pub(crate) fn into_inner(mut self) -> Option<Child> {
        self.child.take()
    }
}

impl Drop for ChildGroupGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            terminate_group(&mut child);
        }
    }
}

#[cfg(unix)]
pub(crate) fn safe_process_group_id(pid: u32) -> Option<libc::pid_t> {
    libc::pid_t::try_from(pid).ok().filter(|&pgid| pgid > 1)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn terminate_group(child: &mut Child) {
    let pid = child.id();
    let Some(pgid) = safe_process_group_id(pid) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    // Keep the leader unreaped until the last group signal so the OS cannot
    // recycle the process group identity while descendants still own the pipes.
    if child_exited_without_reaping(pid)
        .is_err_and(|error| error.raw_os_error() == Some(libc::ECHILD))
    {
        return;
    }
    // SAFETY: the caller exclusively owns the child and its unreaped PGID (> 1).
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    for _ in 0..(TERMINATE_GRACE.as_millis() / TERMINATE_POLL.as_millis()) {
        match child_exited_without_reaping(pid) {
            Ok(true) => break,
            Err(error) if error.raw_os_error() == Some(libc::ECHILD) => return,
            _ => std::thread::sleep(TERMINATE_POLL),
        }
    }
    // SAFETY: the leader's PID is still reserved by the owned Child.
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    let _ = child.wait();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn child_exited_without_reaping(pid: u32) -> std::io::Result<bool> {
    // SAFETY: waitid writes into initialized storage and WNOWAIT retains the exit record.
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    let result = unsafe {
        libc::waitid(
            libc::P_PID,
            pid,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(info.si_signo != 0)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
pub(crate) fn terminate_group(child: &mut Child) {
    let Some(pid) = safe_process_group_id(child.id()) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    for _ in 0..(TERMINATE_GRACE.as_millis() / TERMINATE_POLL.as_millis()) {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(TERMINATE_POLL);
    }
    unsafe {
        libc::kill(-pid, libc::SIGKILL);
    }
    let _ = child.wait();
}

#[cfg(not(unix))]
pub(crate) fn terminate_group(child: &mut Child) {
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approval::ApprovalSpec;
    use serde_json::json;

    #[test]
    fn quota_messages_classify_without_forwarding_text() {
        assert_eq!(
            classify_rpc_error(-32000, "FreeUsageLimitError: Free usage limit reached"),
            RuntimeError::unavailable("free_limit_exceeded")
        );
        assert_eq!(
            classify_rpc_error(429, "GoUsageLimitError"),
            RuntimeError::unavailable("go_limit_exceeded")
        );
        assert_eq!(
            classify_rpc_error(
                -32603,
                "Internal error: OpenCode Go monthly usage limit reached. Switch to a free model."
            ),
            RuntimeError::unavailable("go_limit_exceeded")
        );
        assert_eq!(
            classify_rpc_error(429, "BudgetLimitError: workspace budget"),
            RuntimeError::unavailable("budget_limit_exceeded")
        );
        assert_eq!(
            classify_rpc_error(429, "free usage limit hit for secret@user"),
            RuntimeError::unavailable("free_limit_exceeded")
        );
        assert_eq!(
            classify_rpc_error(-32601, "Method not supported"),
            RuntimeError::Rpc { code: -32601 }
        );
        // ACP AUTH_REQUIRED (-32000) stays Rpc { code: -32000 } for AcpRuntime
        // vendor auth-method handling.
        assert_eq!(
            classify_rpc_error(-32000, "Authentication required: provider auth"),
            RuntimeError::Rpc { code: -32000 }
        );
    }

    #[test]
    fn structured_opencode_acp_error_data_classifies_error_name_status_and_retry_after() {
        // Exact wire shape emitted by opencode v2.5.1 ACP on Go monthly limit.
        let go_limit = json!({
            "code": -32603,
            "message": "Internal error: OpenCode Go monthly usage limit reached. Switch to a free model, or turn on Extra Usage on the Go page in OpenCode Console to keep going.",
            "data": {
                "service": "session",
                "errorName": "provider.go-limit",
                "status": 429,
                "retryAfterMs": 404229000
            }
        });
        let err = classify_rpc_error_value(&go_limit);
        assert_eq!(
            err,
            RuntimeError::unavailable_with_retry("go_limit_exceeded", Some(404_229_000))
        );
        assert_eq!(err.retry_after_ms(), Some(404_229_000));
        assert!(!err.retryable());
        assert!(!err.to_string().contains("OpenCode Console"));

        // Model budget limit & free limit & rate limit & auth & timeout & content filter.
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.model-budget-limit", "retryAfterMs": 60000}
            })),
            RuntimeError::unavailable_with_retry("budget_limit_exceeded", Some(60_000))
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.rate-limit", "status": 429, "retryAfterMs": 15000}
            })),
            RuntimeError::unavailable_with_retry("rate_limit_exceeded", Some(15_000))
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.auth", "status": 401}
            })),
            RuntimeError::auth_required("runtime_auth_required")
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.go-access", "status": 403}
            })),
            RuntimeError::auth_required("runtime_auth_required")
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.timeout"}
            })),
            RuntimeError::unavailable("upstream_timeout")
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.transport"}
            })),
            RuntimeError::unavailable("upstream_network_error")
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"errorName": "provider.content-filter"}
            })),
            RuntimeError::unavailable("content_filter")
        );
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32602,
                "message": "Invalid params: model not found: opencode-go/old",
                "data": {"providerId": "opencode-go", "modelId": "old"}
            })),
            RuntimeError::unavailable("model_unavailable")
        );
        // Fallback to HTTP status when errorName is absent.
        assert_eq!(
            classify_rpc_error_value(&json!({
                "code": -32603,
                "message": "Internal error",
                "data": {"status": 503, "retryAfterSeconds": 12}
            })),
            RuntimeError::unavailable_with_retry("upstream_internal_error", Some(12_000))
        );
    }

    #[cfg(unix)]
    fn spawn_sh(
        script: &str,
        jsonrpc: Option<&str>,
        handler: Option<Arc<ServerHandler>>,
        approval_mode: ApprovalMode,
    ) -> JsonLineProcess {
        let cwd = std::env::current_dir().unwrap();
        JsonLineProcess::spawn(
            "/bin/sh",
            &["-c".to_string(), script.to_string()],
            cwd.to_str().unwrap(),
            None,
            jsonrpc,
            handler,
            approval_mode,
        )
        .expect("spawn /bin/sh transport")
    }

    #[test]
    fn spawn_rejects_blank_or_missing_executable_with_typed_unavailable_error() {
        let cwd = std::env::current_dir().unwrap();
        let blank_err = match JsonLineProcess::spawn(
            "   ",
            &[],
            cwd.to_str().unwrap(),
            None,
            None,
            None,
            ApprovalMode::Deny,
        ) {
            Ok(_) => panic!("blank executable must be rejected"),
            Err(err) => err,
        };
        assert_eq!(blank_err, RuntimeError::unavailable("agent_cli_missing"));

        let missing_err = match JsonLineProcess::spawn(
            "/nonexistent/tofu-agent-runtime-missing-binary",
            &[],
            cwd.to_str().unwrap(),
            None,
            None,
            None,
            ApprovalMode::Deny,
        ) {
            Ok(_) => panic!("missing binary must fail spawn"),
            Err(err) => err,
        };
        assert_eq!(
            missing_err,
            RuntimeError::unavailable("agent_cli_spawn_failed")
        );
    }

    #[cfg(unix)]
    #[test]
    fn request_notify_and_jsonrpc_version_injection_round_trip() {
        let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"ping"'*)
            case "$line" in
                *'"jsonrpc":"2.0"'*) has_ver=true ;;
                *) has_ver=false ;;
            esac
            printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true,"has_jsonrpc":%s}}\n' "$id" "$has_ver"
            ;;
        *'"method":"note"'*)
            printf '{"jsonrpc":"2.0","method":"ack","params":{"ok":true}}\n'
            ;;
    esac
done
"#;
        let mut proc = spawn_sh(script, Some("2.0"), None, ApprovalMode::Deny);
        assert!(proc.pid().is_some());
        assert!(proc.running());

        let reply = proc.request("ping", json!({"x": 1})).unwrap();
        assert_eq!(reply, json!({"pong": true, "has_jsonrpc": true}));

        proc.notify("note", Some(json!({"k": "v"}))).unwrap();
        match proc.next_message().unwrap() {
            Incoming::Notification(val) => {
                assert_eq!(val["method"], json!("ack"));
                assert_eq!(val["params"]["ok"], json!(true));
            }
            other => panic!("expected ack notification, got {other:?}"),
        }

        proc.close();
        assert!(!proc.running());
        assert_eq!(
            proc.request("ping", json!({})),
            Err(RuntimeError::unavailable("agent_cli_closed"))
        );
        assert_eq!(
            proc.notify("note", None),
            Err(RuntimeError::unavailable("agent_cli_closed"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn malformed_non_object_and_empty_frames_fail_transport_with_protocol_error() {
        // 1. Invalid JSON line
        let bad_json = spawn_sh(
            "IFS= read -r _; printf 'not-valid-json\\n'",
            None,
            None,
            ApprovalMode::Deny,
        );
        assert_eq!(
            bad_json.request("hello", json!({})),
            Err(RuntimeError::protocol("invalid runtime frame"))
        );

        // 2. Non-object JSON array
        let array_frame = spawn_sh(
            "IFS= read -r _; printf '[1,2,3]\\n'",
            None,
            None,
            ApprovalMode::Deny,
        );
        assert_eq!(
            array_frame.request("hello", json!({})),
            Err(RuntimeError::protocol("runtime frame is not an object"))
        );

        // 3. Response missing both `result` and `error`
        let empty_resp = spawn_sh(
            "IFS= read -r _; printf '{\"id\":1}\\n'; while IFS= read -r _; do :; done",
            None,
            None,
            ApprovalMode::Deny,
        );
        assert_eq!(
            empty_resp.request("hello", json!({})),
            Err(RuntimeError::protocol("runtime sent an empty response"))
        );

        // 4. Oversized line exceeding DEFAULT_MAX_LINE_BYTES
        let oversized = spawn_sh(
            "IFS= read -r _; dd if=/dev/zero bs=1024 count=1026 2>/dev/null | tr '\\0' 'a'; printf '\\n'",
            None,
            None,
            ApprovalMode::Deny,
        );
        assert_eq!(
            oversized.request("hello", json!({})),
            Err(RuntimeError::protocol("runtime frame exceeded its limit"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn server_requests_handle_immediate_deferred_approval_modes_and_unsupported() {
        let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"trigger"'*)
            req_id="$id"
            printf '{"id":101,"method":"srv/immediate","params":{}}\n'
            IFS= read -r r1
            printf '{"id":102,"method":"srv/approval","params":{"threadId":"thr-1"}}\n'
            IFS= read -r r2
            printf '{"id":103,"method":"srv/deferred_ok","params":{}}\n'
            IFS= read -r r3
            printf '{"id":104,"method":"srv/deferred_err","params":{}}\n'
            IFS= read -r r4
            printf '{"id":105,"method":"srv/unknown","params":{}}\n'
            IFS= read -r r5
            case "$r1" in *'"imm":1'*) ok1=true ;; *) ok1=false ;; esac
            case "$r2" in *'"choice":"allow_session"'*) ok2=true ;; *'"choice":"deny"'*) ok2=false ;; *'"choice":"allow"'*) ok2=true ;; *) ok2=false ;; esac
            case "$r3" in *'"def":42'*) ok3=true ;; *) ok3=false ;; esac
            case "$r4" in *'"code":-32601'*) ok4=true ;; *) ok4=false ;; esac
            case "$r5" in *'"code":-32601'*) ok5=true ;; *) ok5=false ;; esac
            printf '{"id":%s,"result":{"r1":%s,"r2":%s,"r3":%s,"r4":%s,"r5":%s}}\n' "$req_id" "$ok1" "$ok2" "$ok3" "$ok4" "$ok5"
            ;;
    esac
done
"#;
        let handler: Arc<ServerHandler> = Arc::new(|method, _params| match method {
            "srv/immediate" => Ok(ServerReply::Immediate(json!({"imm": 1}))),
            "srv/approval" => Ok(ServerReply::Approval(Box::new(
                ApprovalSpec::new(
                    method,
                    json!({"choice": "allow"}),
                    json!({"choice": "allow_session"}),
                    json!({"choice": "deny"}),
                    json!({"choice": "cancel"}),
                )
                .with_summary(BTreeMap::from([("thread_id".to_string(), json!("thr-1"))])),
            ))),
            "srv/deferred_ok" => Ok(ServerReply::Deferred(Box::new(|| Ok(json!({"def": 42}))))),
            "srv/deferred_err" => Ok(ServerReply::Deferred(Box::new(|| {
                Err(RuntimeError::protocol("deferred fail"))
            }))),
            _ => Err(RuntimeError::protocol("unknown")),
        });

        // Deny mode auto-denies approval without waiting.
        let deny_proc = spawn_sh(script, None, Some(Arc::clone(&handler)), ApprovalMode::Deny);
        let deny_res = deny_proc.request("trigger", json!({})).unwrap();
        assert_eq!(
            deny_res,
            json!({"r1": true, "r2": false, "r3": true, "r4": true, "r5": true})
        );

        // Allow mode auto-allows approval.
        let allow_proc = spawn_sh(
            script,
            None,
            Some(Arc::clone(&handler)),
            ApprovalMode::Allow,
        );
        let allow_res = allow_proc.request("trigger", json!({})).unwrap();
        assert_eq!(
            allow_res,
            json!({"r1": true, "r2": true, "r3": true, "r4": true, "r5": true})
        );

        // Forward mode routes approval to thread subscriber and waits for CancelHandle::resolve_approval.
        let fwd_proc = Arc::new(spawn_sh(script, None, Some(handler), ApprovalMode::Forward));
        let sub = fwd_proc.subscribe_thread("thr-1");
        let cancel_handle = fwd_proc.cancel_handle();
        let resolver = std::thread::spawn(move || match sub.recv().unwrap() {
            Incoming::Approval(ev) => {
                assert_eq!(ev.method, "srv/approval");
                assert_eq!(ev.summary.get("thread_id"), Some(&json!("thr-1")));
                assert!(cancel_handle
                    .resolve_approval(ev.approval_id, ApprovalDecision::AllowForSession));
            }
            other => panic!("expected forwarded approval event, got {other:?}"),
        });
        let fwd_res = fwd_proc.request("trigger", json!({})).unwrap();
        resolver.join().unwrap();
        assert_eq!(
            fwd_res,
            json!({"r1": true, "r2": true, "r3": true, "r4": true, "r5": true})
        );
    }

    #[cfg(unix)]
    #[test]
    fn thread_subscription_isolates_cancellation_and_rejects_second_streaming_request() {
        let script = r#"
while IFS= read -r line; do
    id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    case "$line" in
        *'"method":"stream_start"'*)
            printf '{"method":"ev","params":{"step":1}}\n'
            printf '{"id":%s,"result":{"done":true}}\n' "$id"
            ;;
        *'"method":"hold"'*)
            printf '{"method":"ready","params":{}}\n'
            ;;
    esac
done
"#;
        let proc = Arc::new(spawn_sh(script, None, None, ApprovalMode::Deny));
        let sub_a = proc.subscribe_thread("thr-a");
        let sub_b = proc.subscribe_thread("thr-b");

        // Cancelling thread A delivers Incoming::Cancelled only to A, not B.
        assert!(proc.cancel_thread("thr-a"));
        assert!(!proc.cancel_thread("thr-missing"));
        assert!(matches!(sub_a.recv().unwrap(), Incoming::Cancelled));
        drop(sub_a);

        // Broadcast notification (no threadId) reaches remaining subscriber B.
        proc.notify("hold", None).unwrap();
        match sub_b.recv().unwrap() {
            Incoming::Notification(v) => assert_eq!(v["method"], json!("ready")),
            other => panic!("expected broadcast notification for thr-b, got {other:?}"),
        }
        drop(sub_b);

        // Single streaming request receives notification + result cleanly.
        let mut seen = Vec::new();
        let res = proc
            .request_streaming("stream_start", json!({}), &mut |msg| {
                if let Incoming::Notification(v) = msg {
                    seen.push(v);
                }
            })
            .unwrap();
        assert_eq!(res, json!({"done": true}));
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["params"]["step"], json!(1));

        // Concurrent second streaming request while first is active is refused.
        let p_bg = Arc::clone(&proc);
        let (entered_tx, entered_rx) = mpsc::channel();
        let bg = std::thread::spawn(move || {
            p_bg.request_streaming("hold", json!({}), &mut |_| {
                let _ = entered_tx.send(());
            })
        });
        entered_rx.recv().unwrap();
        let second_err = proc
            .request_streaming("stream_start", json!({}), &mut |_| {})
            .unwrap_err();
        assert_eq!(
            second_err,
            RuntimeError::protocol("another streaming request is active")
        );
        proc.request_cancel();
        assert_eq!(bg.join().unwrap(), Err(RuntimeError::Cancelled));
    }

    #[cfg(unix)]
    #[test]
    fn resolve_cli_executable_recovers_from_stale_fnm_multishell_path_and_updates_child_path() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let fnm_bin = home.join(".local/share/fnm/aliases/default/bin");
        std::fs::create_dir_all(&fnm_bin).unwrap();
        let codex = fnm_bin.join("codex");
        std::fs::write(&codex, b"#!/bin/sh\necho ok\n").unwrap();
        std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o755)).unwrap();

        let dead_multishell = dir.path().join("fnm_multishells/dead_12345/bin");
        let mut env = BTreeMap::from([
            ("HOME".into(), home.to_string_lossy().into_owned()),
            (
                "PATH".into(),
                format!("{}:/usr/bin:/bin", dead_multishell.display()),
            ),
        ]);

        // Strict explicit missing path never silently falls back.
        let missing_explicit = dir.path().join("nope/codex");
        assert_eq!(
            resolve_cli_executable(missing_explicit.to_str().unwrap(), "codex", &env),
            None
        );

        // Empty explicit path recovers from stable fnm default alias when PATH entry is dead.
        let resolved = resolve_cli_executable("", "codex", &env).expect("resolved via fnm");
        assert_eq!(resolved, codex);

        ensure_executable_dir_in_path(&resolved, &mut env);
        let first_dir = std::env::split_paths(env.get("PATH").unwrap())
            .next()
            .unwrap();
        assert_eq!(first_dir, fnm_bin);
        // Idempotent on second call.
        let before = env.get("PATH").cloned().unwrap();
        ensure_executable_dir_in_path(&resolved, &mut env);
        assert_eq!(env.get("PATH").unwrap(), &before);

        // Non-executable stray file is skipped.
        let non_exec = home.join(".local/bin/codex");
        std::fs::create_dir_all(non_exec.parent().unwrap()).unwrap();
        std::fs::write(&non_exec, b"not executable").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(resolve_cli_executable("", "codex", &env), Some(codex));
    }

    #[cfg(unix)]
    #[test]
    fn child_group_guard_terminates_group_and_reaps_leader_on_drop() {
        use std::os::unix::process::CommandExt;

        let dir = tempfile::tempdir().unwrap();
        let grandchild_file = dir.path().join("grandchild.pid");
        let script = format!(
            "sleep 60 </dev/null >/dev/null 2>&1 & echo $! > '{}' && exec sleep 60",
            grandchild_file.display()
        );
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &script])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let guard = ChildGroupGuard::new(command.spawn().expect("spawn test child"));
        let leader_pid = guard.id().expect("leader pid") as libc::pid_t;

        let wait_for_file = Instant::now() + Duration::from_secs(2);
        let grandchild_pid: libc::pid_t = loop {
            if let Ok(raw) = std::fs::read_to_string(&grandchild_file) {
                if let Ok(pid) = raw.trim().parse::<libc::pid_t>() {
                    break pid;
                }
            }
            assert!(
                Instant::now() < wait_for_file,
                "timed out waiting for grandchild pid"
            );
            std::thread::sleep(Duration::from_millis(10));
        };

        drop(guard);

        let mut status: libc::c_int = 0;
        // SAFETY: waitpid with WNOHANG checks whether the leader was already reaped.
        let waited = unsafe { libc::waitpid(leader_pid, &mut status, libc::WNOHANG) };
        assert_eq!(waited, -1, "leader must be reaped (no zombie)");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ECHILD)
        );

        let wait_dead = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_dead {
            // SAFETY: signal 0 only probes existence.
            let alive = unsafe { libc::kill(grandchild_pid, 0) == 0 };
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: signal 0 only probes existence.
        assert_ne!(
            unsafe { libc::kill(grandchild_pid, 0) },
            0,
            "grandchild must be terminated when ChildGroupGuard drops"
        );
    }

    #[cfg(unix)]
    #[test]
    fn child_group_guard_into_inner_disarms_drop() {
        use std::os::unix::process::CommandExt;

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "exec sleep 60"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let guard = ChildGroupGuard::new(command.spawn().expect("spawn test child"));
        let mut child = guard.into_inner().expect("disarmed child");
        assert!(
            matches!(child.try_wait(), Ok(None)),
            "disarmed child must remain running"
        );
        terminate_group(&mut child);
        assert!(matches!(child.try_wait(), Ok(Some(_))));
    }

    #[test]
    fn read_bounded_line_allows_exact_max_bytes_and_rejects_max_plus_one() {
        let mut exact_lf = BufReader::new(&b"abcd\nnext\n"[..]);
        assert_eq!(
            read_bounded_line(&mut exact_lf, 4, "err").unwrap(),
            Some(b"abcd".to_vec())
        );
        assert_eq!(
            read_bounded_line(&mut exact_lf, 4, "err").unwrap(),
            Some(b"next".to_vec())
        );
        assert_eq!(read_bounded_line(&mut exact_lf, 4, "err").unwrap(), None);

        let mut exact_eof = BufReader::new(&b"abcd"[..]);
        assert_eq!(
            read_bounded_line(&mut exact_eof, 4, "err").unwrap(),
            Some(b"abcd".to_vec())
        );

        let mut too_long_lf = BufReader::new(&b"abcde\n"[..]);
        assert_eq!(
            read_bounded_line(&mut too_long_lf, 4, "err"),
            Err(RuntimeError::protocol("runtime frame exceeded its limit"))
        );

        let mut too_long_eof = BufReader::new(&b"abcde"[..]);
        assert_eq!(
            read_bounded_line(&mut too_long_eof, 4, "err"),
            Err(RuntimeError::protocol("runtime frame exceeded its limit"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn keepalive_blank_lines_are_ignored_and_null_id_error_frames_fail_pending_requests() {
        // Blank/whitespace keepalive lines must not tear down the transport.
        let keepalive = spawn_sh(
            r#"
IFS= read -r _
printf '\n'
printf '   \t  \n'
printf '{"id":1,"result":{"alive":true}}\n'
while IFS= read -r _; do :; done
"#,
            None,
            None,
            ApprovalMode::Deny,
        );
        assert_eq!(
            keepalive.request("ping", json!({})),
            Ok(json!({"alive": true}))
        );

        // JSON-RPC error frame with `"id": null` must fail waiting requests rather than hang.
        let null_id_err = spawn_sh(
            r#"
IFS= read -r _
printf '{"jsonrpc":"2.0","id":null,"error":{"code":-32700,"message":"Parse error"}}\n'
while IFS= read -r _; do :; done
"#,
            Some("2.0"),
            None,
            ApprovalMode::Deny,
        );
        let err = null_id_err
            .request("ping", json!({}))
            .expect_err("null-id error frame must unblock request");
        assert_eq!(err, RuntimeError::Rpc { code: -32700 });
    }
}
