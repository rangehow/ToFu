//! Out-of-process JSON-lines client to the standalone `tofu-pyhost` supervisor.
//!
//! Strictly confines the two third-party Python boundaries (`documents` for
//! C-bound `pymupdf`/`python-pptx`/`python-docx` and opt-in `plugins` such as
//! `plugins/tofu-trading`) behind an external `tofu-pyhost serve` subprocess —
//! ZERO `libpython` is ever linked into `tofu-engine`.

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

use super::command::scrubbed_child_environment;
use crate::engine::cancel::CancelToken;
use crate::engine::types::ToolRun;

/// Default per-call ceiling for out-of-process document/plugin operations.
pub const DEFAULT_PYHOST_TIMEOUT_MS: u64 = 30_000;

/// Configuration for launching `tofu-pyhost serve` on demand.
#[derive(Debug, Clone)]
pub struct PyHostClientConfig {
    pub pyhost_bin: PathBuf,
    pub python_bin: Option<PathBuf>,
    pub worker_script: Option<PathBuf>,
    pub workspace: Option<PathBuf>,
    pub allow_plugins: Vec<String>,
    pub plugin_dirs: Vec<PathBuf>,
    pub plugin_modules: Vec<String>,
    pub request_timeout_ms: u64,
}

impl PyHostClientConfig {
    /// Auto-discover the compiled `tofu-pyhost` binary and optional `worker.py`.
    pub fn discover(
        explicit_bin: Option<&Path>,
        explicit_worker: Option<&Path>,
        explicit_python: Option<&Path>,
        workspace: Option<PathBuf>,
        allow_plugins: Vec<String>,
    ) -> Option<Self> {
        let pyhost_bin = discover_pyhost_binary(explicit_bin)?;
        let worker_script = explicit_worker.map(Path::to_path_buf);
        let python_bin = explicit_python.map(Path::to_path_buf);
        Some(Self {
            pyhost_bin,
            python_bin,
            worker_script,
            workspace,
            allow_plugins,
            plugin_dirs: Vec::new(),
            plugin_modules: Vec::new(),
            request_timeout_ms: DEFAULT_PYHOST_TIMEOUT_MS,
        })
    }
}

/// Locate a compiled `tofu-pyhost` binary near the current executable, in the
/// repo tree, or on `PATH`.
pub fn discover_pyhost_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
            if let Some(parent) = dir.parent().and_then(Path::parent) {
                roots.push(parent.to_path_buf());
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for root in roots {
        let direct = root.join("tofu-pyhost");
        if direct.is_file() {
            return Some(direct);
        }
        for profile in ["release", "debug"] {
            let candidate = root
                .join("packages")
                .join("tofu-pyhost")
                .join("target")
                .join(profile)
                .join("tofu-pyhost");
            if candidate.is_file() {
                return Some(candidate);
            }
            let flat = root.join("target").join(profile).join("tofu-pyhost");
            if flat.is_file() {
                return Some(flat);
            }
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for entry in std::env::split_paths(&path_var) {
            let candidate = entry.join("tofu-pyhost");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PyHostClientError {
    Spawn(String),
    Io(String),
    Protocol(String),
    Remote { code: String, message: String },
    Cancelled,
}

impl std::fmt::Display for PyHostClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(m) => write!(f, "tofu-pyhost spawn failed: {m}"),
            Self::Io(m) => write!(f, "tofu-pyhost I/O failed: {m}"),
            Self::Protocol(m) => write!(f, "tofu-pyhost protocol error: {m}"),
            Self::Remote { code, message } => write!(f, "{code}: {message}"),
            Self::Cancelled => write!(f, "tofu-pyhost call cancelled"),
        }
    }
}

impl std::error::Error for PyHostClientError {}

struct PyHostProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl PyHostProcess {
    fn spawn(cfg: &PyHostClientConfig) -> Result<Self, PyHostClientError> {
        let mut cmd = Command::new(&cfg.pyhost_bin);
        cmd.arg("serve");
        if let Some(ref py) = cfg.python_bin {
            cmd.arg("--python").arg(py);
        }
        if let Some(ref worker) = cfg.worker_script {
            cmd.arg("--worker").arg(worker);
        }
        if let Some(ref ws) = cfg.workspace {
            cmd.arg("--workspace").arg(ws);
        }
        cmd.arg("--timeout-ms")
            .arg(cfg.request_timeout_ms.to_string());
        for plugin in &cfg.allow_plugins {
            cmd.arg("--allow-plugin").arg(plugin);
        }
        for dir in &cfg.plugin_dirs {
            cmd.arg("--plugin-dir").arg(dir);
        }
        for module in &cfg.plugin_modules {
            cmd.arg("--plugin-module").arg(module);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .envs(scrubbed_child_environment());

        let mut child = cmd.spawn().map_err(|err| {
            PyHostClientError::Spawn(format!("{}: {err}", cfg.pyhost_bin.display()))
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| PyHostClientError::Spawn("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| PyHostClientError::Spawn("missing child stdout".into()))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn request(
        &mut self,
        id: u64,
        owner_user_id: u64,
        mode: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, PyHostClientError> {
        let line = serde_json::to_string(&json!({
            "id": id,
            "owner_id": owner_user_id,
            "mode": mode,
            "method": method,
            "params": params,
        }))
        .map_err(|err| PyHostClientError::Protocol(format!("encode failed: {err}")))?;
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|err| PyHostClientError::Io(format!("write failed: {err}")))?;

        let mut resp = String::new();
        let n = self
            .stdout
            .read_line(&mut resp)
            .map_err(|err| PyHostClientError::Io(format!("read failed: {err}")))?;
        if n == 0 {
            return Err(PyHostClientError::Io(
                "unexpected EOF from tofu-pyhost".into(),
            ));
        }
        let parsed: Value = serde_json::from_str(resp.trim())
            .map_err(|err| PyHostClientError::Protocol(format!("invalid JSON: {err}")))?;
        if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let err_obj = parsed.get("error");
            let code = err_obj
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("pyhost_error")
                .to_owned();
            let message = err_obj
                .and_then(|e| e.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("tofu-pyhost request failed")
                .to_owned();
            Err(PyHostClientError::Remote { code, message })
        }
    }

    fn shutdown(&mut self) {
        let _ = self
            .stdin
            .write_all(b"{\"id\":0,\"method\":\"shutdown\"}\n");
        let _ = self.stdin.flush();
        let deadline = std::time::Instant::now() + Duration::from_millis(250);
        while std::time::Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for PyHostProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Demand-spawned persistent client to `tofu-pyhost serve`.
///
/// The `tofu-pyhost` supervisor itself enforces per-`(owner_user_id, mode)`
/// isolated Python subprocesses, bounded timeouts, and crash recovery.
pub struct PyHostClient {
    config: PyHostClientConfig,
    process: Mutex<Option<PyHostProcess>>,
    next_id: AtomicU64,
    closed: AtomicBool,
}

impl PyHostClient {
    pub fn new(config: PyHostClientConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            process: Mutex::new(None),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        })
    }

    /// Invoke a document extraction/generation method (`pdf.extract_text`,
    /// `pdf.to_markdown`, `pdf.metadata`, `pptx.read`, `pptx.create`,
    /// `docx.read`, `docx.create`, `doc.extract`).
    pub fn invoke_documents(
        &self,
        owner_user_id: u64,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, PyHostClientError> {
        self.call_mode(owner_user_id, "documents", method, params, cancel)
    }

    /// Invoke an opt-in third-party Python plugin method (`plugins.list`,
    /// `plugins.call`).
    pub fn invoke_plugins(
        &self,
        owner_user_id: u64,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, PyHostClientError> {
        self.call_mode(owner_user_id, "plugins", method, params, cancel)
    }

    fn call_mode(
        &self,
        owner_user_id: u64,
        mode: &str,
        method: &str,
        params: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, PyHostClientError> {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return Err(PyHostClientError::Cancelled);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
                return Err(PyHostClientError::Cancelled);
            }
            let need_spawn = match guard.as_mut() {
                Some(p) => !p.is_alive(),
                None => true,
            };
            if need_spawn {
                *guard = Some(PyHostProcess::spawn(&self.config)?);
            }
            let proc = guard.as_mut().expect("spawned above");
            match proc.request(id, owner_user_id, mode, method, params) {
                Ok(result) => return Ok(result),
                Err(PyHostClientError::Io(_)) if attempt == 0 => {
                    *guard = None;
                    continue;
                }
                Err(err) => {
                    if matches!(
                        err,
                        PyHostClientError::Io(_) | PyHostClientError::Protocol(_)
                    ) {
                        *guard = None;
                    }
                    return Err(err);
                }
            }
        }
        Err(PyHostClientError::Io(
            "tofu-pyhost failed after respawn retry".into(),
        ))
    }

    /// Execute a document tool (`pdf_*`, `pptx_*`, `docx_*`, `doc_extract`).
    pub fn run_document_tool(
        &self,
        owner_user_id: u64,
        method: &str,
        args: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        match self.invoke_documents(owner_user_id, method, args, cancel) {
            Ok(result) => ToolRun::Finished {
                output: format_pyhost_result(&result),
                is_error: false,
            },
            Err(PyHostClientError::Cancelled) => ToolRun::Cancelled { entered: false },
            Err(err) => ToolRun::Finished {
                output: format!("Error in document tool ({method}): {err}"),
                is_error: true,
            },
        }
    }

    /// Execute a third-party Python plugin tool (`plugin_list`, `plugin_call`,
    /// `plugin__<name>`, or `trading_*`).
    pub fn run_plugin_tool(
        &self,
        owner_user_id: u64,
        tool_name: &str,
        args: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        let (method, params) = if tool_name == "plugin_list" {
            ("plugins.list", json!({}))
        } else if tool_name == "plugin_call" {
            let name = args
                .get("name")
                .or_else(|| args.get("tool"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if name.is_empty() {
                return ToolRun::Finished {
                    output: "Error: plugin_call requires `name`".into(),
                    is_error: true,
                };
            }
            let inner = args
                .get("arguments")
                .or_else(|| args.get("args"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            ("plugins.call", json!({"name": name, "arguments": inner}))
        } else {
            let resolved_name = tool_name.strip_prefix("plugin__").unwrap_or(tool_name);
            (
                "plugins.call",
                json!({"name": resolved_name, "arguments": args}),
            )
        };
        match self.invoke_plugins(owner_user_id, method, &params, cancel) {
            Ok(result) => ToolRun::Finished {
                output: format_pyhost_result(&result),
                is_error: false,
            },
            Err(PyHostClientError::Cancelled) => ToolRun::Cancelled { entered: false },
            Err(err) => ToolRun::Finished {
                output: format!("Error in plugin tool ({tool_name}): {err}"),
                is_error: true,
            },
        }
    }

    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let mut guard = self.process.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(mut proc) = guard.take() {
            proc.shutdown();
        }
    }
}

impl Drop for PyHostClient {
    fn drop(&mut self) {
        self.close();
    }
}

fn format_pyhost_result(result: &Value) -> String {
    if let Some(text) = result.as_str() {
        return text.to_owned();
    }
    if let Some(text) = result.get("text").and_then(Value::as_str) {
        if result.as_object().is_some_and(|m| m.len() == 1) {
            return text.to_owned();
        }
    }
    serde_json::to_string_pretty(result).unwrap_or_else(|_| result.to_string())
}
