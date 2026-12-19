//! Daily-driver `tofu companion` CLI and desktop companion orchestration:
//!
//! 1. Cross-platform OS autostart management (Linux `.desktop` & systemd user
//!    unit, macOS LaunchAgent, Windows Registry `Run` key) with injectable home
//!    directory and registry store traits so tests never mutate live user state.
//! 2. Fail-closed Ed25519 signed self-update check / verify / stage / apply /
//!    rollback delegating directly to `crate::update` (`tofu_core_utils::self_update`).
//! 3. Local server health probe, managed restart via lifecycle supervisor, and
//!    active log discovery / tail / OS viewer open with headless fallback.
//! 4. Global Quick-Ask hotkey spec validation + `tofu-node` bridge and
//!    Quick-Ask / Clipboard-to-Chat / Screen-Capture-to-Chat into the active
//!    ToFu server API (`/api/v4/conversations` & `/intervene`) with clean
//!    headless fallback.

use crate::{bounded_exec, dispatch, login_url, update};
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_manager::datapaths;
use tofu_manager::envpolicy;
use tofu_manager::json::python_pretty;
use tofu_manager::resource_policy;

pub const DEFAULT_SERVER_PORT: u16 = 15000;
pub const DEFAULT_SUPERVISOR_PORT: u16 = 15001;
pub const DEFAULT_QUICK_ASK_HOTKEY: &str = "Ctrl+Shift+Space";
pub const WINDOWS_RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
pub const WINDOWS_RUN_VALUE: &str = "TofuCompanion";
pub const MACOS_LAUNCH_AGENT_LABEL: &str = "ai.tofu.companion";
const DEFAULT_HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTTP_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

// ── 1. Cross-Platform OS Autostart Management ────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutostartKind {
    LinuxDesktop,
    LinuxSystemdUser,
    MacOsLaunchAgent,
    WindowsRegistryRun,
}

impl AutostartKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::LinuxDesktop => "linux_desktop",
            Self::LinuxSystemdUser => "linux_systemd_user",
            Self::MacOsLaunchAgent => "macos_launch_agent",
            Self::WindowsRegistryRun => "windows_registry_run",
        }
    }

    pub fn platform_default() -> Self {
        if cfg!(target_os = "macos") {
            Self::MacOsLaunchAgent
        } else if cfg!(windows) {
            Self::WindowsRegistryRun
        } else {
            Self::LinuxDesktop
        }
    }

    pub fn parse_backend(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "auto" | "" => Ok(Self::platform_default()),
            "desktop" | "xdg" | "linux_desktop" => Ok(Self::LinuxDesktop),
            "systemd" | "systemd-user" | "linux_systemd_user" => Ok(Self::LinuxSystemdUser),
            "launchagent" | "launchd" | "macos" | "macos_launch_agent" => {
                Ok(Self::MacOsLaunchAgent)
            }
            "registry" | "windows" | "windows_registry_run" => Ok(Self::WindowsRegistryRun),
            other => Err(format!(
                "invalid --backend `{other}` (use auto|desktop|systemd|launchagent|registry)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartSpec {
    pub executable: PathBuf,
    pub args: Vec<String>,
    pub working_dir: Option<PathBuf>,
}

impl AutostartSpec {
    pub fn command_line_string(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(quote_arg(&self.executable.to_string_lossy()));
        for arg in &self.args {
            parts.push(quote_arg(arg));
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutostartStatus {
    pub enabled: bool,
    pub kind: AutostartKind,
    pub location: String,
}

impl AutostartStatus {
    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "backend": self.kind.as_str(),
            "location": self.location,
        })
    }
}

pub trait AutostartBackend {
    fn kind(&self) -> AutostartKind;
    fn status(&self) -> Result<AutostartStatus, String>;
    fn enable(&self, spec: &AutostartSpec) -> Result<AutostartStatus, String>;
    fn disable(&self) -> Result<AutostartStatus, String>;
}

fn quote_arg(raw: &str) -> String {
    if !raw.is_empty()
        && raw.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'\\' | b'.' | b'_' | b'-' | b':')
        })
    {
        return raw.to_owned();
    }
    let escaped = raw.replace('\\', "\\\\").replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn xml_escape(raw: &str) -> String {
    raw.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

pub fn render_linux_desktop_entry(spec: &AutostartSpec) -> String {
    let exec = spec.command_line_string();
    let workdir_line = spec
        .working_dir
        .as_ref()
        .map(|dir| format!("Path={}\n", dir.display()))
        .unwrap_or_default();
    format!(
        "[Desktop Entry]\n\
Type=Application\n\
Version=1.0\n\
Name=Tofu Companion\n\
Comment=Tofu local AI assistant desktop companion\n\
Exec={exec}\n\
{workdir_line}\
Terminal=false\n\
X-GNOME-Autostart-enabled=true\n"
    )
}

pub fn render_linux_systemd_user_unit(spec: &AutostartSpec) -> String {
    let exec = spec.command_line_string();
    let workdir_line = spec
        .working_dir
        .as_ref()
        .map(|dir| format!("WorkingDirectory={}\n", quote_arg(&dir.to_string_lossy())))
        .unwrap_or_default();
    format!(
        "[Unit]\n\
Description=Tofu Desktop Companion\n\
After=graphical-session.target\n\
\n\
[Service]\n\
Type=simple\n\
ExecStart={exec}\n\
{workdir_line}\
Restart=on-failure\n\
RestartSec=3\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

pub fn render_macos_launch_agent_plist(spec: &AutostartSpec) -> String {
    let mut args_xml = String::new();
    args_xml.push_str(&format!(
        "        <string>{}</string>\n",
        xml_escape(&spec.executable.to_string_lossy())
    ));
    for arg in &spec.args {
        args_xml.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    let workdir_xml = spec
        .working_dir
        .as_ref()
        .map(|dir| {
            format!(
                "    <key>WorkingDirectory</key>\n    <string>{}</string>\n",
                xml_escape(&dir.to_string_lossy())
            )
        })
        .unwrap_or_default();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\">\n\
<dict>\n\
    <key>Label</key>\n\
    <string>{MACOS_LAUNCH_AGENT_LABEL}</string>\n\
    <key>ProgramArguments</key>\n\
    <array>\n\
{args_xml}\
    </array>\n\
{workdir_xml}\
    <key>RunAtLoad</key>\n\
    <true/>\n\
    <key>KeepAlive</key>\n\
    <false/>\n\
</dict>\n\
</plist>\n"
    )
}

/// File-backed autostart backend (Linux XDG `.desktop`, Linux systemd user unit,
/// macOS LaunchAgent). Always operates strictly within `home_dir` so tests can
/// pass a temporary directory without touching live user configuration.
#[derive(Debug, Clone)]
pub struct FileAutostartBackend {
    pub home_dir: PathBuf,
    pub kind: AutostartKind,
}

impl FileAutostartBackend {
    pub fn new(home_dir: PathBuf, kind: AutostartKind) -> Result<Self, String> {
        if kind == AutostartKind::WindowsRegistryRun {
            return Err("FileAutostartBackend does not handle WindowsRegistryRun".to_owned());
        }
        Ok(Self { home_dir, kind })
    }

    pub fn entry_path(&self) -> Result<PathBuf, String> {
        match self.kind {
            AutostartKind::LinuxDesktop => Ok(self
                .home_dir
                .join(".config")
                .join("autostart")
                .join("tofu-companion.desktop")),
            AutostartKind::LinuxSystemdUser => Ok(self
                .home_dir
                .join(".config")
                .join("systemd")
                .join("user")
                .join("tofu-companion.service")),
            AutostartKind::MacOsLaunchAgent => Ok(self
                .home_dir
                .join("Library")
                .join("LaunchAgents")
                .join(format!("{MACOS_LAUNCH_AGENT_LABEL}.plist"))),
            AutostartKind::WindowsRegistryRun => {
                Err("FileAutostartBackend does not handle WindowsRegistryRun".to_owned())
            }
        }
    }

    fn systemd_wants_symlink_path(&self) -> PathBuf {
        self.home_dir
            .join(".config")
            .join("systemd")
            .join("user")
            .join("default.target.wants")
            .join("tofu-companion.service")
    }
}

impl AutostartBackend for FileAutostartBackend {
    fn kind(&self) -> AutostartKind {
        self.kind
    }

    fn status(&self) -> Result<AutostartStatus, String> {
        let path = self.entry_path()?;
        let enabled = match self.kind {
            AutostartKind::LinuxSystemdUser => {
                path.is_file() && self.systemd_wants_symlink_path().exists()
            }
            _ => path.is_file(),
        };
        Ok(AutostartStatus {
            enabled,
            kind: self.kind,
            location: path.to_string_lossy().into_owned(),
        })
    }

    fn enable(&self, spec: &AutostartSpec) -> Result<AutostartStatus, String> {
        let path = self.entry_path()?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        let body = match self.kind {
            AutostartKind::LinuxDesktop => render_linux_desktop_entry(spec),
            AutostartKind::LinuxSystemdUser => render_linux_systemd_user_unit(spec),
            AutostartKind::MacOsLaunchAgent => render_macos_launch_agent_plist(spec),
            AutostartKind::WindowsRegistryRun => {
                return Err("FileAutostartBackend does not handle WindowsRegistryRun".to_owned())
            }
        };
        fs::write(&path, body).map_err(|e| format!("write {}: {e}", path.display()))?;
        if self.kind == AutostartKind::LinuxSystemdUser {
            let link = self.systemd_wants_symlink_path();
            if let Some(parent) = link.parent() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("create {}: {e}", parent.display()))?;
            }
            if link.exists() || link.symlink_metadata().is_ok() {
                let _ = fs::remove_file(&link);
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&path, &link)
                .map_err(|e| format!("symlink {}: {e}", link.display()))?;
            #[cfg(not(unix))]
            fs::copy(&path, &link).map_err(|e| format!("copy {}: {e}", link.display()))?;
        }
        self.status()
    }

    fn disable(&self) -> Result<AutostartStatus, String> {
        let path = self.entry_path()?;
        if self.kind == AutostartKind::LinuxSystemdUser {
            let link = self.systemd_wants_symlink_path();
            if link.exists() || link.symlink_metadata().is_ok() {
                fs::remove_file(&link).map_err(|e| format!("remove {}: {e}", link.display()))?;
            }
        }
        if path.exists() {
            fs::remove_file(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
        self.status()
    }
}

/// Abstract Windows `HKCU\...\Run` key store so tests exercise exact registry
/// command lines without mutating any host registry.
pub trait WindowsRegistryStore {
    fn get_value(&self, key: &str, name: &str) -> Result<Option<String>, String>;
    fn set_value(&self, key: &str, name: &str, data: &str) -> Result<(), String>;
    fn delete_value(&self, key: &str, name: &str) -> Result<(), String>;
}

#[derive(Default)]
pub struct OsWindowsRegistryStore;

impl WindowsRegistryStore for OsWindowsRegistryStore {
    fn get_value(&self, key: &str, name: &str) -> Result<Option<String>, String> {
        #[cfg(windows)]
        {
            let output = run_bounded_tool(
                "reg",
                &["query", key, "/v", name],
                bounded_exec::OUTPUT_LIMIT,
            )
            .map_err(|e| format!("reg query failed: {e}"))?;
            if !output.success() {
                return Ok(None);
            }
            if output.stdout_truncated {
                return Err(format!(
                    "reg query output exceeded {} bytes",
                    bounded_exec::OUTPUT_LIMIT
                ));
            }
            let stdout = String::from_utf8_lossy(&output.stdout);
            for line in stdout.lines() {
                if line.contains(name) {
                    if let Some((_, val)) = line.split_once("REG_SZ") {
                        return Ok(Some(val.trim().to_owned()));
                    }
                }
            }
            Ok(None)
        }
        #[cfg(not(windows))]
        {
            let _ = (key, name);
            Err("Windows Registry autostart is only supported on Windows hosts".to_owned())
        }
    }

    fn set_value(&self, key: &str, name: &str, data: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            let output = run_bounded_tool(
                "reg",
                &["add", key, "/v", name, "/t", "REG_SZ", "/d", data, "/f"],
                bounded_exec::OUTPUT_LIMIT,
            )
            .map_err(|e| format!("reg add failed: {e}"))?;
            if !output.success() {
                return Err(format!(
                    "reg add failed: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (key, name, data);
            Err("Windows Registry autostart is only supported on Windows hosts".to_owned())
        }
    }

    fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
        #[cfg(windows)]
        {
            let output = run_bounded_tool(
                "reg",
                &["delete", key, "/v", name, "/f"],
                bounded_exec::OUTPUT_LIMIT,
            )
            .map_err(|e| format!("reg delete failed: {e}"))?;
            if !output.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.to_ascii_lowercase().contains("unable to find") {
                    return Ok(());
                }
                return Err(format!("reg delete failed: {}", stderr.trim()));
            }
            Ok(())
        }
        #[cfg(not(windows))]
        {
            let _ = (key, name);
            Err("Windows Registry autostart is only supported on Windows hosts".to_owned())
        }
    }
}

pub struct WindowsRegistryAutostartBackend<S: WindowsRegistryStore> {
    store: S,
    key: String,
    value_name: String,
}

impl<S: WindowsRegistryStore> WindowsRegistryAutostartBackend<S> {
    pub fn new(store: S) -> Self {
        Self {
            store,
            key: WINDOWS_RUN_KEY.to_owned(),
            value_name: WINDOWS_RUN_VALUE.to_owned(),
        }
    }
}

impl<S: WindowsRegistryStore> AutostartBackend for WindowsRegistryAutostartBackend<S> {
    fn kind(&self) -> AutostartKind {
        AutostartKind::WindowsRegistryRun
    }

    fn status(&self) -> Result<AutostartStatus, String> {
        let val = self.store.get_value(&self.key, &self.value_name)?;
        Ok(AutostartStatus {
            enabled: val.as_deref().is_some_and(|v| !v.trim().is_empty()),
            kind: AutostartKind::WindowsRegistryRun,
            location: format!(r"{}\{}", self.key, self.value_name),
        })
    }

    fn enable(&self, spec: &AutostartSpec) -> Result<AutostartStatus, String> {
        let cmdline = spec.command_line_string();
        self.store
            .set_value(&self.key, &self.value_name, &cmdline)?;
        self.status()
    }

    fn disable(&self) -> Result<AutostartStatus, String> {
        self.store.delete_value(&self.key, &self.value_name)?;
        self.status()
    }
}

fn resolve_home_dir() -> Result<PathBuf, String> {
    if let Ok(home) = std::env::var("HOME") {
        let trimmed = home.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let trimmed = profile.trim();
        if !trimmed.is_empty() {
            return Ok(PathBuf::from(trimmed));
        }
    }
    Err("could not resolve user home directory (HOME / USERPROFILE unset)".to_owned())
}

fn default_autostart_spec(project: &Path) -> AutostartSpec {
    let executable = dispatch::find_dispatched_subcommand("node")
        .and_then(|spec| dispatch::resolve_binary(spec, Some(project)).ok())
        .map(|resolved| resolved.path)
        .or_else(|| std::env::current_exe().ok())
        .unwrap_or_else(|| PathBuf::from("tofu-node"));
    let is_node = executable
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.to_ascii_lowercase().starts_with("tofu-node"));
    let args = if is_node {
        vec!["--tray".to_owned()]
    } else {
        vec!["desktop".to_owned(), "--no-browser".to_owned()]
    };
    AutostartSpec {
        executable,
        args,
        working_dir: Some(project.to_path_buf()),
    }
}

// ── 2. HTTP Transport Abstraction ────────────────────────────────────────────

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
        let client = tofu_core_utils::network_auth::sync_http::SyncHttpClient::new()
            .connect_timeout(timeout.min(Duration::from_secs(5)))
            .read_timeout(timeout);
        let mut req = client
            .request(method, url)
            .header("Accept", "application/json");
        for (name, val) in headers {
            req = req.header(*name, val.as_str());
        }
        let resp = if let Some(payload) = body {
            req = req.header("Content-Type", "application/json");
            let encoded = serde_json::to_string(payload)
                .map_err(|e| format!("failed encoding JSON request body: {e}"))?;
            req.send_bytes_raw(encoded.as_bytes())
        } else {
            req.call_raw()
        }
        .map_err(|err| format!("transport error ({url}): {err}"))?;
        let status = resp.status();
        let mut raw = Vec::new();
        resp.into_reader()
            .take((MAX_HTTP_RESPONSE_BYTES as u64).saturating_add(1))
            .read_to_end(&mut raw)
            .map_err(|e| format!("failed reading response from {url}: {e}"))?;
        let parsed = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            let text = String::from_utf8_lossy(&raw).trim().to_owned();
            if text.is_empty() {
                Value::Null
            } else {
                json!({ "raw": text })
            }
        });
        Ok(HttpJsonResponse {
            status,
            body: parsed,
        })
    }
}

// ── 3. Local Server Health / Restart / Open-Logs ─────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompanionServerConfig {
    pub project: PathBuf,
    pub server_url: String,
    pub supervisor_host: String,
    pub supervisor_port: u16,
    pub data_dir: PathBuf,
    pub logs_dir: PathBuf,
    pub api_token: Option<String>,
}

impl CompanionServerConfig {
    pub fn resolve(
        explicit_project: Option<&Path>,
        explicit_api_url: Option<&str>,
        explicit_supervisor_port: Option<u16>,
    ) -> Self {
        let project = crate::resolve_project_root(explicit_project);
        let mut env = resource_policy::read_project_dotenv(&project);
        for (k, v) in envpolicy::process_environment() {
            env.insert(k, v);
        }
        let runtime_base = datapaths::runtime_base(&project, &env);
        let data_dir = runtime_base.join("data");
        let logs_dir = std::env::var("TOFU_LOGS_DIR")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| runtime_base.join("logs"));
        let server_url = explicit_api_url
            .map(|s| s.trim().trim_end_matches('/').to_owned())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                std::env::var("TOFU_API_URL")
                    .ok()
                    .map(|s| s.trim().trim_end_matches('/').to_owned())
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or_else(|| {
                let port = env
                    .get("PORT")
                    .and_then(|p| envpolicy::valid_port(p))
                    .unwrap_or(DEFAULT_SERVER_PORT);
                format!("http://127.0.0.1:{port}")
            });
        let supervisor_host = std::env::var("TOFU_SUPERVISOR_HOST")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "127.0.0.1".to_owned());
        let supervisor_port = explicit_supervisor_port
            .or_else(|| {
                std::env::var("TOFU_SUPERVISOR_PORT")
                    .ok()
                    .and_then(|p| envpolicy::valid_port(&p))
            })
            .unwrap_or(DEFAULT_SUPERVISOR_PORT);
        let api_token = std::env::var("TOFU_API_TOKEN")
            .ok()
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty())
            .or_else(|| {
                if is_loopback_url(&server_url) {
                    login_url::read_first_run_token(&data_dir)
                        .ok()
                        .map(|(tok, _)| tok)
                } else {
                    None
                }
            });
        Self {
            project,
            server_url,
            supervisor_host,
            supervisor_port,
            data_dir,
            logs_dir,
            api_token,
        }
    }

    pub fn supervisor_base_url(&self) -> String {
        format!("http://{}:{}", self.supervisor_host, self.supervisor_port)
    }

    pub fn auth_headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = Vec::new();
        if let Some(ref tok) = self.api_token {
            headers.push(("Authorization", format!("Bearer {tok}")));
        }
        headers
    }
}

fn is_loopback_url(url: &str) -> bool {
    let stripped = url
        .trim()
        .strip_prefix("http://")
        .or_else(|| url.trim().strip_prefix("https://"))
        .unwrap_or("");
    let authority = stripped.split('/').next().unwrap_or("");
    let host = if authority.starts_with('[') {
        authority
            .split_once(']')
            .map(|(h, _)| &h[1..])
            .unwrap_or("")
    } else {
        authority.split(':').next().unwrap_or("")
    };
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "::1"
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalServerState {
    Running,
    Starting,
    Degraded,
    Stopped,
}

impl LocalServerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Starting => "starting",
            Self::Degraded => "degraded",
            Self::Stopped => "stopped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalServerHealth {
    pub state: LocalServerState,
    pub ready: bool,
    pub manager_reachable: bool,
    pub server_url: String,
    pub version: Option<String>,
    pub pid: Option<u64>,
    pub detail: String,
}

impl LocalServerHealth {
    pub fn to_json(&self) -> Value {
        json!({
            "state": self.state.as_str(),
            "ready": self.ready,
            "managerReachable": self.manager_reachable,
            "serverUrl": self.server_url,
            "version": self.version,
            "pid": self.pid,
            "detail": self.detail,
        })
    }
}

pub struct LocalServerController<H: CompanionHttp = UreqCompanionHttp> {
    config: CompanionServerConfig,
    http: H,
}

impl LocalServerController<UreqCompanionHttp> {
    pub fn new(config: CompanionServerConfig) -> Self {
        Self {
            config,
            http: UreqCompanionHttp,
        }
    }
}

impl<H: CompanionHttp> LocalServerController<H> {
    pub fn with_http(config: CompanionServerConfig, http: H) -> Self {
        Self { config, http }
    }

    pub fn probe_health(&self) -> LocalServerHealth {
        let mut manager_reachable = false;
        let mut supervisor_state = None;
        let mut pid = None;
        let mut version = None;

        let supervisor_url = format!("{}/status", self.config.supervisor_base_url());
        if let Ok(resp) =
            self.http
                .request_json("GET", &supervisor_url, &[], None, Duration::from_secs(3))
        {
            if (200..300).contains(&resp.status) {
                manager_reachable = true;
                pid = resp.body.get("pid").and_then(Value::as_u64);
                version = resp
                    .body
                    .get("version")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                supervisor_state = resp
                    .body
                    .get("observed")
                    .or_else(|| resp.body.get("state"))
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        }

        let health_urls = [
            format!("{}/api/health", self.config.server_url),
            format!("{}/healthz", self.config.server_url),
        ];
        for url in &health_urls {
            if let Ok(resp) = self
                .http
                .request_json("GET", url, &[], None, Duration::from_secs(3))
            {
                if (200..300).contains(&resp.status) {
                    if version.is_none() {
                        version = resp
                            .body
                            .get("version")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                    }
                    return LocalServerHealth {
                        state: LocalServerState::Running,
                        ready: true,
                        manager_reachable,
                        server_url: self.config.server_url.clone(),
                        version,
                        pid,
                        detail: format!("healthy via {url}"),
                    };
                }
                return LocalServerHealth {
                    state: LocalServerState::Degraded,
                    ready: false,
                    manager_reachable,
                    server_url: self.config.server_url.clone(),
                    version,
                    pid,
                    detail: format!("{url} returned HTTP {}", resp.status),
                };
            }
        }

        if let Some(obs) = supervisor_state {
            let lower = obs.to_ascii_lowercase();
            if lower.contains("start") || lower.contains("boot") {
                return LocalServerHealth {
                    state: LocalServerState::Starting,
                    ready: false,
                    manager_reachable,
                    server_url: self.config.server_url.clone(),
                    version,
                    pid,
                    detail: format!("supervisor reports `{obs}`"),
                };
            }
        }

        LocalServerHealth {
            state: LocalServerState::Stopped,
            ready: false,
            manager_reachable,
            server_url: self.config.server_url.clone(),
            version,
            pid,
            detail: "local server is unreachable".to_owned(),
        }
    }

    pub fn restart(&self) -> Result<Value, String> {
        let url = format!("{}/restart", self.config.supervisor_base_url());
        let body = json!({
            "projectPath": self.config.project.to_string_lossy(),
            "source": "tofu-companion",
        });
        let resp =
            self.http
                .request_json("POST", &url, &[], Some(&body), Duration::from_secs(30))?;
        if (200..300).contains(&resp.status) {
            Ok(json!({
                "ok": true,
                "action": "restart",
                "via": url,
                "response": resp.body,
            }))
        } else {
            let msg = resp
                .body
                .get("message")
                .or_else(|| resp.body.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("supervisor rejected restart");
            Err(format!("restart failed (HTTP {}): {msg}", resp.status))
        }
    }

    pub fn resolve_log_target(&self) -> PathBuf {
        let candidates = [
            self.config.logs_dir.join("server-manager.log"),
            self.config.logs_dir.join("tofu-server.log"),
            self.config.logs_dir.join("desktop-launcher.log"),
        ];
        for path in &candidates {
            if path.is_file() {
                return path.clone();
            }
        }
        if self.config.logs_dir.is_dir() {
            return self.config.logs_dir.clone();
        }
        self.config.logs_dir.join("server-manager.log")
    }

    pub fn tail_log_lines(&self, max_lines: usize) -> Result<(PathBuf, Vec<String>), String> {
        let target = self.resolve_log_target();
        if !target.is_file() {
            return Err(format!("log file not found at {}", target.display()));
        }
        let content =
            fs::read_to_string(&target).map_err(|e| format!("read {}: {e}", target.display()))?;
        let all: Vec<String> = content.lines().map(str::to_owned).collect();
        let start = all.len().saturating_sub(max_lines);
        Ok((target, all[start..].to_vec()))
    }

    pub fn open_logs_with<F>(&self, opener: F) -> Result<Value, String>
    where
        F: FnOnce(&Path) -> Result<String, String>,
    {
        let target = self.resolve_log_target();
        if !target.exists() {
            return Err(format!("log path does not exist: {}", target.display()));
        }
        match opener(&target) {
            Ok(method) => Ok(json!({
                "ok": true,
                "opened": true,
                "headlessFallback": false,
                "path": target,
                "via": method,
            })),
            Err(reason) => Ok(json!({
                "ok": true,
                "opened": false,
                "headlessFallback": true,
                "path": target,
                "detail": reason,
            })),
        }
    }
}

pub fn has_desktop_display() -> bool {
    if cfg!(target_os = "macos") || cfg!(windows) {
        return true;
    }
    std::env::var("DISPLAY")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
        || std::env::var("WAYLAND_DISPLAY")
            .ok()
            .is_some_and(|v| !v.trim().is_empty())
}

pub fn open_path_in_os(path: &Path) -> Result<String, String> {
    if !has_desktop_display() {
        return Err(
            "headless environment detected (no DISPLAY/WAYLAND_DISPLAY); print/tail log path instead"
                .to_owned(),
        );
    }
    let (program, args): (&str, Vec<String>) = if cfg!(target_os = "macos") {
        ("open", vec![path.to_string_lossy().into_owned()])
    } else if cfg!(windows) {
        (
            "cmd",
            vec![
                "/C".to_owned(),
                "start".to_owned(),
                String::new(),
                path.to_string_lossy().into_owned(),
            ],
        )
    } else {
        ("xdg-open", vec![path.to_string_lossy().into_owned()])
    };
    Command::new(program)
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("failed spawning `{program}`: {e}"))?;
    Ok(program.to_owned())
}

// ── 4. Hotkey Parser & Capture-to-Chat Bridge ────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HotkeySpec {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub super_key: bool,
    pub key: String,
}

impl HotkeySpec {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("hotkey specification must not be empty".to_owned());
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut super_key = false;
        let mut key: Option<String> = None;

        for token in trimmed.split('+').map(str::trim).filter(|s| !s.is_empty()) {
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => ctrl = true,
                "alt" | "option" | "opt" => alt = true,
                "shift" => shift = true,
                "cmd" | "command" | "super" | "meta" | "win" => super_key = true,
                other => {
                    if key.is_some() {
                        return Err(format!(
                            "hotkey `{raw}` specifies more than one non-modifier key (`{other}`)"
                        ));
                    }
                    let normalized = match other {
                        "space" => "Space".to_owned(),
                        "enter" | "return" => "Return".to_owned(),
                        "tab" => "Tab".to_owned(),
                        "escape" | "esc" => "Escape".to_owned(),
                        k if k.len() == 1 && k.chars().all(|c| c.is_ascii_alphanumeric()) => {
                            k.to_ascii_uppercase()
                        }
                        k if k.starts_with('f')
                            && k[1..].parse::<u8>().is_ok_and(|n| (1..=24).contains(&n)) =>
                        {
                            k.to_ascii_uppercase()
                        }
                        _ => {
                            return Err(format!(
                                "unsupported hotkey key token `{token}` in `{raw}`"
                            ))
                        }
                    };
                    key = Some(normalized);
                }
            }
        }
        let Some(key) = key else {
            return Err(format!("hotkey `{raw}` must include a primary key"));
        };
        if !(ctrl || alt || shift || super_key) {
            return Err(format!(
                "hotkey `{raw}` must include at least one modifier (Ctrl/Alt/Shift/Super)"
            ));
        }
        Ok(Self {
            ctrl,
            alt,
            shift,
            super_key,
            key,
        })
    }

    pub fn canonical_string(&self) -> String {
        let mut parts = Vec::new();
        if self.ctrl {
            parts.push("Ctrl".to_owned());
        }
        if self.alt {
            parts.push("Alt".to_owned());
        }
        if self.shift {
            parts.push("Shift".to_owned());
        }
        if self.super_key {
            parts.push("Super".to_owned());
        }
        parts.push(self.key.clone());
        parts.join("+")
    }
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
            Self::HeadlessUnavailable(msg) => write!(f, "headless fallback: {msg}"),
            Self::Empty(msg) => write!(f, "capture empty: {msg}"),
            Self::Failed(msg) => write!(f, "capture failed: {msg}"),
        }
    }
}

pub trait CaptureProvider: Send + Sync {
    fn read_clipboard_text(&self) -> Result<String, CaptureError>;
    fn capture_screen_png(&self) -> Result<Vec<u8>, CaptureError>;
}

#[derive(Default, Clone)]
pub struct SystemCaptureProvider;

fn run_bounded_tool(
    program: &str,
    args: &[&str],
    stdout_limit: usize,
) -> Result<bounded_exec::RawCommandOutput, String> {
    let mut cmd = Command::new(program);
    cmd.args(args);
    let out = bounded_exec::run_command_output(
        cmd,
        DEFAULT_HTTP_TIMEOUT,
        None,
        stdout_limit,
        bounded_exec::OUTPUT_LIMIT,
    )
    .map_err(|e| format!("{program}: {e}"))?;
    if out.timed_out {
        return Err(format!(
            "{program} timed out after {}s",
            DEFAULT_HTTP_TIMEOUT.as_secs()
        ));
    }
    Ok(out)
}

/// Open `path` read-only without following symlinks or blocking on FIFOs,
/// verifying via `fstat` that the opened descriptor refers to a regular file.
pub(crate) fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use rustix::fs::OFlags;
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC).bits() as i32);
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path)?;
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink {}", path.display()),
            ));
        }
    }
    let file = opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(rustix::io::Errno::LOOP.raw_os_error()) {
            return io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink {}", path.display()),
            );
        }
        e
    })?;
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to read non-regular file {}", path.display()),
        ));
    }
    Ok(file)
}

/// Read an already-open regular file descriptor, rejecting sizes strictly above `max_bytes`.
pub(crate) fn read_open_file_bounded(file: File, max_bytes: usize) -> io::Result<Vec<u8>> {
    let meta = file.metadata()?;
    if !meta.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to read non-regular file",
        ));
    }
    if meta.len() > max_bytes as u64 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

pub(crate) fn read_bounded_file_nofollow(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let file = open_regular_nofollow(path).map_err(|e| {
        if e.kind() == io::ErrorKind::InvalidInput {
            e.to_string()
        } else {
            format!("open {}: {e}", path.display())
        }
    })?;
    read_open_file_bounded(file, max_bytes).map_err(|e| {
        if matches!(
            e.kind(),
            io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput
        ) {
            e.to_string()
        } else {
            format!("read {}: {e}", path.display())
        }
    })
}

fn run_capture_stdout(program: &str, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = run_bounded_tool(program, args, bounded_exec::STREAM_LIMIT)?;
    if !out.success() {
        let status = out
            .status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown status".to_owned());
        return Err(format!(
            "{program} exited {status}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    if out.stdout_truncated {
        return Err(format!(
            "{program} stdout exceeded {} bytes",
            bounded_exec::STREAM_LIMIT
        ));
    }
    Ok(out.stdout)
}

impl CaptureProvider for SystemCaptureProvider {
    fn read_clipboard_text(&self) -> Result<String, CaptureError> {
        if !has_desktop_display() {
            return Err(CaptureError::HeadlessUnavailable(
                "no graphical display session (DISPLAY/WAYLAND_DISPLAY unset)".to_owned(),
            ));
        }
        let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
            &[("pbpaste", &[])]
        } else if cfg!(windows) {
            &[(
                "powershell",
                &["-NoProfile", "-Command", "Get-Clipboard -Raw"],
            )]
        } else {
            &[
                ("wl-paste", &["--no-newline"]),
                ("xclip", &["-o", "-selection", "clipboard"]),
                ("xsel", &["--clipboard", "--output"]),
            ]
        };
        let mut errors = Vec::new();
        for (prog, args) in candidates {
            match run_capture_stdout(prog, args) {
                Ok(bytes) => {
                    let text = String::from_utf8_lossy(&bytes).trim().to_owned();
                    if text.is_empty() {
                        return Err(CaptureError::Empty("clipboard is empty".to_owned()));
                    }
                    return Ok(text);
                }
                Err(err) => errors.push(err),
            }
        }
        Err(CaptureError::HeadlessUnavailable(format!(
            "no clipboard utility succeeded ({})",
            errors.join("; ")
        )))
    }

    fn capture_screen_png(&self) -> Result<Vec<u8>, CaptureError> {
        if !has_desktop_display() {
            return Err(CaptureError::HeadlessUnavailable(
                "no graphical display session (DISPLAY/WAYLAND_DISPLAY unset)".to_owned(),
            ));
        }
        let tmp = tempfile::Builder::new()
            .prefix("tofu-companion-screen-")
            .suffix(".png")
            .tempfile()
            .map_err(|e| CaptureError::Failed(format!("temp screenshot file: {e}")))?;
        let out_path = tmp.path().to_string_lossy().into_owned();
        let mut errors = Vec::new();

        let attempts: Vec<(&str, Vec<String>)> = if cfg!(target_os = "macos") {
            vec![("screencapture", vec!["-x".into(), out_path.clone()])]
        } else if cfg!(windows) {
            let ps = format!(
                "Add-Type -AssemblyName System.Windows.Forms,System.Drawing; \
                 $b=[System.Windows.Forms.SystemInformation]::VirtualScreen; \
                 $bmp=New-Object System.Drawing.Bitmap $b.Width,$b.Height; \
                 $g=[System.Drawing.Graphics]::FromImage($bmp); \
                 $g.CopyFromScreen($b.Left,$b.Top,0,0,$bmp.Size); \
                 $bmp.Save('{}',[System.Drawing.Imaging.ImageFormat]::Png)",
                out_path.replace('\'', "''")
            );
            vec![(
                "powershell",
                vec!["-NoProfile".into(), "-Command".into(), ps],
            )]
        } else {
            vec![
                ("grim", vec![out_path.clone()]),
                ("scrot", vec!["-o".into(), out_path.clone()]),
                ("gnome-screenshot", vec!["-f".into(), out_path.clone()]),
                (
                    "import",
                    vec!["-window".into(), "root".into(), out_path.clone()],
                ),
            ]
        };

        for (prog, args) in attempts {
            let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
            match run_capture_stdout(prog, &arg_refs) {
                Ok(_) => match read_bounded_file_nofollow(tmp.path(), MAX_FRAME_BODY_BYTES) {
                    Ok(bytes) if !bytes.is_empty() => return Ok(bytes),
                    Ok(_) => errors.push(format!("{prog} produced an empty PNG")),
                    Err(e) => errors.push(format!("read screenshot from {prog}: {e}")),
                },
                Err(err) => errors.push(err),
            }
        }
        Err(CaptureError::HeadlessUnavailable(format!(
            "no screen capture tool succeeded ({})",
            errors.join("; ")
        )))
    }
}

pub fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickAskOutcome {
    pub ok: bool,
    pub headless_fallback: bool,
    pub conversation_id: Option<String>,
    pub detail: String,
    pub payload: Value,
}

impl QuickAskOutcome {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "headlessFallback": self.headless_fallback,
            "conversationId": self.conversation_id,
            "detail": self.detail,
            "response": self.payload,
        })
    }
}

pub struct QuickAskBridge<
    H: CompanionHttp = UreqCompanionHttp,
    C: CaptureProvider = SystemCaptureProvider,
> {
    config: CompanionServerConfig,
    http: H,
    capture: C,
}

impl QuickAskBridge<UreqCompanionHttp, SystemCaptureProvider> {
    pub fn new(config: CompanionServerConfig) -> Self {
        Self {
            config,
            http: UreqCompanionHttp,
            capture: SystemCaptureProvider,
        }
    }
}

impl<H: CompanionHttp, C: CaptureProvider> QuickAskBridge<H, C> {
    pub fn with_deps(config: CompanionServerConfig, http: H, capture: C) -> Self {
        Self {
            config,
            http,
            capture,
        }
    }

    pub fn send_prompt(
        &self,
        prompt: &str,
        conv_id: Option<&str>,
        title: Option<&str>,
        attachments: Option<Value>,
    ) -> Result<QuickAskOutcome, String> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return Err("prompt must not be empty".to_owned());
        }
        // Fail closed for non-loopback server URLs when no bearer token is configured.
        if !is_loopback_url(&self.config.server_url) && self.config.api_token.is_none() {
            return Err(
                "refusing unauthenticated quick-ask to non-loopback server (set TOFU_API_TOKEN)"
                    .to_owned(),
            );
        }
        let headers = self.config.auth_headers();
        if let Some(cid) = conv_id.map(str::trim).filter(|s| !s.is_empty()) {
            let url = format!(
                "{}/api/v4/conversations/{cid}/intervene",
                self.config.server_url
            );
            let mut body = json!({
                "action": "follow_up",
                "message": trimmed,
            });
            if let Some(att) = attachments {
                body["attachments"] = att;
            }
            let resp = self.http.request_json(
                "POST",
                &url,
                &headers,
                Some(&body),
                DEFAULT_HTTP_TIMEOUT,
            )?;
            if !(200..300).contains(&resp.status) {
                return Err(format!(
                    "server returned HTTP {} for intervene: {}",
                    resp.status, resp.body
                ));
            }
            return Ok(QuickAskOutcome {
                ok: true,
                headless_fallback: false,
                conversation_id: Some(cid.to_owned()),
                detail: format!("sent follow-up to conversation {cid}"),
                payload: resp.body,
            });
        }

        let url = format!("{}/api/v4/conversations", self.config.server_url);
        let mut body = json!({
            "title": title.unwrap_or("Quick Ask"),
            "initialMessage": trimmed,
            "startExecution": true,
        });
        if let Some(att) = attachments {
            body["attachments"] = att;
        }
        let resp =
            self.http
                .request_json("POST", &url, &headers, Some(&body), DEFAULT_HTTP_TIMEOUT)?;
        if !(200..300).contains(&resp.status) {
            return Err(format!(
                "server returned HTTP {} creating conversation: {}",
                resp.status, resp.body
            ));
        }
        let created_id = resp
            .body
            .pointer("/data/id")
            .or_else(|| resp.body.pointer("/data/conversation/id"))
            .or_else(|| resp.body.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        Ok(QuickAskOutcome {
            ok: true,
            headless_fallback: false,
            conversation_id: created_id,
            detail: "created quick-ask conversation".to_owned(),
            payload: resp.body,
        })
    }

    pub fn clipboard_to_chat(
        &self,
        conv_id: Option<&str>,
        prefix: Option<&str>,
    ) -> Result<QuickAskOutcome, String> {
        let clip = match self.capture.read_clipboard_text() {
            Ok(text) => text,
            Err(CaptureError::HeadlessUnavailable(reason)) => {
                return Ok(QuickAskOutcome {
                    ok: false,
                    headless_fallback: true,
                    conversation_id: conv_id.map(str::to_owned),
                    detail: format!(
                        "clipboard unavailable in headless environment ({reason}); use `tofu companion quick-ask <prompt>` instead"
                    ),
                    payload: json!({ "fallbackCommand": "tofu companion quick-ask" }),
                });
            }
            Err(err) => return Err(err.to_string()),
        };
        let prompt = match prefix.map(str::trim).filter(|s| !s.is_empty()) {
            Some(p) => format!("{p}\n\n```text\n{clip}\n```"),
            None => format!("Please review this clipboard snippet:\n\n```text\n{clip}\n```"),
        };
        self.send_prompt(&prompt, conv_id, Some("Clipboard Quick Ask"), None)
    }

    pub fn screen_to_chat(
        &self,
        conv_id: Option<&str>,
        prefix: Option<&str>,
    ) -> Result<QuickAskOutcome, String> {
        let png_bytes = match self.capture.capture_screen_png() {
            Ok(bytes) => bytes,
            Err(CaptureError::HeadlessUnavailable(reason)) => {
                return Ok(QuickAskOutcome {
                    ok: false,
                    headless_fallback: true,
                    conversation_id: conv_id.map(str::to_owned),
                    detail: format!(
                        "screen capture unavailable in headless environment ({reason}); use `tofu companion quick-ask <prompt>` instead"
                    ),
                    payload: json!({ "fallbackCommand": "tofu companion quick-ask" }),
                });
            }
            Err(err) => return Err(err.to_string()),
        };
        let data_url = format!("data:image/png;base64,{}", encode_base64(&png_bytes));
        let prompt = prefix
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Please inspect the attached screenshot and help me with what is shown.");
        let attachments = json!([{
            "kind": "image",
            "mimeType": "image/png",
            "filename": "screen-capture.png",
            "sizeBytes": png_bytes.len(),
            "dataUrl": data_url,
        }]);
        self.send_prompt(
            prompt,
            conv_id,
            Some("Screen Capture Quick Ask"),
            Some(attachments),
        )
    }
}

// ── 5. CLI Entrypoint (`tofu companion ...`) ─────────────────────────────────

fn print_usage() {
    println!(
        "\
Usage: tofu companion <ACTION> [OPTIONS]

Daily-driver desktop companion control surface.

Actions:
  status                          Combined local server health, autostart, and release-slot status
  autostart <status|enable|disable> [--backend auto|desktop|systemd|launchagent|registry]
                                  Manage OS login autostart entry
  health                          Probe local ToFu server & lifecycle supervisor health
  restart                         Trigger clean managed restart via lifecycle supervisor
  logs [--open] [--tail N]        Locate, tail, or open active server/manager logs
  update <status|check|stage|apply|rollback> [--channel NAME] [--manifest-url URL] [--pubkey PATH] [--no-restart]
                                  Signed Ed25519 self-update pipeline (fail-closed)
  quick-ask [--conv ID] [--title TITLE] <PROMPT...>
                                  Send a Quick-Ask prompt into the active ToFu server API
  clipboard-to-chat [--conv ID] [--prompt PREFIX]
                                  Capture clipboard and send to chat (headless fallback safe)
  screen-to-chat [--conv ID] [--prompt PREFIX]
                                  Capture screen PNG and send to chat (headless fallback safe)
  hotkey [SPEC] [--listen]        Validate Quick-Ask hotkey (default: {DEFAULT_QUICK_ASK_HOTKEY}) or start listener

Common options:
  --project PATH                  Project / install root (default: auto-detected)
  --api-url URL                   Active ToFu server base URL (default: http://127.0.0.1:15000)
  --supervisor-port N             Lifecycle supervisor TCP port (default: 15001)
  --json                          Emit machine-readable JSON
  -h, --help                      Show this help"
    );
}

#[derive(Default)]
struct ParsedFlags {
    project: Option<PathBuf>,
    api_url: Option<String>,
    supervisor_port: Option<u16>,
    backend: Option<String>,
    conv_id: Option<String>,
    title: Option<String>,
    prompt_prefix: Option<String>,
    channel: Option<String>,
    manifest_url: Option<String>,
    pubkey: Option<PathBuf>,
    tail: Option<usize>,
    open: bool,
    listen: bool,
    no_restart: bool,
    json: bool,
    positionals: Vec<String>,
}

fn parse_flags(args: &[String]) -> Result<Option<ParsedFlags>, String> {
    let mut out = ParsedFlags::default();
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        let next = |idx: usize, flag: &str| -> Result<String, String> {
            args.get(idx + 1)
                .cloned()
                .ok_or_else(|| format!("{flag} requires a value"))
        };
        match arg {
            "-h" | "--help" => return Ok(None),
            "--project" => {
                out.project = Some(PathBuf::from(next(i, "--project")?));
                i += 2;
            }
            "--api-url" => {
                out.api_url = Some(next(i, "--api-url")?);
                i += 2;
            }
            "--supervisor-port" => {
                let raw = next(i, "--supervisor-port")?;
                let port = envpolicy::valid_port(&raw)
                    .ok_or_else(|| format!("invalid --supervisor-port `{raw}`"))?;
                out.supervisor_port = Some(port);
                i += 2;
            }
            "--backend" => {
                out.backend = Some(next(i, "--backend")?);
                i += 2;
            }
            "--conv" => {
                out.conv_id = Some(next(i, "--conv")?);
                i += 2;
            }
            "--title" => {
                out.title = Some(next(i, "--title")?);
                i += 2;
            }
            "--prompt" => {
                out.prompt_prefix = Some(next(i, "--prompt")?);
                i += 2;
            }
            "--channel" => {
                out.channel = Some(next(i, "--channel")?);
                i += 2;
            }
            "--manifest-url" => {
                out.manifest_url = Some(next(i, "--manifest-url")?);
                i += 2;
            }
            "--pubkey" => {
                out.pubkey = Some(PathBuf::from(next(i, "--pubkey")?));
                i += 2;
            }
            "--tail" => {
                let raw = next(i, "--tail")?;
                let n = raw
                    .trim()
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --tail `{raw}`"))?;
                out.tail = Some(n);
                i += 2;
            }
            "--open" => {
                out.open = true;
                i += 1;
            }
            "--listen" => {
                out.listen = true;
                i += 1;
            }
            "--no-restart" => {
                out.no_restart = true;
                i += 1;
            }
            "--json" => {
                out.json = true;
                i += 1;
            }
            other if other.starts_with('-') => {
                return Err(format!("unknown option `{other}`"));
            }
            pos => {
                out.positionals.push(pos.to_owned());
                i += 1;
            }
        }
    }
    Ok(Some(out))
}

fn emit_result(json_out: bool, payload: &Value, human: &str) {
    if json_out {
        println!("{}", python_pretty(payload));
    } else {
        println!("{human}");
    }
}

fn run_autostart_with_kind(
    kind: AutostartKind,
    op: &str,
    spec: &AutostartSpec,
    home_dir: Option<&Path>,
) -> Result<AutostartStatus, String> {
    if kind == AutostartKind::WindowsRegistryRun {
        let backend = WindowsRegistryAutostartBackend::new(OsWindowsRegistryStore);
        return match op {
            "status" => backend.status(),
            "enable" => backend.enable(spec),
            "disable" => backend.disable(),
            other => Err(format!(
                "unknown autostart action `{other}` (use status|enable|disable)"
            )),
        };
    }
    let home = match home_dir {
        Some(h) => h.to_path_buf(),
        None => resolve_home_dir()?,
    };
    let backend = FileAutostartBackend::new(home, kind)?;
    match op {
        "status" => backend.status(),
        "enable" => backend.enable(spec),
        "disable" => backend.disable(),
        other => Err(format!(
            "unknown autostart action `{other}` (use status|enable|disable)"
        )),
    }
}

pub fn run(args: &[String]) -> i32 {
    let Some(action) = args.first().map(String::as_str) else {
        print_usage();
        return 0;
    };
    if matches!(action, "-h" | "--help" | "help") {
        print_usage();
        return 0;
    }
    let flags = match parse_flags(&args[1..]) {
        Ok(Some(f)) => f,
        Ok(None) => {
            print_usage();
            return 0;
        }
        Err(err) => {
            eprintln!("tofu companion {action}: {err}");
            return 2;
        }
    };
    let config = CompanionServerConfig::resolve(
        flags.project.as_deref(),
        flags.api_url.as_deref(),
        flags.supervisor_port,
    );

    match action {
        "status" => {
            let ctl = LocalServerController::new(config.clone());
            let health = ctl.probe_health();
            let autostart_kind = flags
                .backend
                .as_deref()
                .map(AutostartKind::parse_backend)
                .transpose()
                .unwrap_or(None)
                .unwrap_or_else(AutostartKind::platform_default);
            let spec = default_autostart_spec(&config.project);
            let autostart = run_autostart_with_kind(autostart_kind, "status", &spec, None).ok();
            let update_status = update::status_update_json(Some(&config.project)).ok();
            let payload = json!({
                "ok": true,
                "server": health.to_json(),
                "autostart": autostart.as_ref().map(AutostartStatus::to_json),
                "update": update_status,
                "displayAvailable": has_desktop_display(),
                "logsPath": ctl.resolve_log_target(),
            });
            let human = format!(
                "companion: server={} ({}) | autostart={} | display={}",
                health.state.as_str(),
                health.server_url,
                autostart
                    .as_ref()
                    .map(|a| if a.enabled { "enabled" } else { "disabled" })
                    .unwrap_or("unknown"),
                if has_desktop_display() {
                    "graphical"
                } else {
                    "headless"
                }
            );
            emit_result(flags.json, &payload, &human);
            0
        }
        "autostart" => {
            let op = flags
                .positionals
                .first()
                .map(String::as_str)
                .unwrap_or("status");
            let kind = match flags.backend.as_deref() {
                Some(raw) => match AutostartKind::parse_backend(raw) {
                    Ok(k) => k,
                    Err(e) => {
                        eprintln!("tofu companion autostart: {e}");
                        return 2;
                    }
                },
                None => AutostartKind::platform_default(),
            };
            let spec = default_autostart_spec(&config.project);
            match run_autostart_with_kind(kind, op, &spec, None) {
                Ok(status) => {
                    let payload = json!({
                        "ok": true,
                        "action": op,
                        "autostart": status.to_json(),
                    });
                    let human = format!(
                        "autostart {} ({}) -> {}",
                        if status.enabled {
                            "enabled"
                        } else {
                            "disabled"
                        },
                        status.kind.as_str(),
                        status.location
                    );
                    emit_result(flags.json, &payload, &human);
                    0
                }
                Err(err) => {
                    if flags.json {
                        println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                    } else {
                        eprintln!("tofu companion autostart: {err}");
                    }
                    1
                }
            }
        }
        "health" => {
            let ctl = LocalServerController::new(config);
            let health = ctl.probe_health();
            let payload = json!({ "ok": health.ready, "health": health.to_json() });
            let human = format!(
                "local server {}: {} ({})",
                health.state.as_str(),
                health.server_url,
                health.detail
            );
            emit_result(flags.json, &payload, &human);
            if health.ready {
                0
            } else {
                1
            }
        }
        "restart" => {
            let ctl = LocalServerController::new(config);
            match ctl.restart() {
                Ok(payload) => {
                    emit_result(
                        flags.json,
                        &payload,
                        "restarted local ToFu server via supervisor",
                    );
                    0
                }
                Err(err) => {
                    if flags.json {
                        println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                    } else {
                        eprintln!("tofu companion restart: {err}");
                    }
                    1
                }
            }
        }
        "logs" => {
            let ctl = LocalServerController::new(config);
            if flags.open {
                match ctl.open_logs_with(open_path_in_os) {
                    Ok(payload) => {
                        let human = if payload["opened"].as_bool() == Some(true) {
                            format!("opened logs: {}", payload["path"].as_str().unwrap_or(""))
                        } else {
                            format!(
                                "logs at {} ({})",
                                payload["path"].as_str().unwrap_or(""),
                                payload["detail"].as_str().unwrap_or("headless")
                            )
                        };
                        emit_result(flags.json, &payload, &human);
                        0
                    }
                    Err(err) => {
                        if flags.json {
                            println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                        } else {
                            eprintln!("tofu companion logs: {err}");
                        }
                        1
                    }
                }
            } else if let Some(lines_n) = flags.tail {
                match ctl.tail_log_lines(lines_n) {
                    Ok((path, lines)) => {
                        let payload = json!({
                            "ok": true,
                            "path": path,
                            "lines": lines,
                        });
                        if flags.json {
                            println!("{}", python_pretty(&payload));
                        } else {
                            for line in &lines {
                                println!("{line}");
                            }
                        }
                        0
                    }
                    Err(err) => {
                        if flags.json {
                            println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                        } else {
                            eprintln!("tofu companion logs: {err}");
                        }
                        1
                    }
                }
            } else {
                let path = ctl.resolve_log_target();
                let payload = json!({
                    "ok": path.exists(),
                    "path": path,
                    "exists": path.exists(),
                });
                emit_result(flags.json, &payload, &path.to_string_lossy());
                if path.exists() {
                    0
                } else {
                    1
                }
            }
        }
        "update" => {
            let op = flags
                .positionals
                .first()
                .map(String::as_str)
                .unwrap_or("check");
            let res = match op {
                "status" => update::status_update_json(Some(&config.project)),
                "check" => update::check_update_json(
                    Some(&config.project),
                    flags.channel.as_deref(),
                    flags.manifest_url.as_deref(),
                    flags.pubkey.as_deref(),
                ),
                "stage" => update::apply_update_json(
                    Some(&config.project),
                    flags.channel.as_deref(),
                    flags.manifest_url.as_deref(),
                    flags.pubkey.as_deref(),
                    true,
                    true,
                ),
                "apply" => update::apply_update_json(
                    Some(&config.project),
                    flags.channel.as_deref(),
                    flags.manifest_url.as_deref(),
                    flags.pubkey.as_deref(),
                    false,
                    flags.no_restart,
                ),
                "rollback" => update::rollback_update_json(Some(&config.project), flags.no_restart),
                other => Err(format!(
                    "unknown update action `{other}` (use status|check|stage|apply|rollback)"
                )),
            };
            match res {
                Ok(payload) => {
                    let human = payload
                        .get("summary")
                        .and_then(Value::as_str)
                        .unwrap_or("ok");
                    emit_result(flags.json, &payload, human);
                    0
                }
                Err(err) => {
                    if flags.json {
                        println!(
                            "{}",
                            python_pretty(&json!({"ok": false, "action": op, "error": err}))
                        );
                    } else {
                        eprintln!("tofu companion update {op}: {err}");
                    }
                    1
                }
            }
        }
        "quick-ask" => {
            let prompt = flags.positionals.join(" ");
            let bridge = QuickAskBridge::new(config);
            match bridge.send_prompt(
                &prompt,
                flags.conv_id.as_deref(),
                flags.title.as_deref(),
                None,
            ) {
                Ok(outcome) => {
                    emit_result(flags.json, &outcome.to_json(), &outcome.detail);
                    0
                }
                Err(err) => {
                    if flags.json {
                        println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                    } else {
                        eprintln!("tofu companion quick-ask: {err}");
                    }
                    1
                }
            }
        }
        "clipboard-to-chat" => {
            let bridge = QuickAskBridge::new(config);
            match bridge.clipboard_to_chat(flags.conv_id.as_deref(), flags.prompt_prefix.as_deref())
            {
                Ok(outcome) => {
                    emit_result(flags.json, &outcome.to_json(), &outcome.detail);
                    if outcome.ok {
                        0
                    } else {
                        1
                    }
                }
                Err(err) => {
                    if flags.json {
                        println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                    } else {
                        eprintln!("tofu companion clipboard-to-chat: {err}");
                    }
                    1
                }
            }
        }
        "screen-to-chat" => {
            let bridge = QuickAskBridge::new(config);
            match bridge.screen_to_chat(flags.conv_id.as_deref(), flags.prompt_prefix.as_deref()) {
                Ok(outcome) => {
                    emit_result(flags.json, &outcome.to_json(), &outcome.detail);
                    if outcome.ok {
                        0
                    } else {
                        1
                    }
                }
                Err(err) => {
                    if flags.json {
                        println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                    } else {
                        eprintln!("tofu companion screen-to-chat: {err}");
                    }
                    1
                }
            }
        }
        "hotkey" => {
            let raw = flags
                .positionals
                .first()
                .map(String::as_str)
                .unwrap_or(DEFAULT_QUICK_ASK_HOTKEY);
            let parsed = match HotkeySpec::parse(raw) {
                Ok(spec) => spec,
                Err(err) => {
                    if flags.json {
                        println!("{}", python_pretty(&json!({"ok": false, "error": err})));
                    } else {
                        eprintln!("tofu companion hotkey: {err}");
                    }
                    return 2;
                }
            };
            if flags.listen {
                if !has_desktop_display() {
                    let payload = json!({
                        "ok": false,
                        "headlessFallback": true,
                        "hotkey": parsed.canonical_string(),
                        "detail": "cannot bind global hotkey without graphical display; use `tofu companion quick-ask`",
                    });
                    emit_result(
                        flags.json,
                        &payload,
                        payload["detail"].as_str().unwrap_or("headless"),
                    );
                    return 1;
                }
                if let Some(node_spec) = dispatch::find_dispatched_subcommand("node") {
                    let forwarded = vec![
                        "companion".to_owned(),
                        "hotkey".to_owned(),
                        parsed.canonical_string(),
                    ];
                    match dispatch::exec_dispatched(node_spec, &forwarded, Some(&config.project)) {
                        Ok(()) => return 0,
                        Err(err) => {
                            eprintln!("tofu companion hotkey: {err}");
                            return 1;
                        }
                    }
                }
            }
            let payload = json!({
                "ok": true,
                "hotkey": parsed.canonical_string(),
                "displayAvailable": has_desktop_display(),
            });
            emit_result(flags.json, &payload, &parsed.canonical_string());
            0
        }
        other => {
            eprintln!("error: unknown `tofu companion` action `{other}`");
            print_usage();
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Mutex;
    use tempfile::TempDir;

    #[derive(Default)]
    struct InMemoryRegistryStore {
        entries: Mutex<BTreeMap<(String, String), String>>,
    }

    impl WindowsRegistryStore for InMemoryRegistryStore {
        fn get_value(&self, key: &str, name: &str) -> Result<Option<String>, String> {
            Ok(self
                .entries
                .lock()
                .unwrap()
                .get(&(key.to_owned(), name.to_owned()))
                .cloned())
        }

        fn set_value(&self, key: &str, name: &str, data: &str) -> Result<(), String> {
            self.entries
                .lock()
                .unwrap()
                .insert((key.to_owned(), name.to_owned()), data.to_owned());
            Ok(())
        }

        fn delete_value(&self, key: &str, name: &str) -> Result<(), String> {
            self.entries
                .lock()
                .unwrap()
                .remove(&(key.to_owned(), name.to_owned()));
            Ok(())
        }
    }

    struct MockHttp {
        handler: Box<
            dyn Fn(
                    &str,
                    &str,
                    &[(&str, String)],
                    Option<&Value>,
                ) -> Result<HttpJsonResponse, String>
                + Send
                + Sync,
        >,
    }

    impl CompanionHttp for MockHttp {
        fn request_json(
            &self,
            method: &str,
            url: &str,
            headers: &[(&str, String)],
            body: Option<&Value>,
            _timeout: Duration,
        ) -> Result<HttpJsonResponse, String> {
            (self.handler)(method, url, headers, body)
        }
    }

    struct MockCapture {
        clipboard: Result<String, CaptureError>,
        screen: Result<Vec<u8>, CaptureError>,
    }

    impl CaptureProvider for MockCapture {
        fn read_clipboard_text(&self) -> Result<String, CaptureError> {
            self.clipboard.clone()
        }

        fn capture_screen_png(&self) -> Result<Vec<u8>, CaptureError> {
            self.screen.clone()
        }
    }

    fn sample_spec(root: &Path) -> AutostartSpec {
        AutostartSpec {
            executable: root.join("bin/tofu-node"),
            args: vec![
                "--tray".into(),
                "--local-server".into(),
                "http://127.0.0.1:15000".into(),
            ],
            working_dir: Some(root.to_path_buf()),
        }
    }

    #[test]
    fn file_autostart_backend_rejects_windows_registry_kind_without_panicking() {
        let tmp = TempDir::new().unwrap();
        let backend = FileAutostartBackend {
            home_dir: tmp.path().to_path_buf(),
            kind: AutostartKind::WindowsRegistryRun,
        };
        assert!(backend.entry_path().is_err());
        assert!(backend.status().is_err());
        assert!(backend.enable(&sample_spec(tmp.path())).is_err());
        assert!(backend.disable().is_err());
    }

    #[test]
    fn autostart_backends_manage_linux_desktop_systemd_macos_and_windows_registry_in_isolation() {
        let tmp = TempDir::new().unwrap();
        let spec = sample_spec(tmp.path());

        // 1. Linux XDG .desktop
        let linux_desktop =
            FileAutostartBackend::new(tmp.path().to_path_buf(), AutostartKind::LinuxDesktop)
                .unwrap();
        assert!(!linux_desktop.status().unwrap().enabled);
        let enabled = linux_desktop.enable(&spec).unwrap();
        assert!(enabled.enabled);
        let desktop_text = fs::read_to_string(linux_desktop.entry_path().unwrap()).unwrap();
        assert!(desktop_text.contains("[Desktop Entry]"));
        assert!(desktop_text.contains("--tray"));
        assert!(!linux_desktop.disable().unwrap().enabled);

        // 2. Linux systemd user unit + default.target.wants symlink
        let linux_systemd =
            FileAutostartBackend::new(tmp.path().to_path_buf(), AutostartKind::LinuxSystemdUser)
                .unwrap();
        assert!(!linux_systemd.status().unwrap().enabled);
        let enabled = linux_systemd.enable(&spec).unwrap();
        assert!(enabled.enabled);
        let unit_text = fs::read_to_string(linux_systemd.entry_path().unwrap()).unwrap();
        assert!(unit_text.contains("[Service]"));
        assert!(unit_text.contains("ExecStart="));
        assert!(linux_systemd.systemd_wants_symlink_path().exists());
        assert!(!linux_systemd.disable().unwrap().enabled);
        assert!(!linux_systemd.entry_path().unwrap().exists());

        // 3. macOS LaunchAgent plist
        let macos =
            FileAutostartBackend::new(tmp.path().to_path_buf(), AutostartKind::MacOsLaunchAgent)
                .unwrap();
        assert!(!macos.status().unwrap().enabled);
        let enabled = macos.enable(&spec).unwrap();
        assert!(enabled.enabled);
        let plist = fs::read_to_string(macos.entry_path().unwrap()).unwrap();
        assert!(plist.contains(MACOS_LAUNCH_AGENT_LABEL));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(!macos.disable().unwrap().enabled);

        // 4. Windows Registry HKCU Run key (in-memory mock store)
        let win = WindowsRegistryAutostartBackend::new(InMemoryRegistryStore::default());
        assert!(!win.status().unwrap().enabled);
        let enabled = win.enable(&spec).unwrap();
        assert!(enabled.enabled);
        assert!(enabled.location.contains(WINDOWS_RUN_VALUE));
        assert!(!win.disable().unwrap().enabled);
    }

    #[test]
    fn local_server_controller_probes_health_restarts_and_opens_logs_with_headless_fallback() {
        let tmp = TempDir::new().unwrap();
        let logs_dir = tmp.path().join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let log_file = logs_dir.join("server-manager.log");
        fs::write(&log_file, "line 1\nline 2\nline 3\n").unwrap();

        let cfg = CompanionServerConfig {
            project: tmp.path().to_path_buf(),
            server_url: "http://127.0.0.1:15000".into(),
            supervisor_host: "127.0.0.1".into(),
            supervisor_port: 15001,
            data_dir: tmp.path().join("data"),
            logs_dir,
            api_token: Some("tok-123".into()),
        };

        let http = MockHttp {
            handler: Box::new(|method, url, _headers, _body| {
                if method == "GET" && url.ends_with("/status") {
                    Ok(HttpJsonResponse {
                        status: 200,
                        body: json!({ "running": true, "observed": "running", "pid": 4242, "version": "0.21.0" }),
                    })
                } else if method == "GET" && url.ends_with("/api/health") {
                    Ok(HttpJsonResponse {
                        status: 200,
                        body: json!({ "status": "ok", "version": "0.21.0" }),
                    })
                } else if method == "POST" && url.ends_with("/restart") {
                    Ok(HttpJsonResponse {
                        status: 200,
                        body: json!({ "ok": true, "restarted": true }),
                    })
                } else {
                    Err(format!("unexpected request {method} {url}"))
                }
            }),
        };

        let ctl = LocalServerController::with_http(cfg, http);
        let health = ctl.probe_health();
        assert_eq!(health.state, LocalServerState::Running);
        assert!(health.ready);
        assert!(health.manager_reachable);
        assert_eq!(health.pid, Some(4242));

        let restarted = ctl.restart().expect("restart succeeds");
        assert_eq!(restarted["ok"], json!(true));

        let (resolved, tail) = ctl.tail_log_lines(2).expect("tail logs");
        assert_eq!(resolved, log_file);
        assert_eq!(tail, vec!["line 2".to_owned(), "line 3".to_owned()]);

        let opened_headless = ctl
            .open_logs_with(|_| Err("no DISPLAY".into()))
            .expect("headless open returns graceful fallback");
        assert_eq!(opened_headless["headlessFallback"], json!(true));
        assert_eq!(opened_headless["opened"], json!(false));
    }

    #[test]
    fn quick_ask_clipboard_and_screen_bridge_work_and_degrade_cleanly_when_headless() {
        let tmp = TempDir::new().unwrap();
        let cfg = CompanionServerConfig {
            project: tmp.path().to_path_buf(),
            server_url: "http://127.0.0.1:15000".into(),
            supervisor_host: "127.0.0.1".into(),
            supervisor_port: 15001,
            data_dir: tmp.path().join("data"),
            logs_dir: tmp.path().join("logs"),
            api_token: Some("secret-bearer".into()),
        };

        let recorded: std::sync::Arc<Mutex<Vec<(String, String, Value)>>> =
            std::sync::Arc::new(Mutex::new(Vec::new()));
        let rec_clone = recorded.clone();
        let http = MockHttp {
            handler: Box::new(move |method, url, headers, body| {
                assert!(
                    headers
                        .iter()
                        .any(|(k, v)| *k == "Authorization" && v == "Bearer secret-bearer"),
                    "must attach bearer token"
                );
                rec_clone.lock().unwrap().push((
                    method.to_owned(),
                    url.to_owned(),
                    body.cloned().unwrap_or(Value::Null),
                ));
                Ok(HttpJsonResponse {
                    status: 201,
                    body: json!({ "data": { "id": "conv-quick-1" } }),
                })
            }),
        };

        let capture = MockCapture {
            clipboard: Ok("fn hello() {}".into()),
            screen: Ok(vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a]),
        };
        let bridge = QuickAskBridge::with_deps(cfg.clone(), http, capture);

        let clip_res = bridge
            .clipboard_to_chat(None, Some("Explain this Rust function"))
            .expect("clipboard-to-chat succeeds");
        assert!(clip_res.ok);
        assert!(!clip_res.headless_fallback);
        assert_eq!(clip_res.conversation_id.as_deref(), Some("conv-quick-1"));

        let screen_res = bridge
            .screen_to_chat(Some("conv-existing"), Some("What error is shown?"))
            .expect("screen-to-chat succeeds");
        assert!(screen_res.ok);
        assert_eq!(screen_res.conversation_id.as_deref(), Some("conv-existing"));

        let calls = recorded.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert!(calls[0].1.ends_with("/api/v4/conversations"));
        assert!(calls[0].2["initialMessage"]
            .as_str()
            .unwrap()
            .contains("fn hello() {}"));
        assert!(calls[1]
            .1
            .ends_with("/api/v4/conversations/conv-existing/intervene"));
        assert!(calls[1].2["attachments"][0]["dataUrl"]
            .as_str()
            .unwrap()
            .starts_with("data:image/png;base64,"));

        // Headless fallback returns structured non-crashing outcome instead of erroring blindly.
        let headless_bridge = QuickAskBridge::with_deps(
            cfg.clone(),
            MockHttp {
                handler: Box::new(|_, _, _, _| {
                    panic!("HTTP must not be called on headless capture")
                }),
            },
            MockCapture {
                clipboard: Err(CaptureError::HeadlessUnavailable("no DISPLAY".into())),
                screen: Err(CaptureError::HeadlessUnavailable("no DISPLAY".into())),
            },
        );
        let clip_headless = headless_bridge.clipboard_to_chat(None, None).unwrap();
        assert!(!clip_headless.ok);
        assert!(clip_headless.headless_fallback);
        let screen_headless = headless_bridge.screen_to_chat(None, None).unwrap();
        assert!(!screen_headless.ok);
        assert!(screen_headless.headless_fallback);

        // Non-loopback URL without token fails closed (default-deny authz).
        let remote_cfg = CompanionServerConfig {
            server_url: "https://tofu.example.com".into(),
            api_token: None,
            ..cfg
        };
        let remote_bridge = QuickAskBridge::with_deps(
            remote_cfg,
            MockHttp {
                handler: Box::new(|_, _, _, _| panic!("must refuse unauthenticated remote send")),
            },
            MockCapture {
                clipboard: Ok("x".into()),
                screen: Ok(vec![1]),
            },
        );
        assert!(remote_bridge.send_prompt("hi", None, None, None).is_err());
    }

    #[test]
    fn hotkey_parser_and_base64_encoder_behave_deterministically() {
        let parsed = HotkeySpec::parse("cmd+shift+space").expect("valid hotkey");
        assert_eq!(parsed.canonical_string(), "Shift+Super+Space");
        assert!(HotkeySpec::parse("Space").is_err());
        assert!(HotkeySpec::parse("Ctrl+Alt").is_err());
        assert!(HotkeySpec::parse("").is_err());

        assert_eq!(encode_base64(b""), "");
        assert_eq!(encode_base64(b"f"), "Zg==");
        assert_eq!(encode_base64(b"fo"), "Zm8=");
        assert_eq!(encode_base64(b"foo"), "Zm9v");
        assert_eq!(encode_base64(b"tofu"), "dG9mdQ==");
    }

    #[test]
    fn read_bounded_file_nofollow_rejects_symlink_and_oversize() {
        let dir = tempfile::tempdir().expect("tempdir");
        let file_path = dir.path().join("shot.png");
        fs::write(&file_path, b"abcdef").expect("write");

        let exact = read_bounded_file_nofollow(&file_path, 6).expect("exact limit reads");
        assert_eq!(exact, b"abcdef");

        let over = read_bounded_file_nofollow(&file_path, 5).unwrap_err();
        assert!(over.contains("exceeds"), "{over}");

        #[cfg(unix)]
        {
            let link_path = dir.path().join("link.png");
            std::os::unix::fs::symlink(&file_path, &link_path).expect("symlink");
            let sym_err = read_bounded_file_nofollow(&link_path, 64).unwrap_err();
            assert!(sym_err.contains("symlink"), "{sym_err}");

            let dir_err = read_bounded_file_nofollow(dir.path(), 64).unwrap_err();
            assert!(
                dir_err.contains("non-regular") || dir_err.contains("open"),
                "{dir_err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn w28_open_regular_nofollow_rejects_symlink_dir_and_fifo() {
        use std::sync::mpsc;

        let dir = tempfile::tempdir().expect("tempdir");
        let regular = dir.path().join("ok.log");
        fs::write(&regular, b"hello").expect("write");
        let mut content = String::new();
        open_regular_nofollow(&regular)
            .expect("regular file opens")
            .read_to_string(&mut content)
            .expect("read");
        assert_eq!(content, "hello");

        let link = dir.path().join("link.log");
        std::os::unix::fs::symlink(&regular, &link).expect("symlink");
        let sym_err = open_regular_nofollow(&link).unwrap_err();
        assert!(sym_err.to_string().contains("symlink"), "{sym_err}");

        let dir_err = open_regular_nofollow(dir.path()).unwrap_err();
        assert!(dir_err.to_string().contains("non-regular"), "{dir_err}");

        let fifo = dir.path().join("pipe.log");
        let status = Command::new("mkfifo").arg(&fifo).status().expect("mkfifo");
        assert!(status.success(), "mkfifo failed: {status}");
        let fifo_clone = fifo.clone();
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(open_regular_nofollow(&fifo_clone).map_err(|e| e.to_string()));
        });
        let res = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(val) => val,
            Err(_) => {
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                panic!("open_regular_nofollow blocked on FIFO");
            }
        };
        handle.join().unwrap();
        let fifo_err = res.unwrap_err();
        assert!(fifo_err.contains("non-regular"), "{fifo_err}");

        let bounded_err = read_bounded_file_nofollow(&fifo, 64).unwrap_err();
        assert!(bounded_err.contains("non-regular"), "{bounded_err}");
    }
}
