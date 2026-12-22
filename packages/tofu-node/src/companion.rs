//! Daily-driver desktop companion orchestration for `tofu-node`:
//! 1. Local server health probe, managed restart, and log-file opener.
//! 2. Signed Ed25519 self-update check / verify / apply bridge delegating to
//!    the single-authority `tofu update` (`tofu_core_utils::self_update`) verifier.
//! 3. Global Quick-Ask hotkey parser + platform listener with graceful headless
//!    fallback when no display server is present.
//! 4. Quick-Ask, Clipboard-to-Chat, and Screen-Capture-to-Chat bridge into the
//!    active ToFu server API (`/api/v4/conversations` & `/intervene`).

use crate::commands::gui;
use crate::log;
use crate::pairing;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

pub const DEFAULT_SERVER_PORT: u16 = 15000;
pub const DEFAULT_SUPERVISOR_PORT: u16 = 15001;
const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(15);

// ── HTTP transport abstraction (mockable in tests, ureq in production) ───────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpJsonResponse {
    pub status: u16,
    pub body: Value,
}

pub trait CompanionHttp: Send + Sync {
    fn request_json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<HttpJsonResponse, String>;
}

#[derive(Default, Clone)]
pub struct UreqCompanionHttp;

impl CompanionHttp for UreqCompanionHttp {
    fn request_json(
        &self,
        method: &str,
        url: &str,
        headers: &[(&str, String)],
        body: Option<&Value>,
        timeout: Duration,
    ) -> Result<HttpJsonResponse, String> {
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(timeout.min(Duration::from_secs(5)))
            .timeout_read(timeout)
            .build();
        let mut req = agent.request(method, url);
        req = req.set("Accept", "application/json");
        for (name, val) in headers {
            req = req.set(name, val);
        }
        let outcome = if let Some(payload) = body {
            req = req.set("Content-Type", "application/json");
            let encoded = serde_json::to_string(payload)
                .map_err(|err| format!("failed encoding JSON body: {err}"))?;
            req.send_string(&encoded)
        } else {
            req.call()
        };
        let (status, resp) = match outcome {
            Ok(resp) => (resp.status(), resp),
            Err(ureq::Error::Status(status, resp)) => (status, resp),
            Err(ureq::Error::Transport(err)) => {
                return Err(format!("transport error ({url}): {err}"))
            }
        };
        let mut reader = resp.into_reader();
        let mut raw = Vec::new();
        use std::io::Read as _;
        reader
            .by_ref()
            .take((MAX_HTTP_RESPONSE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|err| format!("failed reading response from {url}: {err}"))?;
        let parsed = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            let text = String::from_utf8_lossy(&raw).trim().to_owned();
            if text.is_empty() {
                Value::Null
            } else {
                json!({"raw": text})
            }
        });
        Ok(HttpJsonResponse {
            status,
            body: parsed,
        })
    }
}

// ── 1. Local Server Health / Restart / Open-Logs ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalServerConfig {
    pub server_url: String,
    pub supervisor_host: String,
    pub supervisor_port: u16,
    pub project_root: Option<PathBuf>,
    pub logs_dir: Option<PathBuf>,
}

impl LocalServerConfig {
    pub fn from_env(explicit_local_url: Option<&str>) -> Self {
        let server_url = explicit_local_url
            .and_then(|u| pairing::http_base(u).ok())
            .or_else(|| {
                std::env::var("TOFU_API_URL")
                    .ok()
                    .and_then(|u| pairing::http_base(&u).ok())
            })
            .unwrap_or_else(|| {
                let port = std::env::var("PORT")
                    .ok()
                    .and_then(|p| p.trim().parse::<u16>().ok())
                    .filter(|&p| p > 0)
                    .unwrap_or(DEFAULT_SERVER_PORT);
                format!("http://127.0.0.1:{port}")
            });
        let supervisor_host = std::env::var("TOFU_SUPERVISOR_HOST")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let supervisor_port = std::env::var("TOFU_SUPERVISOR_PORT")
            .ok()
            .and_then(|p| p.trim().parse::<u16>().ok())
            .filter(|&p| p > 0)
            .unwrap_or(DEFAULT_SUPERVISOR_PORT);
        let project_root = std::env::var("TOFU_PROJECT_PATH")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        let logs_dir = std::env::var("TOFU_LOGS_DIR")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| project_root.as_ref().map(|p| p.join("logs")));
        Self {
            server_url,
            supervisor_host,
            supervisor_port,
            project_root,
            logs_dir,
        }
    }

    pub fn supervisor_base_url(&self) -> String {
        format!("http://{}:{}", self.supervisor_host, self.supervisor_port)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerHealthState {
    Running,
    Starting,
    Degraded,
    Stopped,
}

impl ServerHealthState {
    pub fn as_str(&self) -> &'static str {
        match self {
            ServerHealthState::Running => "running",
            ServerHealthState::Starting => "starting",
            ServerHealthState::Degraded => "degraded",
            ServerHealthState::Stopped => "stopped",
        }
    }

    pub fn display_label(&self, is_zh: bool) -> &'static str {
        match (self, is_zh) {
            (ServerHealthState::Running, false) => "Running",
            (ServerHealthState::Running, true) => "运行中",
            (ServerHealthState::Starting, false) => "Starting…",
            (ServerHealthState::Starting, true) => "正在启动…",
            (ServerHealthState::Degraded, false) => "Degraded",
            (ServerHealthState::Degraded, true) => "状态异常",
            (ServerHealthState::Stopped, false) => "Stopped",
            (ServerHealthState::Stopped, true) => "已停止",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerHealthReport {
    pub state: ServerHealthState,
    pub server_url: String,
    pub ready: bool,
    pub manager_reachable: bool,
    pub version: Option<String>,
    pub pid: Option<u64>,
    pub detail: String,
}

impl ServerHealthReport {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state.as_str(),
            "serverUrl": self.server_url,
            "ready": self.ready,
            "managerReachable": self.manager_reachable,
            "version": self.version,
            "pid": self.pid,
            "detail": self.detail,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerActionReport {
    pub ok: bool,
    pub action: String,
    pub via: String,
    pub detail: String,
}

impl ServerActionReport {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "action": self.action,
            "via": self.via,
            "detail": self.detail,
        })
    }
}

pub struct LocalServerController<H: CompanionHttp = UreqCompanionHttp> {
    config: LocalServerConfig,
    http: H,
}

impl LocalServerController<UreqCompanionHttp> {
    pub fn new(config: LocalServerConfig) -> Self {
        Self {
            config,
            http: UreqCompanionHttp,
        }
    }
}

impl<H: CompanionHttp> LocalServerController<H> {
    pub fn with_http(config: LocalServerConfig, http: H) -> Self {
        Self { config, http }
    }

    pub fn config(&self) -> &LocalServerConfig {
        &self.config
    }

    /// Probe the local ToFu server and optional lifecycle manager for health.
    pub fn probe_health(&self) -> ServerHealthReport {
        let base = self.config.server_url.trim_end_matches('/');
        let health_url = format!("{base}/api/health");
        let server_resp =
            self.http
                .request_json("GET", &health_url, &[], None, Duration::from_secs(3));

        let mgr_url = format!("{}/status?probe=1", self.config.supervisor_base_url());
        let mgr_resp = self
            .http
            .request_json("GET", &mgr_url, &[], None, Duration::from_secs(3));
        let (manager_reachable, mgr_running, mgr_ready, mgr_pid, mgr_err) = match mgr_resp {
            Ok(resp) if resp.status == 200 => (
                true,
                resp.body
                    .get("running")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                resp.body
                    .get("ready")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                resp.body.get("pid").and_then(Value::as_u64),
                resp.body
                    .get("lastError")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
            ),
            _ => (false, false, false, None, None),
        };

        match server_resp {
            Ok(resp) if resp.status == 200 => {
                let version = resp
                    .body
                    .get("version")
                    .or_else(|| resp.body.pointer("/data/version"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let ok_flag = resp
                    .body
                    .get("ok")
                    .or_else(|| resp.body.get("status"))
                    .map(|v| v == &Value::Bool(true) || v.as_str() == Some("ok"))
                    .unwrap_or(true);
                ServerHealthReport {
                    state: if ok_flag {
                        ServerHealthState::Running
                    } else {
                        ServerHealthState::Degraded
                    },
                    server_url: self.config.server_url.clone(),
                    ready: ok_flag,
                    manager_reachable,
                    version,
                    pid: mgr_pid,
                    detail: if ok_flag {
                        "Local server healthy".into()
                    } else {
                        "Local server reported degraded health".into()
                    },
                }
            }
            Ok(resp) => ServerHealthReport {
                state: ServerHealthState::Degraded,
                server_url: self.config.server_url.clone(),
                ready: false,
                manager_reachable,
                version: None,
                pid: mgr_pid,
                detail: format!("Local server responded with HTTP {}", resp.status),
            },
            Err(err) => {
                if mgr_running && !mgr_ready {
                    ServerHealthReport {
                        state: ServerHealthState::Starting,
                        server_url: self.config.server_url.clone(),
                        ready: false,
                        manager_reachable,
                        version: None,
                        pid: mgr_pid,
                        detail: mgr_err.unwrap_or_else(|| "Server is starting up".into()),
                    }
                } else {
                    ServerHealthReport {
                        state: ServerHealthState::Stopped,
                        server_url: self.config.server_url.clone(),
                        ready: false,
                        manager_reachable,
                        version: None,
                        pid: mgr_pid,
                        detail: mgr_err.unwrap_or(err),
                    }
                }
            }
        }
    }

    /// Ask the lifecycle manager to restart the local server cleanly.
    pub fn restart_server(&self) -> Result<ServerActionReport, String> {
        let mut body = serde_json::Map::new();
        body.insert("source".into(), json!("desktop-companion"));
        if let Some(ref root) = self.config.project_root {
            body.insert(
                "projectPath".into(),
                json!(root.to_string_lossy().into_owned()),
            );
        }
        let restart_url = format!("{}/restart", self.config.supervisor_base_url());
        let resp = self.http.request_json(
            "POST",
            &restart_url,
            &[],
            Some(&Value::Object(body)),
            Duration::from_secs(30),
        )?;
        let ok = resp.status == 200 && resp.body.get("ok") == Some(&Value::Bool(true));
        if ok {
            Ok(ServerActionReport {
                ok: true,
                action: "restart".into(),
                via: "supervisor".into(),
                detail: resp
                    .body
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Local server restarted cleanly")
                    .to_owned(),
            })
        } else {
            let msg = resp
                .body
                .get("message")
                .or_else(|| resp.body.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("supervisor refused restart");
            Err(format!("restart failed (HTTP {}): {msg}", resp.status))
        }
    }

    /// Resolve the best existing log file or logs directory for the local server,
    /// rejecting symlinks that escape the logs root.
    pub fn resolve_log_target(&self) -> Result<PathBuf, String> {
        let logs_dir = self
            .config
            .logs_dir
            .clone()
            .or_else(|| self.config.project_root.as_ref().map(|p| p.join("logs")))
            .ok_or_else(|| {
                "logs directory is unknown (set TOFU_LOGS_DIR or TOFU_PROJECT_PATH)".to_owned()
            })?;
        let canonical_dir = fs::canonicalize(&logs_dir)
            .map_err(|err| format!("logs directory {} unavailable: {err}", logs_dir.display()))?;
        if !canonical_dir.is_dir() {
            return Err(format!("{} is not a directory", canonical_dir.display()));
        }
        for candidate_name in ["server-manager.log", "desktop.log", "server.log"] {
            let cand = canonical_dir.join(candidate_name);
            if cand.exists() {
                let canon_file = fs::canonicalize(&cand).map_err(|err| {
                    format!("failed resolving log file {}: {err}", cand.display())
                })?;
                if !canon_file.starts_with(&canonical_dir) {
                    return Err(format!(
                        "refusing to open escaping log symlink {}",
                        cand.display()
                    ));
                }
                if canon_file.is_file() {
                    return Ok(canon_file);
                }
            }
        }
        Ok(canonical_dir)
    }

    /// Resolve and open the active log file/directory using `opener`.
    pub fn open_logs_with<F>(&self, opener: F) -> Result<PathBuf, String>
    where
        F: FnOnce(&Path) -> Result<(), String>,
    {
        let target = self.resolve_log_target()?;
        opener(&target)?;
        Ok(target)
    }
}

/// Open a local filesystem path with the OS default file/log viewer.
pub fn open_path_in_os(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                operation: *const u16,
                file: *const u16,
                parameters: *const u16,
                directory: *const u16,
                show_cmd: i32,
            ) -> isize;
        }
        const SW_SHOWNORMAL: i32 = 1;
        let op_w: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
        let target_w: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: NUL-terminated UTF-16 strings alive across the Win32 call.
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op_w.as_ptr(),
                target_w.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        if rc > 32 {
            Ok(())
        } else {
            Err(format!(
                "ShellExecuteW failed opening {} (code {rc})",
                path.display()
            ))
        }
    }
    #[cfg(not(windows))]
    {
        let target = path.to_string_lossy().into_owned();
        let mut cmd = if cfg!(target_os = "macos") {
            let mut c = Command::new("open");
            c.arg(&target);
            c
        } else {
            let mut c = Command::new("xdg-open");
            c.arg(&target);
            c
        };
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|err| format!("failed opening {}: {err}", path.display()))
    }
}

// ── 2. Signed Ed25519 Self-Update Check / Verify / Apply Bridge ──────────────

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompanionUpdateRequest {
    pub project: Option<PathBuf>,
    pub channel: Option<String>,
    pub version: Option<String>,
    pub manifest_url: Option<String>,
    pub pubkey: Option<PathBuf>,
    pub stage_only: bool,
    pub force: bool,
    pub no_restart: bool,
    pub allow_unsigned: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionUpdateCheck {
    pub current_version: String,
    pub latest_version: String,
    pub tag: String,
    pub channel: String,
    pub update_available: bool,
    pub strategy: String,
    pub requires_restart: bool,
    pub signature_verified: bool,
    pub verified_key_id: Option<String>,
    pub summary: String,
}

impl CompanionUpdateCheck {
    pub fn to_json(&self) -> Value {
        json!({
            "currentVersion": self.current_version,
            "latestVersion": self.latest_version,
            "tag": self.tag,
            "channel": self.channel,
            "updateAvailable": self.update_available,
            "strategy": self.strategy,
            "requiresRestart": self.requires_restart,
            "signatureVerified": self.signature_verified,
            "verifiedKeyId": self.verified_key_id,
            "summary": self.summary,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionUpdateApply {
    pub changed: bool,
    pub staged_only: bool,
    pub strategy: String,
    pub requires_restart: bool,
    pub to_version: Option<String>,
    pub summary: String,
}

impl CompanionUpdateApply {
    pub fn to_json(&self) -> Value {
        json!({
            "changed": self.changed,
            "stagedOnly": self.staged_only,
            "strategy": self.strategy,
            "requiresRestart": self.requires_restart,
            "toVersion": self.to_version,
            "summary": self.summary,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateCommandOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

/// Abstract runner invoking the single-authority `tofu update` Ed25519 verifier.
pub trait UpdateRunner: Send + Sync {
    fn run_tofu_update(&self, args: &[String]) -> Result<UpdateCommandOutput, String>;
}

/// Production runner discovering the sibling/PATH `tofu` CLI binary.
#[derive(Clone, Default)]
pub struct TofuCliUpdateRunner {
    explicit_tofu_bin: Option<PathBuf>,
}

impl TofuCliUpdateRunner {
    pub fn new(explicit_tofu_bin: Option<PathBuf>) -> Self {
        Self { explicit_tofu_bin }
    }

    pub fn resolve_tofu_binary(&self) -> Result<PathBuf, String> {
        if let Some(ref p) = self.explicit_tofu_bin {
            if p.is_file() {
                return Ok(p.clone());
            }
            return Err(format!("configured tofu binary not found: {}", p.display()));
        }
        let exe_name = if cfg!(windows) { "tofu.exe" } else { "tofu" };
        if let Ok(cur) = std::env::current_exe() {
            if let Some(dir) = cur.parent() {
                let sibling = dir.join(exe_name);
                if sibling.is_file() {
                    return Ok(sibling);
                }
            }
        }
        if let Ok(project) = std::env::var("TOFU_PROJECT_PATH") {
            let root = PathBuf::from(project.trim());
            for rel in ["current/bin", "bin", "target/release", "target/debug"] {
                let cand = root.join(rel).join(exe_name);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
        if let Some(path_env) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path_env) {
                let cand = dir.join(exe_name);
                if cand.is_file() {
                    return Ok(cand);
                }
            }
        }
        Err("could not locate the `tofu` CLI binary for Ed25519 self-update verification".into())
    }
}

impl UpdateRunner for TofuCliUpdateRunner {
    fn run_tofu_update(&self, args: &[String]) -> Result<UpdateCommandOutput, String> {
        let bin = self.resolve_tofu_binary()?;
        let mut cmd = Command::new(&bin);
        cmd.arg("update").args(args).stdin(Stdio::null());
        let out = crate::util::run_bounded_output_with_timeout(
            cmd,
            None,
            crate::contract::limit("stream_bytes_floor"),
        )
        .map_err(|err| format!("failed spawning {} update: {err}", bin.display()))?;
        Ok(UpdateCommandOutput {
            exit_code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

pub struct CompanionUpdateService<R: UpdateRunner = TofuCliUpdateRunner> {
    runner: R,
}

impl CompanionUpdateService<TofuCliUpdateRunner> {
    pub fn new() -> Self {
        Self {
            runner: TofuCliUpdateRunner::default(),
        }
    }
}

impl Default for CompanionUpdateService<TofuCliUpdateRunner> {
    fn default() -> Self {
        Self::new()
    }
}

impl<R: UpdateRunner> CompanionUpdateService<R> {
    pub fn with_runner(runner: R) -> Self {
        Self { runner }
    }

    fn build_common_args(action: &str, opts: &CompanionUpdateRequest) -> Vec<String> {
        let mut args = vec![action.to_owned(), "--json".to_owned()];
        if let Some(ref project) = opts.project {
            args.push("--project".into());
            args.push(project.to_string_lossy().into_owned());
        }
        if let Some(ref ch) = opts.channel {
            args.push("--channel".into());
            args.push(ch.clone());
        }
        if let Some(ref ver) = opts.version {
            args.push("--version".into());
            args.push(ver.clone());
        }
        if let Some(ref url) = opts.manifest_url {
            args.push("--manifest-url".into());
            args.push(url.clone());
        }
        if let Some(ref pk) = opts.pubkey {
            args.push("--pubkey".into());
            args.push(pk.to_string_lossy().into_owned());
        }
        if opts.force {
            args.push("--force".into());
        }
        if opts.no_restart {
            args.push("--no-restart".into());
        }
        if opts.allow_unsigned {
            args.push("--allow-unsigned".into());
        }
        args
    }

    /// Check for updates using Ed25519 manifest signature verification (fail-closed).
    pub fn check(&self, opts: &CompanionUpdateRequest) -> Result<CompanionUpdateCheck, String> {
        let args = Self::build_common_args("check", opts);
        let out = self.runner.run_tofu_update(&args)?;
        let parsed: Value = serde_json::from_str(out.stdout.trim()).map_err(|err| {
            let detail = out.stderr.trim();
            if detail.is_empty() {
                format!("invalid update check JSON (exit {}): {err}", out.exit_code)
            } else {
                format!("update check failed (exit {}): {detail}", out.exit_code)
            }
        })?;
        if out.exit_code != 0 || parsed.get("ok") != Some(&Value::Bool(true)) {
            let msg = parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("signed update check failed");
            return Err(msg.to_owned());
        }
        let signature_verified = parsed
            .get("signatureVerified")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !signature_verified && !opts.allow_unsigned {
            return Err(
                "refusing unverified update manifest: Ed25519 signature was not verified".into(),
            );
        }
        Ok(CompanionUpdateCheck {
            current_version: parsed["currentVersion"].as_str().unwrap_or("").to_owned(),
            latest_version: parsed["latestVersion"].as_str().unwrap_or("").to_owned(),
            tag: parsed["tag"].as_str().unwrap_or("").to_owned(),
            channel: parsed["channel"].as_str().unwrap_or("stable").to_owned(),
            update_available: parsed["updateAvailable"].as_bool().unwrap_or(false),
            strategy: parsed["strategy"].as_str().unwrap_or("unknown").to_owned(),
            requires_restart: parsed["requiresRestart"].as_bool().unwrap_or(false),
            signature_verified,
            verified_key_id: parsed["verifiedKeyId"].as_str().map(str::to_owned),
            summary: parsed["summary"].as_str().unwrap_or("").to_owned(),
        })
    }

    /// Verify a local release manifest against its detached Ed25519 signature.
    pub fn verify(
        &self,
        manifest: &Path,
        signature: &Path,
        pubkey: Option<&Path>,
    ) -> Result<String, String> {
        let mut args = vec![
            "verify".to_owned(),
            "--manifest".to_owned(),
            manifest.to_string_lossy().into_owned(),
            "--signature".to_owned(),
            signature.to_string_lossy().into_owned(),
        ];
        if let Some(pk) = pubkey {
            args.push("--pubkey".to_owned());
            args.push(pk.to_string_lossy().into_owned());
        }
        let out = self.runner.run_tofu_update(&args)?;
        if out.exit_code != 0 {
            let msg = out.stderr.trim();
            return Err(if msg.is_empty() {
                out.stdout.trim().to_owned()
            } else {
                msg.to_owned()
            });
        }
        Ok(out.stdout.trim().to_owned())
    }

    /// Verify, download, stage, and apply (or stage-only) an Ed25519-signed release.
    pub fn apply(&self, opts: &CompanionUpdateRequest) -> Result<CompanionUpdateApply, String> {
        let action = if opts.stage_only { "stage" } else { "apply" };
        let args = Self::build_common_args(action, opts);
        let out = self.runner.run_tofu_update(&args)?;
        let parsed: Value = serde_json::from_str(out.stdout.trim()).map_err(|err| {
            let detail = out.stderr.trim();
            if detail.is_empty() {
                format!(
                    "invalid update {action} JSON (exit {}): {err}",
                    out.exit_code
                )
            } else {
                format!("update {action} failed (exit {}): {detail}", out.exit_code)
            }
        })?;
        if out.exit_code != 0 || parsed.get("ok") != Some(&Value::Bool(true)) {
            let msg = parsed
                .get("error")
                .and_then(Value::as_str)
                .unwrap_or("signed update apply failed");
            return Err(msg.to_owned());
        }
        Ok(CompanionUpdateApply {
            changed: parsed["changed"].as_bool().unwrap_or(false),
            staged_only: parsed["stagedOnly"].as_bool().unwrap_or(opts.stage_only),
            strategy: parsed["strategy"].as_str().unwrap_or("unknown").to_owned(),
            requires_restart: parsed["requiresRestart"].as_bool().unwrap_or(false),
            to_version: parsed["toVersion"]
                .as_str()
                .or_else(|| parsed["activeVersion"].as_str())
                .map(str::to_owned),
            summary: parsed["summary"].as_str().unwrap_or("").to_owned(),
        })
    }
}

// ── 3. Global Quick-Ask Hotkey (with clean headless fallback) ────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    pub key: String,
}

impl HotkeySpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("hotkey specification must not be empty".into());
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut meta = false;
        let mut key: Option<String> = None;

        for token in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "option" | "opt" => alt = true,
                "shift" => shift = true,
                "cmd" | "command" | "meta" | "super" | "win" => meta = true,
                other => {
                    if key.is_some() {
                        return Err(format!("hotkey {trimmed:?} specifies more than one key"));
                    }
                    let canonical_key = match other {
                        "space" | "spacebar" => "Space".to_owned(),
                        "enter" | "return" => "Return".to_owned(),
                        "tab" => "Tab".to_owned(),
                        "esc" | "escape" => "Escape".to_owned(),
                        k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => {
                            k.to_ascii_uppercase()
                        }
                        k if k.starts_with('f')
                            && k[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) =>
                        {
                            k.to_ascii_uppercase()
                        }
                        _ => return Err(format!("unsupported hotkey key token {token:?}")),
                    };
                    key = Some(canonical_key);
                }
            }
        }
        if !(ctrl || alt || shift || meta) {
            return Err(format!(
                "hotkey {trimmed:?} must include at least one modifier (Ctrl, Alt, Shift, or Cmd/Super)"
            ));
        }
        let Some(key) = key else {
            return Err(format!("hotkey {trimmed:?} is missing a trigger key"));
        };
        Ok(Self {
            ctrl,
            alt,
            shift,
            meta,
            key,
        })
    }

    pub fn display(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl");
        }
        if self.alt {
            parts.push("Alt");
        }
        if self.shift {
            parts.push("Shift");
        }
        if self.meta {
            parts.push(if cfg!(target_os = "macos") {
                "Cmd"
            } else {
                "Super"
            });
        }
        parts.push(&self.key);
        parts.join("+")
    }
}

pub fn default_quick_ask_hotkey() -> HotkeySpec {
    if let Ok(raw) = std::env::var("TOFU_QUICK_ASK_HOTKEY") {
        if let Ok(spec) = HotkeySpec::parse(&raw) {
            return spec;
        }
    }
    let default_str = if cfg!(target_os = "macos") {
        "Cmd+Shift+Space"
    } else {
        "Ctrl+Shift+Space"
    };
    HotkeySpec::parse(default_str).expect("built-in default hotkey is valid")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HotkeyStatus {
    Active { hotkey: String, backend: String },
    HeadlessFallback { hotkey: String, reason: String },
}

impl HotkeyStatus {
    pub fn to_json(&self) -> Value {
        match self {
            HotkeyStatus::Active { hotkey, backend } => json!({
                "active": true,
                "hotkey": hotkey,
                "backend": backend,
                "headlessFallback": false,
            }),
            HotkeyStatus::HeadlessFallback { hotkey, reason } => json!({
                "active": false,
                "hotkey": hotkey,
                "headlessFallback": true,
                "reason": reason,
            }),
        }
    }
}

/// Active global hotkey listener guard (stops cleanly on drop).
pub struct GlobalHotkeyGuard {
    status: HotkeyStatus,
    stop: Arc<AtomicBool>,
}

impl GlobalHotkeyGuard {
    pub fn status(&self) -> &HotkeyStatus {
        &self.status
    }
}

impl Drop for GlobalHotkeyGuard {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// Register the global Quick-Ask hotkey where a graphical session supports it,
/// falling back gracefully without error in headless/Wayland-only sessions.
pub fn start_global_hotkey_listener(
    spec: HotkeySpec,
    on_trigger: Arc<dyn Fn() + Send + Sync>,
) -> GlobalHotkeyGuard {
    let stop = Arc::new(AtomicBool::new(false));
    #[cfg(target_os = "linux")]
    {
        start_x11_hotkey_listener(spec, on_trigger, stop)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = on_trigger;
        GlobalHotkeyGuard {
            status: HotkeyStatus::HeadlessFallback {
                hotkey: spec.display(),
                reason: "global hotkey listener uses tray/CLI trigger on this platform".into(),
            },
            stop,
        }
    }
}

#[cfg(target_os = "linux")]
fn keysym_for_hotkey_key(key: &str) -> Option<u32> {
    match key {
        "Space" => Some(0x0020),
        "Return" => Some(0xff0d),
        "Tab" => Some(0xff09),
        "Escape" => Some(0xff1b),
        k if k.len() == 1 => {
            let ch = k.chars().next()?.to_ascii_lowercase();
            Some(ch as u32)
        }
        k if k.starts_with('F') => {
            let n: u32 = k[1..].parse().ok()?;
            (1..=24).contains(&n).then_some(0xffbd + n)
        }
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn start_x11_hotkey_listener(
    spec: HotkeySpec,
    on_trigger: Arc<dyn Fn() + Send + Sync>,
    stop: Arc<AtomicBool>,
) -> GlobalHotkeyGuard {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt as _, GrabMode, ModMask};
    use x11rb::protocol::Event;

    let display = match std::env::var("DISPLAY") {
        Ok(d) if !d.trim().is_empty() => d,
        _ => {
            return GlobalHotkeyGuard {
                status: HotkeyStatus::HeadlessFallback {
                    hotkey: spec.display(),
                    reason: "headless session (DISPLAY is unset); trigger Quick Ask from tray or `tofu companion quick-ask`".into(),
                },
                stop,
            };
        }
    };
    let Some(keysym) = keysym_for_hotkey_key(&spec.key) else {
        return GlobalHotkeyGuard {
            status: HotkeyStatus::HeadlessFallback {
                hotkey: spec.display(),
                reason: format!("no X11 keysym mapping for key {}", spec.key),
            },
            stop,
        };
    };
    let Ok((conn, screen_num)) = x11rb::connect(Some(&display)) else {
        return GlobalHotkeyGuard {
            status: HotkeyStatus::HeadlessFallback {
                hotkey: spec.display(),
                reason: format!("cannot connect to X11 display {display}; using tray/CLI fallback"),
            },
            stop,
        };
    };
    let setup = conn.setup();
    let root = setup.roots[screen_num].root;
    let min_kc = setup.min_keycode;
    let max_kc = setup.max_keycode;
    let Some(mapping) = conn
        .get_keyboard_mapping(min_kc, max_kc.saturating_sub(min_kc).saturating_add(1))
        .ok()
        .and_then(|cookie| cookie.reply().ok())
    else {
        return GlobalHotkeyGuard {
            status: HotkeyStatus::HeadlessFallback {
                hotkey: spec.display(),
                reason: "could not read X11 keyboard mapping".into(),
            },
            stop,
        };
    };
    let per = usize::from(mapping.keysyms_per_keycode.max(1));
    let keycode = (min_kc..=max_kc).find(|&kc| {
        let start = usize::from(kc - min_kc) * per;
        mapping
            .keysyms
            .get(start..start + per)
            .is_some_and(|row| row.contains(&keysym))
    });
    let Some(keycode) = keycode else {
        return GlobalHotkeyGuard {
            status: HotkeyStatus::HeadlessFallback {
                hotkey: spec.display(),
                reason: format!("X11 keycode for {} not found in active keymap", spec.key),
            },
            stop,
        };
    };

    let mut base_mask: u16 = 0;
    if spec.shift {
        base_mask |= u16::from(ModMask::SHIFT);
    }
    if spec.ctrl {
        base_mask |= u16::from(ModMask::CONTROL);
    }
    if spec.alt {
        base_mask |= u16::from(ModMask::M1);
    }
    if spec.meta {
        base_mask |= u16::from(ModMask::M4);
    }
    // Grab across CapsLock (LOCK) and NumLock (M2) permutations so the hotkey
    // fires reliably regardless of lock-key state.
    let lock_variants = [
        0u16,
        u16::from(ModMask::LOCK),
        u16::from(ModMask::M2),
        u16::from(ModMask::LOCK) | u16::from(ModMask::M2),
    ];
    for extra in lock_variants {
        let mods = ModMask::from(base_mask | extra);
        if conn
            .grab_key(false, root, mods, keycode, GrabMode::ASYNC, GrabMode::ASYNC)
            .is_err()
        {
            return GlobalHotkeyGuard {
                status: HotkeyStatus::HeadlessFallback {
                    hotkey: spec.display(),
                    reason: "X11 GrabKey refused (shortcut may already be claimed)".into(),
                },
                stop,
            };
        }
    }
    let _ = conn.flush();

    let stop_thread = Arc::clone(&stop);
    let hotkey_display = spec.display();
    let _ = std::thread::Builder::new()
        .name("tofu-companion-hotkey".into())
        .spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match conn.poll_for_event() {
                    Ok(Some(Event::KeyPress(ev))) if ev.detail == keycode => {
                        on_trigger();
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => std::thread::sleep(Duration::from_millis(50)),
                    Err(err) => {
                        log::warn(&format!("X11 hotkey listener stopped: {err}"));
                        break;
                    }
                }
            }
            for extra in lock_variants {
                let mods = ModMask::from(base_mask | extra);
                let _ = conn.ungrab_key(keycode, root, mods);
            }
            let _ = conn.flush();
        });

    GlobalHotkeyGuard {
        status: HotkeyStatus::Active {
            hotkey: hotkey_display,
            backend: "x11".into(),
        },
        stop,
    }
}

// ── 4. Quick-Ask & Clipboard / Screen Capture-to-Chat Bridge ─────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenCapture {
    pub width: u32,
    pub height: u32,
    pub format: String,
    pub base64: String,
    pub size_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureError {
    HeadlessUnavailable(String),
    Empty(String),
    Failed(String),
}

impl std::fmt::Display for CaptureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CaptureError::HeadlessUnavailable(m)
            | CaptureError::Empty(m)
            | CaptureError::Failed(m) => f.write_str(m),
        }
    }
}

pub trait CaptureProvider: Send + Sync {
    fn read_clipboard(&self) -> Result<String, CaptureError>;
    fn capture_screen(&self, max_dimension: Option<u32>) -> Result<ScreenCapture, CaptureError>;
}

#[derive(Default, Clone)]
pub struct SystemCaptureProvider;

impl CaptureProvider for SystemCaptureProvider {
    fn read_clipboard(&self) -> Result<String, CaptureError> {
        let val = gui::clipboard(&json!({"action": "read"}));
        if let Some(err) = val.get("error").and_then(Value::as_str) {
            if err.contains("gui_unavailable")
                || err.contains("DISPLAY")
                || err.contains("clipboard")
            {
                return Err(CaptureError::HeadlessUnavailable(err.to_owned()));
            }
            return Err(CaptureError::Failed(err.to_owned()));
        }
        let text = val
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_owned();
        if text.is_empty() {
            return Err(CaptureError::Empty(
                "Clipboard is empty — copy text first or pass an explicit prompt".into(),
            ));
        }
        Ok(text)
    }

    fn capture_screen(&self, max_dimension: Option<u32>) -> Result<ScreenCapture, CaptureError> {
        let mut params = serde_json::Map::new();
        if let Some(dim) = max_dimension {
            params.insert("maxDimension".into(), json!(dim));
        }
        let val = gui::screenshot(&Value::Object(params));
        if let Some(err) = val.get("error").and_then(Value::as_str) {
            if err.contains("gui_unavailable") || err.contains("DISPLAY") {
                return Err(CaptureError::HeadlessUnavailable(err.to_owned()));
            }
            return Err(CaptureError::Failed(err.to_owned()));
        }
        let base64 = val
            .get("base64")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if base64.is_empty() {
            return Err(CaptureError::Empty(
                "Screen capture produced an empty image".into(),
            ));
        }
        Ok(ScreenCapture {
            width: val["width"].as_u64().unwrap_or(0) as u32,
            height: val["height"].as_u64().unwrap_or(0) as u32,
            format: val["format"].as_str().unwrap_or("jpeg").to_owned(),
            size_bytes: val["size_bytes"].as_u64().unwrap_or(0) as usize,
            base64,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickAskError {
    EmptyPrompt,
    HeadlessFallback {
        source: &'static str,
        detail: String,
    },
    Unauthorized(String),
    ServerError {
        status: u16,
        detail: String,
    },
    Transport(String),
}

impl std::fmt::Display for QuickAskError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QuickAskError::EmptyPrompt => f.write_str("prompt must not be empty"),
            QuickAskError::HeadlessFallback { source, detail } => write!(
                f,
                "{source} capture unavailable in headless session ({detail}); use `tofu companion quick-ask <PROMPT>` instead"
            ),
            QuickAskError::Unauthorized(detail) => {
                write!(f, "ToFu server rejected credentials: {detail}")
            }
            QuickAskError::ServerError { status, detail } => {
                write!(f, "ToFu server returned HTTP {status}: {detail}")
            }
            QuickAskError::Transport(detail) => write!(f, "cannot reach ToFu server: {detail}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAskResult {
    pub mode: String,
    pub conversation_id: String,
    pub chat_url: String,
    pub started: bool,
    pub attachment_attached: bool,
}

impl QuickAskResult {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": true,
            "mode": self.mode,
            "conversationId": self.conversation_id,
            "chatUrl": self.chat_url,
            "started": self.started,
            "attachmentAttached": self.attachment_attached,
        })
    }
}

pub struct QuickAskBridge<
    H: CompanionHttp = UreqCompanionHttp,
    C: CaptureProvider = SystemCaptureProvider,
> {
    server_url: String,
    bearer_token: Option<String>,
    http: H,
    capture: C,
}

impl QuickAskBridge<UreqCompanionHttp, SystemCaptureProvider> {
    pub fn from_env(explicit_server_url: Option<&str>, explicit_token: Option<&str>) -> Self {
        let cfg = LocalServerConfig::from_env(explicit_server_url);
        let token = explicit_token
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                std::env::var("TOFU_API_TOKEN")
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| read_local_first_run_token(cfg.project_root.as_deref()));
        Self {
            server_url: cfg.server_url,
            bearer_token: token,
            http: UreqCompanionHttp,
            capture: SystemCaptureProvider,
        }
    }
}

impl<H: CompanionHttp, C: CaptureProvider> QuickAskBridge<H, C> {
    pub fn with_ports(
        server_url: impl Into<String>,
        bearer_token: Option<String>,
        http: H,
        capture: C,
    ) -> Self {
        Self {
            server_url: server_url.into(),
            bearer_token,
            http,
            capture,
        }
    }

    pub fn server_url(&self) -> &str {
        &self.server_url
    }

    fn auth_headers(&self) -> Vec<(&'static str, String)> {
        match &self.bearer_token {
            Some(tok) if !tok.is_empty() => {
                vec![("Authorization", format!("Bearer {tok}"))]
            }
            _ => Vec::new(),
        }
    }

    fn send_message_to_chat(
        &self,
        mode: &str,
        title_hint: &str,
        message: &str,
        conv_id: Option<&str>,
        attachment_attached: bool,
    ) -> Result<QuickAskResult, QuickAskError> {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(QuickAskError::EmptyPrompt);
        }
        let base = self.server_url.trim_end_matches('/');
        let headers = self.auth_headers();

        let (url, body) = match conv_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(existing) => (
                format!("{base}/api/v4/conversations/{existing}/intervene"),
                json!({
                    "action": "follow_up",
                    "message": trimmed,
                }),
            ),
            None => {
                let title: String = title_hint.chars().take(72).collect();
                (
                    format!("{base}/api/v4/conversations"),
                    json!({
                        "title": title,
                        "message": trimmed,
                        "start": true,
                    }),
                )
            }
        };

        let resp = self
            .http
            .request_json("POST", &url, &headers, Some(&body), DEFAULT_HTTP_TIMEOUT)
            .map_err(QuickAskError::Transport)?;

        if resp.status == 401 || resp.status == 403 {
            let detail = extract_problem_detail(&resp.body, "unauthorized");
            return Err(QuickAskError::Unauthorized(detail));
        }
        if !(200..300).contains(&resp.status) {
            let detail = extract_problem_detail(&resp.body, "request failed");
            return Err(QuickAskError::ServerError {
                status: resp.status,
                detail,
            });
        }
        let data = resp.body.get("data").unwrap_or(&resp.body);
        let resolved_conv_id = conv_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                data.get("convId")
                    .or_else(|| data.get("conversationId"))
                    .or_else(|| data.get("id"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_default();
        let chat_url = if resolved_conv_id.is_empty() {
            base.to_owned()
        } else {
            format!("{base}/?conv={resolved_conv_id}")
        };
        Ok(QuickAskResult {
            mode: mode.to_owned(),
            conversation_id: resolved_conv_id,
            chat_url,
            started: true,
            attachment_attached,
        })
    }

    /// Send a direct Quick-Ask prompt into the active ToFu server API.
    pub fn ask_prompt(
        &self,
        prompt: &str,
        conv_id: Option<&str>,
    ) -> Result<QuickAskResult, QuickAskError> {
        let trimmed = prompt.trim();
        let title_hint = format!("Quick Ask: {trimmed}");
        self.send_message_to_chat("quick_ask", &title_hint, trimmed, conv_id, false)
    }

    /// Read the OS clipboard and bridge it into a ToFu conversation (failing
    /// cleanly with [`QuickAskError::HeadlessFallback`] when headless).
    pub fn clipboard_to_chat(
        &self,
        instruction: Option<&str>,
        conv_id: Option<&str>,
    ) -> Result<QuickAskResult, QuickAskError> {
        let clip = self.capture.read_clipboard().map_err(|err| match err {
            CaptureError::HeadlessUnavailable(detail) => QuickAskError::HeadlessFallback {
                source: "clipboard",
                detail,
            },
            CaptureError::Empty(_) => QuickAskError::EmptyPrompt,
            CaptureError::Failed(detail) => QuickAskError::Transport(detail),
        })?;
        let prompt = match instruction.map(str::trim).filter(|s| !s.is_empty()) {
            Some(inst) => format!("{inst}\n\n```text\n{clip}\n```"),
            None => format!(
                "Please review and help with this clipboard snippet:\n\n```text\n{clip}\n```"
            ),
        };
        let title_hint = instruction
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|i| format!("Clipboard: {i}"))
            .unwrap_or_else(|| "Clipboard capture".to_owned());
        self.send_message_to_chat("clipboard_to_chat", &title_hint, &prompt, conv_id, false)
    }

    /// Capture the desktop screen and bridge it into a ToFu conversation (with
    /// clean headless fallback when no graphical display is available).
    pub fn screen_to_chat(
        &self,
        instruction: Option<&str>,
        conv_id: Option<&str>,
        max_dimension: Option<u32>,
    ) -> Result<QuickAskResult, QuickAskError> {
        let shot = self
            .capture
            .capture_screen(max_dimension)
            .map_err(|err| match err {
                CaptureError::HeadlessUnavailable(detail) => QuickAskError::HeadlessFallback {
                    source: "screen",
                    detail,
                },
                CaptureError::Empty(detail) => QuickAskError::Transport(detail),
                CaptureError::Failed(detail) => QuickAskError::Transport(detail),
            })?;

        // Attempt structured image upload first; fall back cleanly to an inline
        // screenshot descriptor note if the upload endpoint is unavailable.
        let base = self.server_url.trim_end_matches('/');
        let headers = self.auth_headers();
        let upload_url = format!("{base}/api/v4/images/upload");
        let upload_payload = json!({
            "filename": format!("companion-capture.{}", shot.format),
            "mimeType": format!("image/{}", shot.format),
            "dataBase64": shot.base64,
        });
        let uploaded_id = self
            .http
            .request_json(
                "POST",
                &upload_url,
                &headers,
                Some(&upload_payload),
                DEFAULT_HTTP_TIMEOUT,
            )
            .ok()
            .filter(|r| (200..300).contains(&r.status))
            .and_then(|r| {
                let data = r.body.get("data").unwrap_or(&r.body);
                data.get("id")
                    .or_else(|| data.get("imageId"))
                    .or_else(|| data.get("url"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });

        let user_text = instruction
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(
                "Please inspect this desktop screen capture and help me with what is shown.",
            );
        let message = match &uploaded_id {
            Some(ref_id) => format!(
                "{user_text}\n\n[Screen capture attached: {ref_id} ({}x{}, {}, {} bytes)]",
                shot.width, shot.height, shot.format, shot.size_bytes
            ),
            None => format!(
                "{user_text}\n\n[Desktop screen capture metadata: {}x{}, {}, {} bytes]",
                shot.width, shot.height, shot.format, shot.size_bytes
            ),
        };
        let title_hint = instruction
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|i| format!("Screen: {i}"))
            .unwrap_or_else(|| "Screen capture".to_owned());
        self.send_message_to_chat(
            "screen_to_chat",
            &title_hint,
            &message,
            conv_id,
            uploaded_id.is_some(),
        )
    }
}

fn extract_problem_detail(body: &Value, fallback: &str) -> String {
    for key in ["detail", "message", "title", "error"] {
        if let Some(s) = body.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return s.trim().to_owned();
            }
        }
    }
    fallback.to_owned()
}

fn read_local_first_run_token_in(data_dir: &Path) -> Option<String> {
    let token_file = data_dir.join("first_run_token.txt");
    let bytes = crate::util::read_regular_nofollow_bounded(
        &token_file,
        crate::contract::limit("stream_bytes_floor") as u64,
    )
    .ok()?;
    String::from_utf8(bytes)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn read_local_first_run_token(project_root: Option<&Path>) -> Option<String> {
    let data_dir = std::env::var("TOFU_DATA_DIR")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| project_root.map(|p| p.join("data")))?;
    read_local_first_run_token_in(&data_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Default)]
    struct MockHttp {
        responses: Mutex<Vec<Result<HttpJsonResponse, String>>>,
        calls: Mutex<Vec<(String, String, Option<Value>)>>,
    }

    impl MockHttp {
        fn with(responses: Vec<Result<HttpJsonResponse, String>>) -> Self {
            Self {
                responses: Mutex::new(responses),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    impl CompanionHttp for MockHttp {
        fn request_json(
            &self,
            method: &str,
            url: &str,
            _headers: &[(&str, String)],
            body: Option<&Value>,
            _timeout: Duration,
        ) -> Result<HttpJsonResponse, String> {
            self.calls
                .lock()
                .unwrap()
                .push((method.to_owned(), url.to_owned(), body.cloned()));
            let mut q = self.responses.lock().unwrap();
            if q.is_empty() {
                Err("no mocked HTTP response".into())
            } else {
                q.remove(0)
            }
        }
    }

    struct MockCapture {
        clipboard: Result<String, CaptureError>,
        screen: Result<ScreenCapture, CaptureError>,
    }

    impl CaptureProvider for MockCapture {
        fn read_clipboard(&self) -> Result<String, CaptureError> {
            self.clipboard.clone()
        }
        fn capture_screen(
            &self,
            _max_dimension: Option<u32>,
        ) -> Result<ScreenCapture, CaptureError> {
            self.screen.clone()
        }
    }

    #[test]
    fn hotkey_spec_parses_normalizes_and_rejects_invalid_combos() {
        let sp = HotkeySpec::parse("ctrl+shift+space").unwrap();
        assert!(sp.ctrl && sp.shift && !sp.alt && !sp.meta);
        assert_eq!(sp.key, "Space");
        assert_eq!(sp.display(), "Ctrl+Shift+Space");

        let f_key = HotkeySpec::parse("Alt+F12").unwrap();
        assert_eq!(f_key.display(), "Alt+F12");

        // Reject missing modifier, missing key, or duplicate keys
        assert!(HotkeySpec::parse("Space").is_err());
        assert!(HotkeySpec::parse("Ctrl+Shift").is_err());
        assert!(HotkeySpec::parse("Ctrl+A+B").is_err());
        assert!(HotkeySpec::parse("").is_err());
    }

    #[test]
    fn local_server_health_restart_and_open_logs_work_end_to_end() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        let mgr_log = logs.join("server-manager.log");
        fs::write(&mgr_log, "boot ok\n").unwrap();

        let cfg = LocalServerConfig {
            server_url: "http://127.0.0.1:15000".into(),
            supervisor_host: "127.0.0.1".into(),
            supervisor_port: 15001,
            project_root: Some(dir.path().to_path_buf()),
            logs_dir: Some(logs.clone()),
        };

        // 1. Healthy server + reachable supervisor
        let http = MockHttp::with(vec![
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"ok": true, "version": "0.21.0"}),
            }),
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"running": true, "ready": true, "pid": 4242}),
            }),
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"ok": true, "message": "restarted"}),
            }),
        ]);
        let ctrl = LocalServerController::with_http(cfg.clone(), http);
        let health = ctrl.probe_health();
        assert_eq!(health.state, ServerHealthState::Running);
        assert!(health.ready && health.manager_reachable);
        assert_eq!(health.version.as_deref(), Some("0.21.0"));
        assert_eq!(health.pid, Some(4242));

        let restart = ctrl.restart_server().unwrap();
        assert!(restart.ok);
        assert_eq!(restart.action, "restart");

        let mut opened: Option<PathBuf> = None;
        let resolved = ctrl
            .open_logs_with(|p| {
                opened = Some(p.to_path_buf());
                Ok(())
            })
            .unwrap();
        assert_eq!(resolved, fs::canonicalize(&mgr_log).unwrap());
        assert_eq!(opened, Some(resolved));

        // 2. Starting state when supervisor says running=true, ready=false
        let starting_http = MockHttp::with(vec![
            Err("connection refused".into()),
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"running": true, "ready": false, "pid": 99}),
            }),
        ]);
        let starting_ctrl = LocalServerController::with_http(cfg, starting_http);
        let st = starting_ctrl.probe_health();
        assert_eq!(st.state, ServerHealthState::Starting);
        assert!(!st.ready && st.manager_reachable);
    }

    #[test]
    fn companion_update_service_enforces_ed25519_verification_fail_closed() {
        struct ScriptedRunner(Mutex<Vec<UpdateCommandOutput>>);
        impl UpdateRunner for ScriptedRunner {
            fn run_tofu_update(&self, _args: &[String]) -> Result<UpdateCommandOutput, String> {
                Ok(self.0.lock().unwrap().remove(0))
            }
        }

        // Rejects unsigned response when allow_unsigned == false
        let svc_fail = CompanionUpdateService::with_runner(ScriptedRunner(Mutex::new(vec![
            UpdateCommandOutput {
                exit_code: 0,
                stdout: json!({
                    "ok": true,
                    "currentVersion": "0.20.0",
                    "latestVersion": "0.21.0",
                    "tag": "v0.21.0",
                    "channel": "stable",
                    "updateAvailable": true,
                    "strategy": "full_release",
                    "requiresRestart": true,
                    "signatureVerified": false,
                    "summary": "unsigned"
                })
                .to_string(),
                stderr: String::new(),
            },
        ])));
        let err = svc_fail
            .check(&CompanionUpdateRequest::default())
            .unwrap_err();
        assert!(err.contains("Ed25519"), "{err}");

        // Accepts verified Ed25519 check and apply
        let svc_ok = CompanionUpdateService::with_runner(ScriptedRunner(Mutex::new(vec![
            UpdateCommandOutput {
                exit_code: 0,
                stdout: json!({
                    "ok": true,
                    "currentVersion": "0.20.0",
                    "latestVersion": "0.21.0",
                    "tag": "v0.21.0",
                    "channel": "stable",
                    "updateAvailable": true,
                    "strategy": "frontend_only",
                    "requiresRestart": false,
                    "signatureVerified": true,
                    "verifiedKeyId": "tofu-prod-2026",
                    "summary": "Fast UI-only update available"
                })
                .to_string(),
                stderr: String::new(),
            },
            UpdateCommandOutput {
                exit_code: 0,
                stdout: json!({
                    "ok": true,
                    "changed": true,
                    "stagedOnly": false,
                    "strategy": "frontend_only",
                    "requiresRestart": false,
                    "toVersion": "0.21.0",
                    "summary": "Updated UI assets"
                })
                .to_string(),
                stderr: String::new(),
            },
        ])));
        let check = svc_ok.check(&CompanionUpdateRequest::default()).unwrap();
        assert!(check.update_available && check.signature_verified);
        assert_eq!(check.verified_key_id.as_deref(), Some("tofu-prod-2026"));

        let applied = svc_ok.apply(&CompanionUpdateRequest::default()).unwrap();
        assert!(applied.changed && !applied.requires_restart);
        assert_eq!(applied.to_version.as_deref(), Some("0.21.0"));
    }

    #[test]
    fn quick_ask_clipboard_and_screen_capture_bridge_and_headless_fallback() {
        // 1. Prompt, clipboard, and screen capture success paths
        let http = MockHttp::with(vec![
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"data": {"convId": "conv-qa-1"}}),
            }),
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"data": {"convId": "conv-clip-2"}}),
            }),
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"data": {"id": "img-99"}}),
            }),
            Ok(HttpJsonResponse {
                status: 200,
                body: json!({"data": {"convId": "conv-scr-3"}}),
            }),
        ]);
        let capture = MockCapture {
            clipboard: Ok("fn hello() { println!(\"hi\"); }".into()),
            screen: Ok(ScreenCapture {
                width: 1280,
                height: 720,
                format: "jpeg".into(),
                base64: "AAAA".into(),
                size_bytes: 1024,
            }),
        };
        let bridge =
            QuickAskBridge::with_ports("http://127.0.0.1:15000", Some("tok".into()), http, capture);

        let r1 = bridge.ask_prompt("Explain shadow git", None).unwrap();
        assert_eq!(r1.conversation_id, "conv-qa-1");
        assert_eq!(r1.chat_url, "http://127.0.0.1:15000/?conv=conv-qa-1");

        let r2 = bridge
            .clipboard_to_chat(Some("Review this Rust code"), None)
            .unwrap();
        assert_eq!(r2.conversation_id, "conv-clip-2");
        assert_eq!(r2.mode, "clipboard_to_chat");

        let r3 = bridge
            .screen_to_chat(Some("What error is on screen?"), None, Some(1280))
            .unwrap();
        assert_eq!(r3.conversation_id, "conv-scr-3");
        assert!(r3.attachment_attached);

        // 2. Headless fallback returns typed HeadlessFallback error without panicking
        let headless_bridge = QuickAskBridge::with_ports(
            "http://127.0.0.1:15000",
            None,
            MockHttp::default(),
            MockCapture {
                clipboard: Err(CaptureError::HeadlessUnavailable(
                    "DISPLAY is not set".into(),
                )),
                screen: Err(CaptureError::HeadlessUnavailable(
                    "DISPLAY is not set".into(),
                )),
            },
        );
        assert!(matches!(
            headless_bridge.clipboard_to_chat(None, None),
            Err(QuickAskError::HeadlessFallback {
                source: "clipboard",
                ..
            })
        ));
        assert!(matches!(
            headless_bridge.screen_to_chat(None, None, None),
            Err(QuickAskError::HeadlessFallback {
                source: "screen",
                ..
            })
        ));

        // 3. Unauthorized server response maps to QuickAskError::Unauthorized
        let unauth_bridge = QuickAskBridge::with_ports(
            "http://127.0.0.1:15000",
            None,
            MockHttp::with(vec![Ok(HttpJsonResponse {
                status: 401,
                body: json!({"detail": "Authentication required"}),
            })]),
            MockCapture {
                clipboard: Ok("x".into()),
                screen: Err(CaptureError::Empty("".into())),
            },
        );
        assert!(matches!(
            unauth_bridge.ask_prompt("hi", None),
            Err(QuickAskError::Unauthorized(_))
        ));
    }

    #[cfg(unix)]
    #[test]
    fn w30_read_local_first_run_token_rejects_symlink_fifo_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let token_path = data_dir.join("first_run_token.txt");

        let real = dir.path().join("real.txt");
        fs::write(&real, "secret-token\n").unwrap();
        std::os::unix::fs::symlink(&real, &token_path).unwrap();
        assert_eq!(read_local_first_run_token_in(&data_dir), None);
        fs::remove_file(&token_path).unwrap();

        assert!(Command::new("mkfifo")
            .arg(&token_path)
            .status()
            .unwrap()
            .success());
        let data_clone = data_dir.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(read_local_first_run_token_in(&data_clone));
        });
        let tok = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&token_path);
                let _ = handle.join();
                panic!("read_local_first_run_token_in blocked on FIFO");
            }
        };
        handle.join().unwrap();
        assert_eq!(tok, None);
        fs::remove_file(&token_path).unwrap();

        let limit = crate::contract::limit("stream_bytes_floor");
        fs::write(&token_path, vec![b'a'; limit + 1]).unwrap();
        assert_eq!(read_local_first_run_token_in(&data_dir), None);

        fs::write(&token_path, "valid-token\n").unwrap();
        assert_eq!(
            read_local_first_run_token_in(&data_dir).as_deref(),
            Some("valid-token")
        );
    }

    #[cfg(unix)]
    #[test]
    fn w30_run_tofu_update_caps_and_drains_streams_with_no_timeout() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let fake_bin = dir.path().join("fake-tofu");
        let limit = crate::contract::limit("stream_bytes_floor");
        let chunks = (limit / 65_536) + 2;
        fs::write(
            &fake_bin,
            format!(
                "#!/bin/sh\ncat >/dev/null\ndd if=/dev/zero bs=65536 count={chunks} >&2 2>/dev/null\ndd if=/dev/zero bs=65536 count={chunks} 2>/dev/null\n"
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();

        let runner = TofuCliUpdateRunner::new(Some(fake_bin));
        let out = runner.run_tofu_update(&["check".into()]).unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.len(), limit);
        assert_eq!(out.stderr.len(), limit);
    }
}
