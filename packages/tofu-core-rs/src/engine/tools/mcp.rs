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

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::engine::cancel::CancelToken;
use crate::engine::types::{MessageImage, ToolRun};

use super::command::scrubbed_child_environment;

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

struct LiveProcess {
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Mutex<Option<Child>>,
    reader: Mutex<Option<JoinHandle<()>>>,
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
        Ok(file) if file.metadata().is_ok_and(|metadata| metadata.is_file()) => {
            serde_json::from_reader(file).ok()
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(serde_json::Map::new()),
        _ => None,
    }
}

fn saved_server_enabled(row: &Value) -> Option<bool> {
    let config = row.as_object()?;
    config.get("enabled").map_or(Some(true), Value::as_bool)
}

/// Thread-safe, demand-spawned JSON-lines client to `tofu-mcp-host`.
/// Supports unlimited concurrent in-flight MCP calls and cooperative cancellation.
pub struct McpHostClient {
    binary: PathBuf,
    native_network: Option<NativeNetworkLaunch>,
    next_id: AtomicU64,
    process: Mutex<Option<Arc<LiveProcess>>>,
    /// Per-owner cached set of explicitly verified read-only MCP tool names.
    /// Absent or unverified tools ALWAYS default to `EffectClass::Mutating`.
    read_only_tools: Mutex<HashMap<u64, HashSet<String>>>,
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
            process: Mutex::new(None),
            read_only_tools: Mutex::new(HashMap::new()),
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

        let reader = thread::spawn(move || {
            let mut lines = BufReader::new(stdout).lines();
            while let Some(Ok(line)) = lines.next() {
                if line.trim().is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                // An older child must not interpret a missing network callback
                // as standalone permission to connect directly.
                if let Some(call_id) = msg.get("call") {
                    let is_network = msg["method"]
                        .as_str()
                        .is_some_and(|method| method.starts_with("network."));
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
                // Notifications (`audit`, `log`) carry `method` without `id`.
                if msg.get("method").is_some() && msg.get("id").is_none() {
                    continue;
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

        let proc = Arc::new(LiveProcess {
            stdin,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader)),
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
            let cancel_stdin = Arc::clone(&proc.stdin);
            let cancel_waiter = Arc::clone(&waiter);
            let cancel_id = self.next_id.fetch_add(1, Ordering::Relaxed);
            token.on_cancel(move || {
                let msg = json!({
                    "id": cancel_id,
                    "method": "cancel",
                    "params": {"id": id.to_string()},
                });
                let _ = write_json_line(&cancel_stdin, &msg);
                let (lock, cv) = &*cancel_waiter;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(Err(McpCallError::new(
                        "cancelled",
                        "MCP tool call cancelled",
                    )));
                    cv.notify_all();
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
        guard
            .take()
            .unwrap_or_else(|| Err(McpCallError::new("error", "empty MCP response")))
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
            Ok(Value::Array(defs)) => defs,
            _ => Vec::new(),
        }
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
        proc.closed.store(true, Ordering::SeqCst);
        // Drop stdin -> EOF signals tofu-mcp-host to disconnect and exit cleanly.
        proc.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(reader) = proc.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = reader.join();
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

fn write_json_line(stdin: &Mutex<Option<ChildStdin>>, value: &Value) -> std::io::Result<()> {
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

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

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
}
