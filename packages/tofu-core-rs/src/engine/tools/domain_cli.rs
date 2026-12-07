//! Hybrid in-process and JSON-lines pool for pure-Rust domain engines.
//!
//! For every domain crate already linked into `tofu-core-rs` (`project`,
//! `browser`, `channels-router`, `knowledge-studio`, `media-studio`, `paper`,
//! `research`, `orchestration`, `memory`, `scheduler`, `runtime-ops`,
//! `compaction`, `oauth`, `model-routing`, `tools`), [`DomainCliPool::call`]
//! executes **directly in-process** against a per-domain Mutex-guarded RPC
//! state — zero subprocess spawn, zero stdio pipe roundtrip, zero external
//! binary installation required.
//!
//! Only external/unlinked domain binaries (`swarm`, `node`,
//! `mcp-and-tooling`), or domains explicitly overridden via
//! `explicit_bins` (e.g., mock CLIs in tests), fall back to persistent
//! `<bin> jsonl` stdio worker subprocesses.
//!
//! External wire protocol (`packages/tofu-*/src/bin/*_cli.rs`):
//! - Request line: `{"id": <u64>, "op": "<operation>", "payload": {...}}\n`
//! - Response line: `{"id": <u64>, "ok": true, "result": ...}\n` or
//!   `{"id": <u64>, "ok": false, "error": "...", "error_type": "..."}\n`

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use super::command::scrubbed_child_environment;
use crate::engine::cancel::CancelToken;
use crate::engine::types::ToolRun;

/// Default per-request ceiling for domain CLI RPCs.
pub const DEFAULT_DOMAIN_CLI_TIMEOUT: Duration = Duration::from_secs(60);

/// Pure-Rust domain CLI targets addressable by [`DomainCliPool`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DomainKind {
    Project,
    Browser,
    ChannelsRouter,
    KnowledgeStudio,
    MediaStudio,
    Paper,
    Research,
    Orchestration,
    Swarm,
    Memory,
    Scheduler,
    RuntimeOps,
    Node,
    McpTooling,
    Compaction,
    OAuth,
    ModelRouting,
    Tools,
}

impl DomainKind {
    /// Compiled binary executable name.
    pub fn binary_name(self) -> &'static str {
        match self {
            Self::Project => "tofu-project-cli",
            Self::Browser => "tofu-browser-cli",
            Self::ChannelsRouter => "tofu-channels-router-cli",
            Self::KnowledgeStudio => "tofu-knowledge-studio-cli",
            Self::MediaStudio => "tofu-media-studio-cli",
            Self::Paper => "tofu-paper-cli",
            Self::Research => "tofu-research-cli",
            Self::Orchestration => "tofu-orchestration-cli",
            Self::Swarm => "tofu-swarm-cli",
            Self::Memory => "tofu-memory-cli",
            Self::Scheduler => "tofu-scheduler-cli",
            Self::RuntimeOps => "tofu-runtime-ops-cli",
            Self::Node => "tofu-node",
            Self::McpTooling => "tofu-mcp-and-tooling-cli",
            Self::Compaction => "tofu-compaction-cli",
            Self::OAuth => "tofu-oauth-cli",
            Self::ModelRouting => "tofu-model-routing-cli",
            Self::Tools => "tofu-tools-cli",
        }
    }

    /// Package directory under `packages/` containing this crate.
    pub fn package_dir(self) -> &'static str {
        match self {
            Self::Project => "tofu-project",
            Self::Browser => "tofu-browser",
            Self::ChannelsRouter => "tofu-channels-router",
            Self::KnowledgeStudio => "tofu-knowledge-studio",
            Self::MediaStudio => "tofu-media-studio",
            Self::Paper => "tofu-paper",
            Self::Research => "tofu-research",
            Self::Orchestration => "tofu-orchestration",
            Self::Swarm => "tofu-swarm",
            Self::Memory => "tofu-memory",
            Self::Scheduler => "tofu-scheduler",
            Self::RuntimeOps => "tofu-runtime-ops",
            Self::Node => "tofu-node",
            Self::McpTooling => "tofu-mcp-and-tooling",
            Self::Compaction => "tofu-compaction",
            Self::OAuth => "tofu-oauth",
            Self::ModelRouting => "tofu-model-routing",
            Self::Tools => "tofu-tools",
        }
    }

    /// CLI subcommand that puts the binary into persistent JSON-lines mode.
    pub fn jsonl_subcommand(self) -> &'static [&'static str] {
        match self {
            Self::Node => &["jsonl"],
            _ => &["jsonl"],
        }
    }

    /// Whether this domain crate is linked directly into `tofu-core-rs` and
    /// executes in-process by default (unless overridden in `explicit_bins`).
    pub fn is_in_process(self) -> bool {
        matches!(
            self,
            Self::Project
                | Self::Browser
                | Self::ChannelsRouter
                | Self::KnowledgeStudio
                | Self::MediaStudio
                | Self::Paper
                | Self::Research
                | Self::Orchestration
                | Self::Memory
                | Self::Scheduler
                | Self::RuntimeOps
                | Self::Compaction
                | Self::OAuth
                | Self::ModelRouting
                | Self::Tools
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainCliError {
    BinaryNotFound { domain: DomainKind, binary: String },
    Spawn(String),
    Io(String),
    Protocol(String),
    Remote { error_type: String, message: String },
    Timeout(Duration),
    Cancelled,
}

impl std::fmt::Display for DomainCliError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BinaryNotFound { domain, binary } => {
                write!(f, "domain CLI {binary:?} for {domain:?} not found")
            }
            Self::Spawn(msg) => write!(f, "domain CLI spawn failed: {msg}"),
            Self::Io(msg) => write!(f, "domain CLI I/O failed: {msg}"),
            Self::Protocol(msg) => write!(f, "domain CLI protocol error: {msg}"),
            Self::Remote {
                error_type,
                message,
            } => write!(f, "{error_type}: {message}"),
            Self::Timeout(limit) => write!(
                f,
                "domain CLI request timed out after {}s",
                limit.as_secs()
            ),
            Self::Cancelled => write!(f, "domain CLI request cancelled"),
        }
    }
}

impl std::error::Error for DomainCliError {}

struct DomainProcess {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<io::Result<String>>,
    _reader: JoinHandle<()>,
}

impl DomainProcess {
    fn spawn(bin: &Path, subcommand: &[&str]) -> Result<Self, DomainCliError> {
        let mut cmd = Command::new(bin);
        cmd.args(subcommand)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_clear()
            .envs(scrubbed_child_environment());
        let mut child = cmd
            .spawn()
            .map_err(|err| DomainCliError::Spawn(format!("{}: {err}", bin.display())))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| DomainCliError::Spawn("missing child stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| DomainCliError::Spawn("missing child stdout".into()))?;
        let (tx, lines) = mpsc::channel();
        let reader = std::thread::Builder::new()
            .name("tofu-domain-cli-stdout".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                loop {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) => break,
                        Ok(_) => {
                            if tx.send(Ok(line)).is_err() {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = tx.send(Err(err));
                            break;
                        }
                    }
                }
            })
            .map_err(|err| DomainCliError::Spawn(format!("spawn stdout reader: {err}")))?;
        Ok(Self {
            child,
            stdin,
            lines,
            _reader: reader,
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn roundtrip(
        &mut self,
        id: u64,
        op: &str,
        payload: &Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        let req = json!({
            "id": id,
            "op": op,
            "payload": payload,
        });
        let encoded = serde_json::to_string(&req)
            .map_err(|err| DomainCliError::Protocol(format!("request encode failed: {err}")))?;
        self.stdin
            .write_all(encoded.as_bytes())
            .and_then(|_| self.stdin.write_all(b"\n"))
            .and_then(|_| self.stdin.flush())
            .map_err(|err| DomainCliError::Io(format!("write failed: {err}")))?;

        let deadline = Instant::now() + timeout;
        let line = loop {
            if cancel.is_cancelled() {
                self.shutdown();
                return Err(DomainCliError::Cancelled);
            }
            let now = Instant::now();
            if now >= deadline {
                self.shutdown();
                return Err(DomainCliError::Timeout(timeout));
            }
            let slice = deadline
                .saturating_duration_since(now)
                .min(Duration::from_millis(50));
            match self.lines.recv_timeout(slice) {
                Ok(Ok(line)) => break line,
                Ok(Err(err)) => {
                    self.shutdown();
                    return Err(DomainCliError::Io(format!("read failed: {err}")));
                }
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    self.shutdown();
                    return Err(DomainCliError::Io(
                        "unexpected EOF from domain CLI".into(),
                    ));
                }
            }
        };
        let parsed: Value = serde_json::from_str(line.trim()).map_err(|err| {
            DomainCliError::Protocol(format!(
                "invalid JSON response from domain CLI: {err}: {}",
                line.trim()
            ))
        })?;
        if parsed.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
        } else {
            let error_type = parsed
                .get("error_type")
                .or_else(|| parsed.get("code"))
                .and_then(Value::as_str)
                .unwrap_or("DomainError")
                .to_owned();
            let message = parsed
                .get("error")
                .or_else(|| parsed.get("message"))
                .and_then(Value::as_str)
                .unwrap_or("domain CLI operation failed")
                .to_owned();
            Err(DomainCliError::Remote {
                error_type,
                message,
            })
        }
    }

    fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for DomainProcess {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn remote_error_from_map(map: Map<String, Value>) -> DomainCliError {
    let error_type = map
        .get("error_type")
        .or_else(|| map.get("error_kind"))
        .or_else(|| map.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("DomainError")
        .to_owned();
    let message = map
        .get("error")
        .or_else(|| map.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("domain CLI operation failed")
        .to_owned();
    DomainCliError::Remote {
        error_type,
        message,
    }
}

enum InProcessEngine {
    Project(tofu_project::rpc::RpcState),
    Browser(tofu_browser::rpc::RpcState),
    ChannelsRouter(tofu_channels_router::RpcEngine),
    KnowledgeStudio(tofu_knowledge_studio::rpc::RpcState),
    MediaStudio(tofu_media_studio::rpc::RpcState),
    Paper(tofu_paper::rpc::RpcState),
    Research(tofu_research::rpc::RpcState),
    Orchestration(tofu_orchestration::rpc::RpcEngine),
    Memory(tofu_memory::rpc::RpcEngine),
    Scheduler,
    RuntimeOps(tofu_runtime_ops::rpc::RpcState),
    Compaction(tofu_compaction::rpc::RpcState),
    OAuth(tofu_oauth::rpc::RpcState),
    ModelRouting(tofu_model_routing::rpc::RpcState),
    Tools(tofu_tools::rpc::RpcState),
}

impl InProcessEngine {
    fn new(domain: DomainKind) -> Option<Self> {
        match domain {
            DomainKind::Project => Some(Self::Project(tofu_project::rpc::RpcState::new())),
            DomainKind::Browser => Some(Self::Browser(tofu_browser::rpc::RpcState::new())),
            DomainKind::ChannelsRouter => {
                Some(Self::ChannelsRouter(tofu_channels_router::RpcEngine::new()))
            }
            DomainKind::KnowledgeStudio => Some(Self::KnowledgeStudio(
                tofu_knowledge_studio::rpc::RpcState::new(),
            )),
            DomainKind::MediaStudio => {
                Some(Self::MediaStudio(tofu_media_studio::rpc::RpcState::new()))
            }
            DomainKind::Paper => Some(Self::Paper(tofu_paper::rpc::RpcState::new())),
            DomainKind::Research => Some(Self::Research(tofu_research::rpc::RpcState::new())),
            DomainKind::Orchestration => Some(Self::Orchestration(
                tofu_orchestration::rpc::RpcEngine::new(),
            )),
            DomainKind::Memory => Some(Self::Memory(tofu_memory::rpc::RpcEngine::new())),
            DomainKind::Scheduler => Some(Self::Scheduler),
            DomainKind::RuntimeOps => Some(Self::RuntimeOps(tofu_runtime_ops::rpc::RpcState::new())),
            DomainKind::Compaction => {
                Some(Self::Compaction(tofu_compaction::rpc::RpcState::new()))
            }
            DomainKind::OAuth => Some(Self::OAuth(tofu_oauth::rpc::RpcState::new())),
            DomainKind::ModelRouting => Some(Self::ModelRouting(
                tofu_model_routing::rpc::RpcState::new(),
            )),
            DomainKind::Tools => Some(Self::Tools(tofu_tools::rpc::RpcState::new())),
            DomainKind::Swarm | DomainKind::Node | DomainKind::McpTooling => None,
        }
    }

    fn dispatch(&mut self, op: &str, payload: &Value) -> Result<Value, DomainCliError> {
        match self {
            Self::Project(state) => tofu_project::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::Browser(state) => tofu_browser::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::ChannelsRouter(engine) => {
                engine
                    .dispatch(op, payload)
                    .map_err(|err| DomainCliError::Remote {
                        error_type: err.error_type,
                        message: err.message,
                    })
            }
            Self::KnowledgeStudio(state) => {
                tofu_knowledge_studio::rpc::dispatch_op(state, op, payload)
                    .map_err(|err| remote_error_from_map(err.to_response_map()))
            }
            Self::MediaStudio(state) => tofu_media_studio::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::Paper(state) => tofu_paper::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::Research(state) => tofu_research::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::Orchestration(engine) => {
                engine
                    .dispatch(op, payload)
                    .map_err(|err| DomainCliError::Remote {
                        error_type: err.kind,
                        message: err.message,
                    })
            }
            Self::Memory(engine) => {
                engine
                    .dispatch(op, payload)
                    .map_err(|err| DomainCliError::Remote {
                        error_type: err.kind.to_owned(),
                        message: err.message,
                    })
            }
            Self::Scheduler => {
                tofu_scheduler::rpc::dispatch_op(op, payload).map_err(|err| {
                    DomainCliError::Remote {
                        error_type: err.error_type.to_owned(),
                        message: err.message,
                    }
                })
            }
            Self::RuntimeOps(state) => tofu_runtime_ops::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::Compaction(state) => tofu_compaction::rpc::dispatch_op(state, op, payload)
                .map_err(|err| DomainCliError::Remote {
                    error_type: err.error_type.to_owned(),
                    message: err.message,
                }),
            Self::OAuth(state) => tofu_oauth::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::ModelRouting(state) => tofu_model_routing::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
            Self::Tools(state) => tofu_tools::rpc::dispatch_op(state, op, payload)
                .map_err(|err| remote_error_from_map(err.to_response_map())),
        }
    }
}

/// Demand-driven idle-reuse pool for one domain: concurrent callers check out
/// an idle worker or spawn a fresh one without holding any lock across stdio
/// I/O, honoring "hardware never limits work", while linked Rust domains run
/// directly in-process against a persistent `InProcessEngine`.
struct DomainSlot {
    idle: Mutex<Vec<DomainProcess>>,
    in_process: Mutex<Option<InProcessEngine>>,
}

impl Default for DomainSlot {
    fn default() -> Self {
        Self {
            idle: Mutex::new(Vec::new()),
            in_process: Mutex::new(None),
        }
    }
}

impl DomainSlot {
    fn checkout_or_spawn(
        &self,
        bin: &Path,
        subcommand: &[&str],
    ) -> Result<DomainProcess, DomainCliError> {
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        while let Some(mut proc) = guard.pop() {
            if proc.is_alive() {
                return Ok(proc);
            }
        }
        drop(guard);
        DomainProcess::spawn(bin, subcommand)
    }

    fn checkin(&self, mut proc: DomainProcess, closed: &AtomicBool) {
        if closed.load(Ordering::SeqCst) || !proc.is_alive() {
            drop(proc);
            return;
        }
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if closed.load(Ordering::SeqCst) {
            drop(guard);
            drop(proc);
            return;
        }
        guard.push(proc);
    }

    fn drain_all(&self) {
        let mut guard = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
        let mut in_proc = self.in_process.lock().unwrap_or_else(|e| e.into_inner());
        *in_proc = None;
    }
}

/// Persistent lazy-spawned pool of pure-Rust domain CLI JSON-lines workers.
///
/// Each domain spawns on first demand, stays resident across turns, recovers
/// automatically if a child exits unexpectedly, and shuts down cleanly on
/// [`DomainCliPool::close`] or `Drop`.
pub struct DomainCliPool {
    explicit_bins: HashMap<DomainKind, PathBuf>,
    search_roots: Vec<PathBuf>,
    slots: Mutex<HashMap<DomainKind, Arc<DomainSlot>>>,
    next_id: AtomicU64,
    closed: AtomicBool,
}

impl DomainCliPool {
    /// Create a pool discovering domain binaries relative to `search_roots`,
    /// the current executable directory, `packages/<crate>/target/{release,debug}`,
    /// and `PATH`.
    pub fn new(
        explicit_bins: HashMap<DomainKind, PathBuf>,
        search_roots: Vec<PathBuf>,
    ) -> Arc<Self> {
        Arc::new(Self {
            explicit_bins,
            search_roots,
            slots: Mutex::new(HashMap::new()),
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
        })
    }

    /// Create a default pool auto-discovering binaries next to the running
    /// executable and in the workspace/repo tree.
    pub fn discover_default(data_root: Option<&Path>) -> Arc<Self> {
        let mut roots = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            if let Some(dir) = exe.parent() {
                roots.push(dir.to_path_buf());
                if let Some(repo_root) = dir.parent().and_then(Path::parent) {
                    roots.push(repo_root.to_path_buf());
                }
            }
        }
        if let Ok(cwd) = std::env::current_dir() {
            roots.push(cwd);
        }
        if let Some(root) = data_root {
            roots.push(root.to_path_buf());
        }
        Self::new(HashMap::new(), roots)
    }

    /// Resolve the executable path for `domain`.
    pub fn resolve_binary(&self, domain: DomainKind) -> Option<PathBuf> {
        if let Some(explicit) = self.explicit_bins.get(&domain) {
            return explicit.is_file().then(|| explicit.clone());
        }
        let bin_name = domain.binary_name();
        let pkg_dir = domain.package_dir();
        for root in &self.search_roots {
            let direct = root.join(bin_name);
            if direct.is_file() {
                return Some(direct);
            }
            for profile in ["release", "debug"] {
                let target_root = root.join("target").join(profile).join(bin_name);
                if target_root.is_file() {
                    return Some(target_root);
                }
                let pkg_target = root
                    .join("packages")
                    .join(pkg_dir)
                    .join("target")
                    .join(profile)
                    .join(bin_name);
                if pkg_target.is_file() {
                    return Some(pkg_target);
                }
            }
        }
        if let Some(path_var) = std::env::var_os("PATH") {
            for entry in std::env::split_paths(&path_var) {
                let candidate = entry.join(bin_name);
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
        None
    }

    fn slot_for(&self, domain: DomainKind) -> Arc<DomainSlot> {
        let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            guard
                .entry(domain)
                .or_insert_with(|| Arc::new(DomainSlot::default())),
        )
    }

    /// Invoke `op` with `payload` for `domain`.
    ///
    /// Linked Rust domain crates execute directly in-process against a
    /// persistent per-domain state unless an explicit binary override was
    /// registered in `explicit_bins` for `domain`. Unlinked external binaries
    /// (and explicitly overridden domains) run against an idle or freshly
    /// spawned worker enforcing [`DEFAULT_DOMAIN_CLI_TIMEOUT`] and cancellation,
    /// automatically respawning once if a pooled worker died before or during
    /// write/read.
    pub fn call(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        self.call_with_timeout(domain, op, payload, DEFAULT_DOMAIN_CLI_TIMEOUT, cancel)
    }

    /// Invoke `op` with an explicit timeout ceiling and cancellation token.
    pub fn call_with_timeout(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return Err(DomainCliError::Cancelled);
        }
        let has_explicit_override = self.explicit_bins.contains_key(&domain);
        if !has_explicit_override && domain.is_in_process() {
            let slot = self.slot_for(domain);
            let mut guard = slot.in_process.lock().unwrap_or_else(|e| e.into_inner());
            if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
                return Err(DomainCliError::Cancelled);
            }
            let engine = guard.get_or_insert_with(|| {
                InProcessEngine::new(domain).expect("domain.is_in_process() checked above")
            });
            return engine.dispatch(op, payload);
        }
        let bin = self
            .resolve_binary(domain)
            .ok_or_else(|| DomainCliError::BinaryNotFound {
                domain,
                binary: domain.binary_name().to_owned(),
            })?;
        let slot = self.slot_for(domain);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        for attempt in 0..2 {
            if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
                return Err(DomainCliError::Cancelled);
            }
            let mut proc = slot.checkout_or_spawn(&bin, domain.jsonl_subcommand())?;
            match proc.roundtrip(id, op, payload, timeout, cancel) {
                Ok(result) => {
                    slot.checkin(proc, &self.closed);
                    return Ok(result);
                }
                Err(DomainCliError::Io(_)) if attempt == 0 => {
                    // Worker crashed or closed pipe: discard and retry once on a fresh worker.
                    drop(proc);
                    continue;
                }
                Err(DomainCliError::Remote {
                    error_type,
                    message,
                }) => {
                    // Application-level domain error: the child itself is still healthy.
                    slot.checkin(proc, &self.closed);
                    return Err(DomainCliError::Remote {
                        error_type,
                        message,
                    });
                }
                Err(err) => {
                    drop(proc);
                    return Err(err);
                }
            }
        }
        Err(DomainCliError::Io(
            "domain CLI failed after crash recovery retry".into(),
        ))
    }

    /// Invoke a domain CLI operation and format its output as a [`ToolRun`].
    pub fn run_tool(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> ToolRun {
        match self.call(domain, op, payload, cancel) {
            Ok(result) => {
                let output = match result {
                    Value::String(s) => s,
                    other => {
                        serde_json::to_string_pretty(&other).unwrap_or_else(|_| other.to_string())
                    }
                };
                ToolRun::Finished {
                    output,
                    is_error: false,
                }
            }
            Err(DomainCliError::Cancelled) => ToolRun::Cancelled { entered: false },
            Err(DomainCliError::BinaryNotFound { binary, .. }) => ToolRun::RefusedBeforeEntry {
                reason: format!("domain CLI binary {binary:?} is not installed or built"),
            },
            Err(err) => ToolRun::Finished {
                output: format!("Error invoking {}::{op}: {err}", domain.binary_name()),
                is_error: true,
            },
        }
    }

    /// Terminate and reap all resident domain CLI child processes and drop
    /// retained in-process domain states.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let slots: Vec<Arc<DomainSlot>> = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, s)| s).collect()
        };
        for slot in slots {
            slot.drain_all();
        }
    }
}

impl Drop for DomainCliPool {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    #[cfg(unix)]
    #[test]
    fn pool_speaks_jsonl_and_recovers_from_worker_crash() {
        use std::os::unix::fs::PermissionsExt;

        static SEQ: AtomicU64 = AtomicU64::new(1);
        let dir = std::env::temp_dir().join(format!(
            "tofu-domain-cli-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let fake_cli = dir.join("fake-project-cli.sh");
        let counter_file = dir.join("spawns.txt");
        let script = format!(
            r#"#!/bin/sh
echo "spawn" >> "{counter}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"op":"crash_once"'*)
      if [ ! -f "{dir}/crashed" ]; then
        touch "{dir}/crashed"
        exit 139
      fi
      printf '{{"id":%s,"ok":true,"result":{{"recovered":true}}}}\n' "$id"
      ;;
    *'"op":"echo"'*)
      printf '{{"id":%s,"ok":true,"result":{{"pid":%s,"op":"echo"}}}}\n' "$id" "$$"
      ;;
    *)
      printf '{{"id":%s,"ok":false,"error_type":"UnknownOp","error":"bad op"}}\n' "$id"
      ;;
  esac
done
"#,
            counter = counter_file.display(),
            dir = dir.display()
        );
        fs::write(&fake_cli, script).unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();

        let mut bins = HashMap::new();
        bins.insert(DomainKind::Project, fake_cli);
        let pool = DomainCliPool::new(bins, Vec::new());
        let cancel = CancelToken::new();

        // 1. Two calls reuse the exact same persistent PID.
        let r1 = pool
            .call(DomainKind::Project, "echo", &json!({"x": 1}), &cancel)
            .unwrap();
        let r2 = pool
            .call(DomainKind::Project, "echo", &json!({"x": 2}), &cancel)
            .unwrap();
        assert_eq!(r1["pid"], r2["pid"]);

        // 2. Crash mid-request triggers automatic respawn and transparent recovery!
        let recovered = pool
            .call(DomainKind::Project, "crash_once", &json!({}), &cancel)
            .unwrap();
        assert_eq!(recovered["recovered"], true);

        // 3. Remote error propagates cleanly without killing the healthy worker.
        let err = pool
            .call(DomainKind::Project, "nope", &json!({}), &cancel)
            .unwrap_err();
        assert!(matches!(err, DomainCliError::Remote { .. }));

        pool.close();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_linked_domains_execute_in_process_without_binaries() {
        let pool = DomainCliPool::new(HashMap::new(), Vec::new());
        let cancel = CancelToken::new();

        let linked_probes: &[(DomainKind, &str)] = &[
            (DomainKind::Project, "version"),
            (DomainKind::Browser, "version"),
            (DomainKind::ChannelsRouter, "ping"),
            (DomainKind::KnowledgeStudio, "version"),
            (DomainKind::MediaStudio, "version"),
            (DomainKind::Paper, "version"),
            (DomainKind::Research, "version"),
            (DomainKind::Orchestration, "ping"),
            (DomainKind::Memory, "ping"),
            (DomainKind::Scheduler, "ping"),
            (DomainKind::RuntimeOps, "version"),
            (DomainKind::Compaction, "version"),
            (DomainKind::OAuth, "version"),
            (DomainKind::ModelRouting, "version"),
            (DomainKind::Tools, "version"),
        ];

        for &(domain, op) in linked_probes {
            assert!(domain.is_in_process(), "{domain:?} should be in-process");
            let res = pool
                .call(domain, op, &json!({}), &cancel)
                .unwrap_or_else(|err| panic!("{domain:?}::{op} failed in-process: {err}"));
            assert!(
                res.is_object(),
                "expected JSON object from {domain:?}::{op}, got {res}"
            );
        }

        // Unknown op surfaces as Remote error rather than BinaryNotFound.
        let err = pool
            .call(DomainKind::Project, "__definitely_unknown_op__", &json!({}), &cancel)
            .unwrap_err();
        assert!(
            matches!(err, DomainCliError::Remote { .. }),
            "expected Remote error, got {err:?}"
        );

        pool.close();
    }

    #[test]
    fn in_process_state_persists_across_calls_and_honors_cancel_and_close() {
        let pool = DomainCliPool::new(HashMap::new(), Vec::new());
        let cancel = CancelToken::new();

        // Stateful handle allocated in tofu-project survives across calls.
        let compiled = pool
            .call(
                DomainKind::Project,
                "glob_compile",
                &json!({"glob": "**/*.rs"}),
                &cancel,
            )
            .unwrap();
        let handle = compiled["handle"]
            .as_u64()
            .expect("glob_compile must return handle");
        let matched = pool
            .call(
                DomainKind::Project,
                "glob_match",
                &json!({"handle": handle, "path": "src/main.rs"}),
                &cancel,
            )
            .unwrap();
        assert_eq!(matched, json!(true));
        let non_match = pool
            .call(
                DomainKind::Project,
                "glob_match",
                &json!({"handle": handle, "path": "README.md"}),
                &cancel,
            )
            .unwrap();
        assert_eq!(non_match, json!(false));

        // Cancelled token refuses immediately.
        let cancelled = CancelToken::new();
        cancelled.cancel("test_stop");
        let err = pool
            .call(DomainKind::Project, "version", &json!({}), &cancelled)
            .unwrap_err();
        assert_eq!(err, DomainCliError::Cancelled);

        // Closed pool refuses subsequent calls.
        pool.close();
        let err = pool
            .call(DomainKind::Project, "version", &json!({}), &cancel)
            .unwrap_err();
        assert_eq!(err, DomainCliError::Cancelled);
    }

    #[test]
    fn unlinked_domains_are_not_in_process_and_report_missing_binary() {
        let pool = DomainCliPool::new(HashMap::new(), Vec::new());
        let cancel = CancelToken::new();
        for domain in [DomainKind::Swarm, DomainKind::Node, DomainKind::McpTooling] {
            assert!(!domain.is_in_process(), "{domain:?} is not linked in-process");
            let err = pool
                .call(domain, "version", &json!({}), &cancel)
                .unwrap_err();
            assert!(
                matches!(err, DomainCliError::BinaryNotFound { domain: d, .. } if d == domain),
                "expected BinaryNotFound for {domain:?}, got {err:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn pool_enforces_timeout_and_runs_concurrent_calls_in_parallel() {
        use std::os::unix::fs::PermissionsExt;

        static SEQ: AtomicU64 = AtomicU64::new(100);
        let dir = std::env::temp_dir().join(format!(
            "tofu-domain-cli-timeout-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let fake_cli = dir.join("fake-slow-cli.sh");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"op":"hang"'*)
      sleep 30
      ;;
    *'"op":"sleep_short"'*)
      sleep 0.15
      printf '{"id":%s,"ok":true,"result":{"pid":%s}}\n' "$id" "$$"
      ;;
  esac
done
"#;
        fs::write(&fake_cli, script).unwrap();
        fs::set_permissions(&fake_cli, fs::Permissions::from_mode(0o755)).unwrap();

        let mut bins = HashMap::new();
        bins.insert(DomainKind::Project, fake_cli);
        let pool = DomainCliPool::new(bins, Vec::new());
        let cancel = CancelToken::new();

        // 1. Timeout kills hung worker promptly instead of blocking forever.
        let started = Instant::now();
        let err = pool
            .call_with_timeout(
                DomainKind::Project,
                "hang",
                &json!({}),
                Duration::from_millis(120),
                &cancel,
            )
            .unwrap_err();
        assert!(matches!(err, DomainCliError::Timeout(_)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(2));

        // 2. Two concurrent calls execute on separate pooled workers without serializing.
        let p1 = Arc::clone(&pool);
        let p2 = Arc::clone(&pool);
        let c1 = cancel.clone();
        let c2 = cancel.clone();
        let h1 = std::thread::spawn(move || p1.call(DomainKind::Project, "sleep_short", &json!({}), &c1));
        let h2 = std::thread::spawn(move || p2.call(DomainKind::Project, "sleep_short", &json!({}), &c2));
        let r1 = h1.join().unwrap().unwrap();
        let r2 = h2.join().unwrap().unwrap();
        assert_ne!(r1["pid"], r2["pid"]);

        pool.close();
        let _ = fs::remove_dir_all(&dir);
    }
}
