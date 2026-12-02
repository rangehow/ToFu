//! Out-of-process, per-owner isolated JSON-RPC supervisor for C-bound Python
//! document libraries (`pymupdf`, `python-pptx`, `python-docx`, `pdfplumber`)
//! and third-party Python plugins (`tofu.tools`, `plugins/tofu-trading`).
//!
//! Architecture (`docs/RUST_REWRITE_EVIDENCE.md`, "Plugin and tool boundary"):
//! - Pure Rust with `#![forbid(unsafe_code)]` and ZERO `libpython` linkage.
//! - Spawns Python workers strictly out-of-process, lazily on first use,
//!   isolated per `(owner_user_id, HostMode)`.
//! - Never passes host credentials/storage tokens into worker environments or
//!   command-line arguments.
//! - Enforces bounded per-request timeouts (killing/reaping hung workers) and
//!   automatic crash recovery (failing in-flight requests cleanly and spawning
//!   a fresh isolated worker on the next request).
//! - Design Principle 3 ("Hardware never limits work"): ZERO hardware-derived
//!   concurrency caps, CPU-sized pools, or admission semaphores.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fmt;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// Wire protocol identifier spoken between `tofu-pyhost` and `worker.py`.
pub const PROTOCOL_VERSION: &str = "tofu.pyhost/v1";

/// Default per-request execution timeout for a Python worker RPC (60 seconds).
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Maximum size of a single JSON-RPC response line accepted from `worker.py` (16 MiB).
pub const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;

/// Strictly separated out-of-process Python host modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostMode {
    /// C-bound Python document extractors/generators (`fitz`, `pptx`, `docx`).
    Documents,
    /// Opt-in third-party Python plugins (`tofu.tools`, `plugins/tofu-trading`).
    Plugins,
}

impl HostMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Documents => "documents",
            Self::Plugins => "plugins",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "documents" | "document" | "docs" | "doc" => Some(Self::Documents),
            "plugins" | "plugin" => Some(Self::Plugins),
            _ => None,
        }
    }
}

/// Typed errors produced by [`PyHostSupervisor`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyHostError {
    InvalidRequest(String),
    OwnerScopeMismatch(String),
    PluginNotAllowed(String),
    WorkerUnavailable(String),
    WorkerCrashed(String),
    Timeout { method: String, timeout_ms: u64 },
    RemoteError { code: String, message: String },
}

impl PyHostError {
    pub fn code(&self) -> &str {
        match self {
            Self::InvalidRequest(_) => "invalid_request",
            Self::OwnerScopeMismatch(_) => "owner_scope_mismatch",
            Self::PluginNotAllowed(_) => "plugin_not_allowed",
            Self::WorkerUnavailable(_) => "worker_unavailable",
            Self::WorkerCrashed(_) => "worker_crashed",
            Self::Timeout { .. } => "timeout",
            Self::RemoteError { code, .. } => code.as_str(),
        }
    }

    pub fn to_error_json(&self) -> Value {
        json!({
            "code": self.code(),
            "message": self.to_string(),
        })
    }
}

impl fmt::Display for PyHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(m) => write!(f, "invalid request: {m}"),
            Self::OwnerScopeMismatch(m) => write!(f, "owner scope mismatch: {m}"),
            Self::PluginNotAllowed(m) => write!(f, "plugin not allowed: {m}"),
            Self::WorkerUnavailable(m) => write!(f, "python worker unavailable: {m}"),
            Self::WorkerCrashed(m) => write!(f, "python worker crashed: {m}"),
            Self::Timeout { method, timeout_ms } => {
                write!(
                    f,
                    "python worker timed out on {method} after {timeout_ms}ms"
                )
            }
            Self::RemoteError { code, message } => write!(f, "[{code}] {message}"),
        }
    }
}

impl std::error::Error for PyHostError {}

/// Configuration for [`PyHostSupervisor`].
#[derive(Debug, Clone)]
pub struct PyHostConfig {
    /// Python interpreter executable (e.g., `.venv/bin/python3` or `python3`).
    pub python_bin: PathBuf,
    /// Path to `packages/tofu-pyhost/worker.py`.
    pub worker_script: PathBuf,
    /// Optional workspace root confining all `documents` file paths.
    pub workspace_root: Option<PathBuf>,
    /// Bounded per-request timeout before killing/reaping a wedged worker.
    pub request_timeout: Duration,
    /// Opt-in allow-list of third-party plugin names permitted in `Plugins` mode.
    pub allow_plugins: Vec<String>,
    /// Additional sys.path directories for plugin discovery.
    pub plugin_dirs: Vec<PathBuf>,
    /// Explicit `name=module_or_file` plugin registrations.
    pub plugin_modules: Vec<(String, String)>,
    /// Maximum single response line size in bytes.
    pub max_response_bytes: usize,
}

impl PyHostConfig {
    /// Create a configuration with explicit python interpreter and `worker.py` path.
    pub fn new(python_bin: PathBuf, worker_script: PathBuf) -> Self {
        Self {
            python_bin,
            worker_script,
            workspace_root: None,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            allow_plugins: Vec::new(),
            plugin_dirs: Vec::new(),
            plugin_modules: Vec::new(),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
        }
    }

    /// Discover a Python interpreter from an optional repo root (`.venv/bin/python3`)
    /// or `PATH` (`python3`), without reading any unregistered environment knobs.
    pub fn discover_python(repo_hint: Option<&Path>) -> Option<PathBuf> {
        if let Some(root) = repo_hint {
            let venv = root.join(".venv/bin/python3");
            if venv.is_file() {
                return Some(venv);
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            let mut cur: Option<&Path> = Some(cwd.as_path());
            while let Some(dir) = cur {
                let venv = dir.join(".venv/bin/python3");
                if venv.is_file() {
                    return Some(venv);
                }
                cur = dir.parent();
            }
        }
        if let Ok(path_var) = std::env::var("PATH") {
            for dir in std::env::split_paths(&path_var) {
                let candidate = dir.join("python3");
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    /// Discover `packages/tofu-pyhost/worker.py` relative to current executable or cwd.
    pub fn discover_worker_script(repo_hint: Option<&Path>) -> Option<PathBuf> {
        if let Some(root) = repo_hint {
            let candidate = root.join("packages/tofu-pyhost/worker.py");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if let Ok(exe) = std::env::current_exe() {
            let mut cur = exe.parent();
            while let Some(dir) = cur {
                for rel in ["worker.py", "packages/tofu-pyhost/worker.py"] {
                    let candidate = dir.join(rel);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
                cur = dir.parent();
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            let mut cur: Option<&Path> = Some(cwd.as_path());
            while let Some(dir) = cur {
                for rel in ["worker.py", "packages/tofu-pyhost/worker.py"] {
                    let candidate = dir.join(rel);
                    if candidate.is_file() {
                        return Some(candidate);
                    }
                }
                cur = dir.parent();
            }
        }
        None
    }
}

/// Scrub host secrets before spawning any out-of-process Python worker.
pub fn scrubbed_worker_env() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for (k, v) in std::env::vars() {
        let upper = k.to_ascii_uppercase();
        if upper.contains("SECRET")
            || upper.contains("TOKEN")
            || upper.contains("API_KEY")
            || upper.contains("PASSWORD")
            || upper.contains("PASSWD")
            || upper.contains("CREDENTIAL")
            || upper.contains("PRIVATE_KEY")
            || upper.starts_with("TOFU_STORAGE_")
            || upper.starts_with("AWS_")
        {
            continue;
        }
        out.push((k, v));
    }
    out.push(("PYTHONDONTWRITEBYTECODE".to_owned(), "1".to_owned()));
    out.push(("PYTHONUNBUFFERED".to_owned(), "1".to_owned()));
    out
}

type PendingSlot = Arc<(Mutex<Option<Result<Value, PyHostError>>>, Condvar)>;

struct OwnerWorker {
    pid: u32,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    child: Mutex<Option<Child>>,
    reader: Mutex<Option<JoinHandle<()>>>,
    pending: Arc<Mutex<HashMap<u64, PendingSlot>>>,
    closed: Arc<AtomicBool>,
}

impl OwnerWorker {
    fn spawn(
        config: &PyHostConfig,
        owner_user_id: u64,
        mode: HostMode,
    ) -> Result<Arc<Self>, PyHostError> {
        if !config.worker_script.is_file() {
            return Err(PyHostError::WorkerUnavailable(format!(
                "worker script does not exist: {}",
                config.worker_script.display()
            )));
        }
        let mut cmd = Command::new(&config.python_bin);
        cmd.arg("-u")
            .arg(&config.worker_script)
            .arg("--mode")
            .arg(mode.as_str())
            .arg("--owner-id")
            .arg(owner_user_id.to_string());
        if let Some(ref ws) = config.workspace_root {
            cmd.arg("--workspace").arg(ws);
        }
        if mode == HostMode::Plugins {
            for plugin in &config.allow_plugins {
                cmd.arg("--allow-plugin").arg(plugin);
            }
            for dir in &config.plugin_dirs {
                cmd.arg("--plugin-dir").arg(dir);
            }
            for (name, target) in &config.plugin_modules {
                cmd.arg("--plugin-module").arg(format!("{name}={target}"));
            }
        }
        cmd.env_clear()
            .envs(scrubbed_worker_env())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());

        let mut child = cmd.spawn().map_err(|err| {
            PyHostError::WorkerUnavailable(format!(
                "failed spawning {} {}: {err}",
                config.python_bin.display(),
                config.worker_script.display()
            ))
        })?;
        let pid = child.id();
        let stdin = child.stdin.take().ok_or_else(|| {
            PyHostError::WorkerUnavailable("failed capturing worker stdin".into())
        })?;
        let stdout = child.stdout.take().ok_or_else(|| {
            PyHostError::WorkerUnavailable("failed capturing worker stdout".into())
        })?;

        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let pending: Arc<Mutex<HashMap<u64, PendingSlot>>> = Arc::new(Mutex::new(HashMap::new()));
        let closed = Arc::new(AtomicBool::new(false));

        let reader_pending = Arc::clone(&pending);
        let reader_closed = Arc::clone(&closed);
        let max_bytes = config.max_response_bytes.max(4096);

        let reader = thread::spawn(move || {
            let mut buf_reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match buf_reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(n) if n > max_bytes => {
                        // Oversized response: fail all pending requests and terminate reader.
                        break;
                    }
                    Ok(_) => {}
                }
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let Some(id) = msg.get("id").and_then(Value::as_u64) else {
                    continue;
                };
                let outcome = if msg.get("ok").and_then(Value::as_bool) == Some(true) {
                    Ok(msg.get("result").cloned().unwrap_or(Value::Null))
                } else {
                    let err_obj = msg.get("error").and_then(Value::as_object);
                    let code = err_obj
                        .and_then(|e| e.get("code"))
                        .and_then(Value::as_str)
                        .unwrap_or("worker_error")
                        .to_owned();
                    let message = err_obj
                        .and_then(|e| e.get("message"))
                        .and_then(Value::as_str)
                        .unwrap_or("unknown worker error")
                        .to_owned();
                    if code == "plugin_not_allowed" {
                        Err(PyHostError::PluginNotAllowed(message))
                    } else if code == "owner_scope_mismatch" {
                        Err(PyHostError::OwnerScopeMismatch(message))
                    } else {
                        Err(PyHostError::RemoteError { code, message })
                    }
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
            let stranded: Vec<PendingSlot> = reader_pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .drain()
                .map(|(_, slot)| slot)
                .collect();
            for waiter in stranded {
                let (lock, cv) = &*waiter;
                let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                if guard.is_none() {
                    *guard = Some(Err(PyHostError::WorkerCrashed(
                        "python worker closed stdout unexpectedly".into(),
                    )));
                    cv.notify_all();
                }
            }
        });

        Ok(Arc::new(Self {
            pid,
            stdin,
            child: Mutex::new(Some(child)),
            reader: Mutex::new(Some(reader)),
            pending,
            closed,
        }))
    }

    fn is_alive(&self) -> bool {
        !self.closed.load(Ordering::SeqCst)
    }

    fn write_request(&self, payload: &Value) -> Result<(), PyHostError> {
        let mut encoded = serde_json::to_vec(payload)
            .map_err(|err| PyHostError::InvalidRequest(format!("JSON encode failed: {err}")))?;
        encoded.push(b'\n');
        let mut guard = self.stdin.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pipe) = guard.as_mut() else {
            return Err(PyHostError::WorkerCrashed(
                "worker stdin already closed".into(),
            ));
        };
        pipe.write_all(&encoded)
            .and_then(|()| pipe.flush())
            .map_err(|err| PyHostError::WorkerCrashed(format!("worker stdin write failed: {err}")))
    }

    fn close(&self, force_kill: bool) {
        self.closed.store(true, Ordering::SeqCst);
        // Drop stdin first -> EOF signal to worker.py.
        self.stdin.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            if force_kill {
                let _ = child.kill();
                let _ = child.wait();
            } else {
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            thread::sleep(Duration::from_millis(20));
                        }
                        _ => {
                            let _ = child.kill();
                            let _ = child.wait();
                            break;
                        }
                    }
                }
            }
        }
        if let Some(handle) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

impl Drop for OwnerWorker {
    fn drop(&mut self) {
        self.close(true);
    }
}

/// Multi-owner, lazy, out-of-process Python worker supervisor.
///
/// Each `(owner_user_id, HostMode)` pair receives its own isolated subprocess
/// that is spawned on first use, automatically recovered on crash, and reaped
/// cleanly on timeout or shutdown.
pub struct PyHostSupervisor {
    config: PyHostConfig,
    next_id: AtomicU64,
    workers: Mutex<HashMap<(u64, HostMode), Arc<OwnerWorker>>>,
}

impl PyHostSupervisor {
    pub fn new(config: PyHostConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            next_id: AtomicU64::new(1),
            workers: Mutex::new(HashMap::new()),
        })
    }

    pub fn config(&self) -> &PyHostConfig {
        &self.config
    }

    /// Return the live OS PID of the isolated worker for `(owner_user_id, mode)`, if spawned.
    pub fn active_worker_pid(&self, owner_user_id: u64, mode: HostMode) -> Option<u32> {
        let guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .get(&(owner_user_id, mode))
            .filter(|w| w.is_alive())
            .map(|w| w.pid)
    }

    fn get_or_spawn(
        &self,
        owner_user_id: u64,
        mode: HostMode,
    ) -> Result<Arc<OwnerWorker>, PyHostError> {
        let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&(owner_user_id, mode)) {
            if existing.is_alive() {
                return Ok(Arc::clone(existing));
            }
            // Evict dead worker before respawning.
            if let Some(dead) = guard.remove(&(owner_user_id, mode)) {
                drop(guard);
                dead.close(true);
                guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            }
        }
        let spawned = OwnerWorker::spawn(&self.config, owner_user_id, mode)?;
        guard.insert((owner_user_id, mode), Arc::clone(&spawned));
        Ok(spawned)
    }

    fn evict_worker(&self, owner_user_id: u64, mode: HostMode, target_pid: u32, force_kill: bool) {
        let removed = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            if guard
                .get(&(owner_user_id, mode))
                .is_some_and(|w| w.pid == target_pid)
            {
                guard.remove(&(owner_user_id, mode))
            } else {
                None
            }
        };
        if let Some(worker) = removed {
            worker.close(force_kill);
        }
    }

    /// Invoke one versioned JSON-RPC method against the owner's isolated worker.
    pub fn invoke(
        &self,
        owner_user_id: u64,
        mode: HostMode,
        method: &str,
        params: Value,
    ) -> Result<Value, PyHostError> {
        self.invoke_with_timeout(
            owner_user_id,
            mode,
            method,
            params,
            self.config.request_timeout,
        )
    }

    /// Invoke one versioned JSON-RPC method with an explicit bounded timeout.
    pub fn invoke_with_timeout(
        &self,
        owner_user_id: u64,
        mode: HostMode,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, PyHostError> {
        if owner_user_id == 0 {
            return Err(PyHostError::OwnerScopeMismatch(
                "owner_user_id must be positive".into(),
            ));
        }
        let method = method.trim();
        if method.is_empty() {
            return Err(PyHostError::InvalidRequest(
                "method must be non-empty".into(),
            ));
        }
        if mode == HostMode::Plugins && method == "plugins.call" {
            let plugin = params
                .get("plugin")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let inferred_plugin = if plugin.is_empty() {
                params
                    .get("tool")
                    .and_then(Value::as_str)
                    .and_then(|t| t.strip_prefix("plugin__"))
                    .and_then(|rest| rest.split_once("__"))
                    .map(|(p, _)| p)
                    .unwrap_or("")
            } else {
                plugin
            };
            if !inferred_plugin.is_empty()
                && !self
                    .config
                    .allow_plugins
                    .iter()
                    .any(|allowed| allowed == inferred_plugin)
            {
                return Err(PyHostError::PluginNotAllowed(format!(
                    "plugin {inferred_plugin:?} is not in allow_plugins"
                )));
            }
        }

        let worker = self.get_or_spawn(owner_user_id, mode)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let waiter: PendingSlot = Arc::new((Mutex::new(None), Condvar::new()));
        worker
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, Arc::clone(&waiter));

        let req = json!({
            "protocol": PROTOCOL_VERSION,
            "id": id,
            "owner_id": owner_user_id,
            "method": method,
            "params": params,
        });
        if let Err(err) = worker.write_request(&req) {
            worker
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            self.evict_worker(owner_user_id, mode, worker.pid, true);
            return Err(err);
        }

        let deadline = Instant::now() + timeout;
        let (lock, cv) = &*waiter;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        while guard.is_none() {
            let now = Instant::now();
            if now >= deadline {
                drop(guard);
                worker
                    .pending
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                self.evict_worker(owner_user_id, mode, worker.pid, true);
                return Err(PyHostError::Timeout {
                    method: method.to_owned(),
                    timeout_ms: timeout.as_millis() as u64,
                });
            }
            let remaining = deadline.saturating_duration_since(now);
            let (next_guard, _) = cv
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            guard = next_guard;
        }
        let outcome = guard
            .take()
            .unwrap_or_else(|| Err(PyHostError::WorkerCrashed("empty waiter slot".into())));
        drop(guard);

        if matches!(outcome, Err(PyHostError::WorkerCrashed(_))) {
            self.evict_worker(owner_user_id, mode, worker.pid, true);
        }
        outcome
    }

    /// Gracefully shut down and reap all workers belonging to `owner_user_id`.
    pub fn shutdown_owner(&self, owner_user_id: u64) {
        let to_close: Vec<Arc<OwnerWorker>> = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            let keys: Vec<(u64, HostMode)> = guard
                .keys()
                .copied()
                .filter(|(owner, _)| *owner == owner_user_id)
                .collect();
            keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
        };
        for worker in to_close {
            worker.close(false);
        }
    }

    /// Gracefully shut down and reap every spawned worker across all owners.
    pub fn shutdown_all(&self) {
        let to_close: Vec<Arc<OwnerWorker>> = {
            let mut guard = self.workers.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, w)| w).collect()
        };
        for worker in to_close {
            worker.close(false);
        }
    }
}

impl Drop for PyHostSupervisor {
    fn drop(&mut self) {
        self.shutdown_all();
    }
}
