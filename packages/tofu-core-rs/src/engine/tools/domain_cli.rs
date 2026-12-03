//! Persistent JSON-lines connection pool for compiled pure-Rust domain CLIs.
//!
//! Dispatches domain-specialized tool calls (`project`, `browser`,
//! `channels-router`, `knowledge-studio`, `media-studio`, `paper`, `research`,
//! `orchestration`, `swarm`, `memory`, `scheduler`, `runtime-ops`, `node`,
//! `mcp-and-tooling`, `compaction`, `oauth`, `model-routing`, `tools`) directly
//! to their compiled Rust CLI binaries over persistent `<bin> jsonl` stdio
//! sessions — ZERO in-process Python, ZERO thread-pool capacity caps.
//!
//! Wire protocol (`packages/tofu-*/src/bin/*_cli.rs`):
//! - Request line: `{"id": <u64>, "op": "<operation>", "payload": {...}}\n`
//! - Response line: `{"id": <u64>, "ok": true, "result": ...}\n` or
//!   `{"id": <u64>, "ok": false, "error": "...", "error_type": "..."}\n`

#![forbid(unsafe_code)]

use std::collections::HashMap;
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
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DomainCliError {
    BinaryNotFound { domain: DomainKind, binary: String },
    Spawn(String),
    Io(String),
    Protocol(String),
    Remote { error_type: String, message: String },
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
            Self::Cancelled => write!(f, "domain CLI request cancelled"),
        }
    }
}

impl std::error::Error for DomainCliError {}

struct DomainProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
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
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout),
        })
    }

    fn is_alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn roundtrip(&mut self, id: u64, op: &str, payload: &Value) -> Result<Value, DomainCliError> {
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

        let mut line = String::new();
        let n = self
            .stdout
            .read_line(&mut line)
            .map_err(|err| DomainCliError::Io(format!("read failed: {err}")))?;
        if n == 0 {
            return Err(DomainCliError::Io("unexpected EOF from domain CLI".into()));
        }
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

struct DomainSlot {
    process: Mutex<Option<DomainProcess>>,
}

impl Default for DomainSlot {
    fn default() -> Self {
        Self {
            process: Mutex::new(None),
        }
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
            if explicit.is_file() {
                return Some(explicit.clone());
            }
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

    /// Invoke `op` with `payload` against the persistent worker for `domain`.
    /// Automatically respawns once if the worker died before or during write/read.
    pub fn call(
        &self,
        domain: DomainKind,
        op: &str,
        payload: &Value,
        cancel: &CancelToken,
    ) -> Result<Value, DomainCliError> {
        if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
            return Err(DomainCliError::Cancelled);
        }
        let bin = self
            .resolve_binary(domain)
            .ok_or_else(|| DomainCliError::BinaryNotFound {
                domain,
                binary: domain.binary_name().to_owned(),
            })?;
        let slot = self.slot_for(domain);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);

        let mut proc_guard = slot.process.lock().unwrap_or_else(|e| e.into_inner());
        for attempt in 0..2 {
            if cancel.is_cancelled() || self.closed.load(Ordering::SeqCst) {
                return Err(DomainCliError::Cancelled);
            }
            let needs_spawn = match proc_guard.as_mut() {
                Some(p) => !p.is_alive(),
                None => true,
            };
            if needs_spawn {
                *proc_guard = Some(DomainProcess::spawn(&bin, domain.jsonl_subcommand())?);
            }
            let proc_ref = proc_guard.as_mut().expect("spawned above");
            match proc_ref.roundtrip(id, op, payload) {
                Ok(result) => return Ok(result),
                Err(DomainCliError::Io(msg)) if attempt == 0 => {
                    // Worker crashed or closed pipe: reap and retry once on a fresh worker.
                    *proc_guard = None;
                    let _ = msg;
                    continue;
                }
                Err(err) => {
                    if matches!(err, DomainCliError::Io(_) | DomainCliError::Protocol(_)) {
                        *proc_guard = None;
                    }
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

    /// Terminate and reap all resident domain CLI child processes.
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let slots: Vec<Arc<DomainSlot>> = {
            let mut guard = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, s)| s).collect()
        };
        for slot in slots {
            let mut guard = slot.process.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(mut proc) = guard.take() {
                proc.shutdown();
            }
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
}
