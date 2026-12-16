//! Owner-scoped Public Remote Access & Mobile Connect subsystem:
//! managed Cloudflare Quick/Named Tunnel (`cloudflared`), Tailscale discovery,
//! FRP (`frpc`), custom public URL, automatic tunnel auth protection, and
//! one-scan mobile browser / Android app QR link generation.
//!
//! Endpoints:
//! - `GET` / `HEAD` `/api/v4/resources/remote-access`
//! - `PUT` `/api/v4/resources/remote-access/config`
//! - `POST` `/api/v4/resources/remote-access/install`
//! - `POST` `/api/v4/resources/remote-access/start`
//! - `POST` `/api/v4/resources/remote-access/stop`
//! - `POST` `/api/v4/resources/remote-access/mobile-link`

use super::fernet::{open_bound_secret, seal_bound_secret};
use super::mobile::qr_png_data_uri;
use super::{
    now_millis, now_seconds, parse_json_body, random_hex, require_owner_id, sha256_hex,
    tenant_id_str, v4_bad_request, v4_forbidden, v4_internal_error, v4_json_response_with_headers,
    v4_problem_with_code, v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::auth::{AuthContext, ADMIN_SCOPE, ALL_SCOPES};
use crate::storage_auth::ProtectedHosts;
use crate::BoxBody;
use http::{header, HeaderMap, HeaderValue, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::VecDeque;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tofu_resource_fabric::remote_access::{
    build_frpc_toml, classify_tunnel_logs, extract_host, extract_tailscale_auth_url,
    extract_trycloudflare_url, is_quick_tunnel_rate_limited, normalize_public_url, scrub_log_line,
    validate_hostname, BinaryStatus, CloudflareProtocol, RemoteAccessConfig, TailscaleProbe,
    TunnelProvider, TunnelRuntimeSnapshot, TunnelState, CONFIG_NAMESPACE,
    ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED, MOBILE_TOKEN_PREFIX, QUICK_TUNNEL_RATE_LIMITED_DETAIL,
    SECRET_PURPOSE, TAILSCALE_DOWNLOAD_ANDROID_URL, TAILSCALE_DOWNLOAD_IOS_URL,
    TAILSCALE_DOWNLOAD_UNIVERSAL_URL,
};
pub use tofu_resource_fabric::remote_access::{
    cloudflared_release_download, frpc_release_asset_suffix, tailscale_static_arch,
    RemoteAccessBinary,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify};

const STATUS_PATH: &str = "/api/v4/resources/remote-access";
const CONFIG_PATH: &str = "/api/v4/resources/remote-access/config";
const INSTALL_PATH: &str = "/api/v4/resources/remote-access/install";
const START_PATH: &str = "/api/v4/resources/remote-access/start";
const STOP_PATH: &str = "/api/v4/resources/remote-access/stop";
const MOBILE_LINK_PATH: &str = "/api/v4/resources/remote-access/mobile-link";

const TOKEN_PREFIX_DISPLAY_LEN: usize = 16;
const MAX_LOG_LINES: usize = 40;
const QUICK_TUNNEL_WAIT_SECS: u64 = 14;
const TAILSCALE_PROBE_TIMEOUT_SECS: u64 = 2;

const CONFIG_FIELDS: &[&str] = &[
    "provider",
    "auto_start",
    "cloudflare_protocol",
    "direct_mode",
    "custom_public_url",
    "cloudflare_token",
    "clear_cloudflare_token",
    "frp_server_addr",
    "frp_server_port",
    "frp_remote_port",
    "frp_custom_domain",
    "frp_token",
    "clear_frp_token",
];

const START_FIELDS: &[&str] = &[
    "provider",
    "cloudflare_protocol",
    "direct_mode",
    "custom_public_url",
];
const INSTALL_FIELDS: &[&str] = &["binary"];
const MOBILE_LINK_FIELDS: &[&str] = &["label", "ttl_days", "url"];

const TAILSCALE_AUTH_WAIT_SECS: u64 = 12;

/// Host-provided async installer for `cloudflared` (legacy single-binary hook).
pub type CloudflaredInstaller =
    dyn Fn(u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

/// Host-provided async installer for remote-access binaries (`cloudflared`,
/// `tailscale` + `tailscaled`, `frpc`) through ToFu's shared outbound
/// `ResourceNetwork`.
pub type RemoteAccessInstaller =
    dyn Fn(RemoteAccessBinary, u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

struct ManagedChild {
    child: Child,
    temp_files: Vec<PathBuf>,
    reader_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ManagedChild {
    async fn stop(mut self) {
        for task in self.reader_tasks {
            task.abort();
        }
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.child.wait()).await;
        for file in self.temp_files {
            let _ = tokio::fs::remove_file(file).await;
        }
    }
}

struct SupervisorInner {
    snapshot: TunnelRuntimeSnapshot,
    logs: VecDeque<String>,
    managed: Option<ManagedChild>,
    tailscale_daemon: Option<ManagedChild>,
    tailscale_socket: Option<PathBuf>,
    tailscale_serve_configured: bool,
    generation: u64,
}

impl Default for SupervisorInner {
    fn default() -> Self {
        Self {
            snapshot: TunnelRuntimeSnapshot::default(),
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            managed: None,
            tailscale_daemon: None,
            tailscale_socket: None,
            tailscale_serve_configured: false,
            generation: 0,
        }
    }
}

/// Process-local supervisor for the active public tunnel child process and its
/// integration with [`ProtectedHosts`].
pub struct RemoteAccessSupervisor {
    local_port: AtomicU16,
    protected_hosts: ProtectedHosts,
    inner: Arc<Mutex<SupervisorInner>>,
    url_ready: Arc<Notify>,
}

impl RemoteAccessSupervisor {
    pub fn new(local_port: u16, protected_hosts: ProtectedHosts) -> Self {
        Self {
            local_port: AtomicU16::new(local_port),
            protected_hosts,
            inner: Arc::new(Mutex::new(SupervisorInner::default())),
            url_ready: Arc::new(Notify::new()),
        }
    }

    pub fn set_local_port(&self, port: u16) {
        if port > 0 {
            self.local_port.store(port, Ordering::Relaxed);
        }
    }

    pub fn local_port(&self) -> u16 {
        let port = self.local_port.load(Ordering::Relaxed);
        if port == 0 {
            15000
        } else {
            port
        }
    }

    pub fn protected_hosts(&self) -> &ProtectedHosts {
        &self.protected_hosts
    }

    pub async fn snapshot(&self) -> TunnelRuntimeSnapshot {
        self.snapshot_for_data_dir(None).await
    }

    pub async fn snapshot_for_data_dir(&self, data_dir: Option<&Path>) -> TunnelRuntimeSnapshot {
        let local_port = self.local_port();
        let (exited_child, exited_daemon, tailscale_check) = {
            let mut guard = self.inner.lock().await;
            let gen = guard.generation;
            let is_tailscale_auth = guard.snapshot.provider == TunnelProvider::Tailscale
                && matches!(
                    guard.snapshot.state,
                    TunnelState::NeedsAuth | TunnelState::Starting
                );

            let exited = match guard.managed.as_mut() {
                Some(m) => match m.child.try_wait() {
                    Ok(Some(status)) => {
                        if is_tailscale_auth && status.success() {
                            // `tailscale up` exits 0 once the user completes phone QR login.
                            let managed = guard.managed.take();
                            Some((managed, None, gen))
                        } else {
                            let managed = guard.managed.take();
                            Some((
                                managed,
                                Some(format!("Tunnel process exited ({status}).")),
                                gen,
                            ))
                        }
                    }
                    Ok(None) => None,
                    Err(err) => {
                        let managed = guard.managed.take();
                        Some((
                            managed,
                            Some(format!("Tunnel process status unavailable: {err}")),
                            gen,
                        ))
                    }
                },
                None => None,
            };

            let daemon_exited = match guard.tailscale_daemon.as_mut() {
                Some(d) => match d.child.try_wait() {
                    Ok(Some(status)) => {
                        let daemon = guard.tailscale_daemon.take();
                        guard.tailscale_serve_configured = false;
                        Some((
                            daemon,
                            format!("Managed tailscaled daemon exited ({status})."),
                            gen,
                        ))
                    }
                    Ok(None) => None,
                    Err(err) => {
                        let daemon = guard.tailscale_daemon.take();
                        guard.tailscale_serve_configured = false;
                        Some((
                            daemon,
                            format!("Managed tailscaled daemon status unavailable: {err}"),
                            gen,
                        ))
                    }
                },
                None => None,
            };

            let check_ts = if is_tailscale_auth {
                Some((
                    gen,
                    guard.tailscale_socket.clone(),
                    guard.tailscale_serve_configured,
                ))
            } else {
                None
            };

            (exited, daemon_exited, check_ts)
        };

        if let Some((managed, reason_opt, gen)) = exited_child {
            // Drain stderr/stdout readers briefly after process exit so final lines
            // (such as `quick tunnel provisioning failed with status 429`) are never
            // lost to an immediate task abort.
            if let Some(m) = managed {
                for mut task in m.reader_tasks {
                    let _ = tokio::time::timeout(Duration::from_millis(250), &mut task).await;
                    task.abort();
                }
                for file in m.temp_files {
                    let _ = tokio::fs::remove_file(file).await;
                }
            }
            if let Some(reason) = reason_opt {
                let mut guard = self.inner.lock().await;
                if guard.generation == gen {
                    guard.snapshot.state = TunnelState::Error;
                    if guard.snapshot.last_error_code.is_none() {
                        if let Some((code, msg)) = classify_tunnel_logs(
                            guard.snapshot.provider,
                            guard.logs.iter().map(String::as_str),
                        ) {
                            guard.snapshot.last_error_code = Some(code.to_owned());
                            guard.snapshot.last_error = Some(msg.to_owned());
                        } else if guard.snapshot.last_error.is_none() {
                            guard.snapshot.last_error = Some(reason);
                        }
                    }
                    guard.snapshot.public_url = None;
                    guard.snapshot.public_host = None;
                    self.protected_hosts.replace_single(None);
                }
            }
        }

        if let Some((daemon, reason, gen)) = exited_daemon {
            if let Some(d) = daemon {
                for mut task in d.reader_tasks {
                    let _ = tokio::time::timeout(Duration::from_millis(150), &mut task).await;
                    task.abort();
                }
                for file in d.temp_files {
                    let _ = tokio::fs::remove_file(file).await;
                }
            }
            let mut guard = self.inner.lock().await;
            if guard.generation == gen {
                guard.snapshot.state = TunnelState::Error;
                if guard.snapshot.last_error.is_none() {
                    guard.snapshot.last_error = Some(reason);
                }
                guard.snapshot.public_url = None;
                guard.snapshot.public_host = None;
                guard.snapshot.auth_url = None;
                guard.snapshot.auth_qr = None;
                self.protected_hosts.replace_single(None);
            }
        }

        if let (Some((gen, sock_opt, serve_done)), Some(dir)) = (tailscale_check, data_dir) {
            let probe = probe_tailscale(dir, local_port).await;
            if probe.running {
                if let Some(url) = probe.suggested_url.clone() {
                    if probe.managed_userspace && !serve_done {
                        if let Some(ts_bin) = find_binary(dir, "tailscale") {
                            let sock = sock_opt.unwrap_or_else(|| tailscale_socket_path(dir));
                            let serve_log =
                                configure_userspace_tailscale_serve(&ts_bin, &sock, local_port)
                                    .await;
                            if let Some(msg) = serve_log {
                                Self::push_log(&self.inner, gen, &msg).await;
                            }
                        }
                    }
                    let host = extract_host(&url);
                    let mut guard = self.inner.lock().await;
                    if guard.generation == gen {
                        self.register_tailscale_protected_hosts(&probe, host.as_deref());
                        guard.tailscale_serve_configured = true;
                        guard.snapshot.state = TunnelState::Running;
                        guard.snapshot.public_url = Some(url);
                        guard.snapshot.public_host = host;
                        guard.snapshot.auth_url = None;
                        guard.snapshot.auth_qr = None;
                        guard.snapshot.last_error = None;
                        guard.snapshot.last_error_code = None;
                    }
                }
            } else if let Some(auth_url) = probe.auth_url {
                let qr = qr_png_data_uri(&auth_url);
                let mut guard = self.inner.lock().await;
                if guard.generation == gen && guard.snapshot.state != TunnelState::Running {
                    guard.snapshot.state = TunnelState::NeedsAuth;
                    guard.snapshot.auth_url = Some(auth_url);
                    guard.snapshot.auth_qr = qr;
                }
            }
        }

        let guard = self.inner.lock().await;
        let mut snap = guard.snapshot.clone();
        snap.recent_logs = guard.logs.iter().cloned().collect();
        snap
    }

    fn register_tailscale_protected_hosts(
        &self,
        probe: &TailscaleProbe,
        primary_host: Option<&str>,
    ) {
        self.protected_hosts.replace_single(primary_host);
        if let Some(dns) = probe.dns_name.as_deref() {
            self.protected_hosts.insert(dns);
        }
        if let Some(ip) = probe.tailscale_ip.as_deref() {
            self.protected_hosts.insert(ip);
        }
    }

    /// Terminate the active child process (if any) without clearing the current
    /// error snapshot or diagnostic logs (used when stopping a 429-failed child
    /// so `cloudflared` cannot continue internal retry loops).
    async fn terminate_managed_child_preserve_state(&self) {
        let old = {
            let mut guard = self.inner.lock().await;
            guard.managed.take()
        };
        if let Some(child) = old {
            child.stop().await;
        }
    }

    pub async fn stop(&self) -> TunnelRuntimeSnapshot {
        let (old_child, old_daemon, old_sock) = {
            let mut guard = self.inner.lock().await;
            guard.generation = guard.generation.saturating_add(1);
            guard.snapshot.state = TunnelState::Stopped;
            guard.snapshot.public_url = None;
            guard.snapshot.public_host = None;
            guard.snapshot.started_at_ms = None;
            guard.snapshot.auth_url = None;
            guard.snapshot.auth_qr = None;
            guard.snapshot.last_error = None;
            guard.snapshot.last_error_code = None;
            guard.snapshot.egress_mode = None;
            guard.tailscale_serve_configured = false;
            self.protected_hosts.replace_single(None);
            (
                guard.managed.take(),
                guard.tailscale_daemon.take(),
                guard.tailscale_socket.take(),
            )
        };
        if let Some(child) = old_child {
            child.stop().await;
        }
        if let Some(daemon) = old_daemon {
            daemon.stop().await;
        }
        if let Some(sock) = old_sock {
            let _ = tokio::fs::remove_file(sock).await;
        }
        self.snapshot().await
    }

    async fn spawn_quick_tunnel_attempt(
        &self,
        bin: &Path,
        local_port: u16,
        protocol: CloudflareProtocol,
        proxy_url: Option<&str>,
        egress_mode: &'static str,
        prior_logs: Vec<String>,
    ) -> Result<TunnelRuntimeSnapshot, (StatusCode, &'static str, String)> {
        let mut cmd = Command::new(bin);
        cmd.args([
            "tunnel",
            "--no-autoupdate",
            "--protocol",
            protocol.as_str(),
            "--url",
            &format!("http://127.0.0.1:{local_port}"),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
        apply_tunnel_proxy_env(&mut cmd, proxy_url);

        let mut child = cmd.spawn().map_err(|err| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "tunnel_spawn_failed",
                format!("Failed to start cloudflared: {err}"),
            )
        })?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let generation = {
            let mut guard = self.inner.lock().await;
            guard.generation = guard.generation.saturating_add(1);
            guard.logs.clear();
            for line in prior_logs {
                if guard.logs.len() >= MAX_LOG_LINES {
                    guard.logs.pop_front();
                }
                guard.logs.push_back(line);
            }
            guard.snapshot = TunnelRuntimeSnapshot {
                state: TunnelState::Starting,
                provider: TunnelProvider::CloudflareQuick,
                public_url: None,
                public_host: None,
                started_at_ms: Some(now_millis()),
                auth_url: None,
                auth_qr: None,
                last_error: None,
                last_error_code: None,
                egress_mode: Some(egress_mode.to_owned()),
                recent_logs: Vec::new(),
            };
            guard.generation
        };

        let mut reader_tasks = Vec::new();
        for stream_opt in [
            stderr.map(|s| {
                Box::new(BufReader::new(s)) as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
            }),
            stdout.map(|s| {
                Box::new(BufReader::new(s)) as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
            }),
        ] {
            let Some(mut reader) = stream_opt else {
                continue;
            };
            let inner = Arc::clone(&self.inner);
            let protected = self.protected_hosts.clone();
            let ready = Arc::clone(&self.url_ready);
            reader_tasks.push(crate::spawn_task(async move {
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line).await {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let rate_limited = is_quick_tunnel_rate_limited(&line);
                            let url_opt = extract_trycloudflare_url(&line);
                            Self::push_log(&inner, generation, &line).await;
                            if let Some(url) = url_opt {
                                let host = extract_host(&url);
                                let mut guard = inner.lock().await;
                                if guard.generation == generation {
                                    protected.replace_single(host.as_deref());
                                    guard.snapshot.public_url = Some(url);
                                    guard.snapshot.public_host = host;
                                    guard.snapshot.state = TunnelState::Running;
                                    guard.snapshot.last_error = None;
                                    guard.snapshot.last_error_code = None;
                                    ready.notify_waiters();
                                }
                            } else if rate_limited {
                                let mut guard = inner.lock().await;
                                if guard.generation == generation
                                    && guard.snapshot.state != TunnelState::Running
                                {
                                    protected.replace_single(None);
                                    guard.snapshot.state = TunnelState::Error;
                                    guard.snapshot.public_url = None;
                                    guard.snapshot.public_host = None;
                                    guard.snapshot.last_error_code =
                                        Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED.to_owned());
                                    guard.snapshot.last_error =
                                        Some(QUICK_TUNNEL_RATE_LIMITED_DETAIL.to_owned());
                                    ready.notify_waiters();
                                }
                            }
                        }
                    }
                }
            }));
        }

        {
            let mut guard = self.inner.lock().await;
            guard.managed = Some(ManagedChild {
                child,
                temp_files: Vec::new(),
                reader_tasks,
            });
        }

        // Wait briefly for the live trycloudflare.com URL or an early error (e.g. 429).
        let deadline = tokio::time::Instant::now() + Duration::from_secs(QUICK_TUNNEL_WAIT_SECS);
        loop {
            let snap = self.snapshot().await;
            if snap.state != TunnelState::Starting {
                if snap.last_error_code.as_deref() == Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED) {
                    // Kill the child immediately so cloudflared cannot run internal
                    // 429 retry loops and worsen the IP rate limit.
                    self.terminate_managed_child_preserve_state().await;
                }
                return Ok(snap);
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(snap);
            }
            let _ = tokio::time::timeout(
                remaining.min(Duration::from_millis(500)),
                self.url_ready.notified(),
            )
            .await;
        }
    }

    async fn push_log(inner: &Arc<Mutex<SupervisorInner>>, generation: u64, raw: &str) {
        let line = scrub_log_line(raw);
        if line.is_empty() {
            return;
        }
        let mut guard = inner.lock().await;
        if guard.generation != generation {
            return;
        }
        if guard.logs.len() >= MAX_LOG_LINES {
            guard.logs.pop_front();
        }
        guard.logs.push_back(line);
    }

    async fn start_with_config(
        &self,
        routes: &NativeRoutes,
        owner: i64,
        cfg: &RemoteAccessConfig,
    ) -> Result<TunnelRuntimeSnapshot, (StatusCode, &'static str, String)> {
        // Stop any existing managed process first.
        let _ = self.stop().await;

        let local_port = self.local_port();
        let data_dir = routes.data_dir();
        let proxy_env = effective_outbound_proxy(&routes.config_dir());

        match cfg.provider {
            TunnelProvider::CustomUrl => {
                let raw = cfg.custom_public_url.as_deref().unwrap_or("");
                let url = normalize_public_url(raw)
                    .map_err(|e| (StatusCode::BAD_REQUEST, "invalid_public_url", e.to_owned()))?;
                let host = extract_host(&url);
                self.protected_hosts.replace_single(host.as_deref());
                let mut guard = self.inner.lock().await;
                guard.generation = guard.generation.saturating_add(1);
                guard.logs.clear();
                guard.snapshot = TunnelRuntimeSnapshot {
                    state: TunnelState::Running,
                    provider: TunnelProvider::CustomUrl,
                    public_url: Some(url),
                    public_host: host,
                    started_at_ms: Some(now_millis()),
                    auth_url: None,
                    auth_qr: None,
                    last_error: None,
                    last_error_code: None,
                    egress_mode: None,
                    recent_logs: Vec::new(),
                };
                Ok(guard.snapshot.clone())
            }
            TunnelProvider::Tailscale => {
                // 1. Reuse an already-running system (or managed) Tailscale session immediately.
                let probe = probe_tailscale(&data_dir, local_port).await;
                if probe.running {
                    let url = cfg
                        .custom_public_url
                        .as_deref()
                        .and_then(|u| normalize_public_url(u).ok())
                        .or_else(|| probe.suggested_url.clone())
                        .ok_or_else(|| {
                            (
                                StatusCode::BAD_REQUEST,
                                "tailscale_not_connected",
                                "Tailscale is running but has not assigned an address yet."
                                    .to_owned(),
                            )
                        })?;
                    let host = extract_host(&url);
                    self.register_tailscale_protected_hosts(&probe, host.as_deref());
                    let mut guard = self.inner.lock().await;
                    guard.generation = guard.generation.saturating_add(1);
                    guard.logs.clear();
                    guard.snapshot = TunnelRuntimeSnapshot {
                        state: TunnelState::Running,
                        provider: TunnelProvider::Tailscale,
                        public_url: Some(url),
                        public_host: host,
                        started_at_ms: Some(now_millis()),
                        auth_url: None,
                        auth_qr: None,
                        last_error: None,
                        last_error_code: None,
                        egress_mode: Some(if probe.managed_userspace {
                            "userspace".to_owned()
                        } else {
                            "system".to_owned()
                        }),
                        recent_logs: Vec::new(),
                    };
                    return Ok(guard.snapshot.clone());
                }

                // 2. Otherwise start ToFu's rootless userspace `tailscaled` + `tailscale up`
                //    so the user gets a scannable login QR code with zero manual terminal commands.
                let ts_bin = find_binary(&data_dir, "tailscale").ok_or_else(|| {
                    (
                        StatusCode::PRECONDITION_FAILED,
                        "tailscale_missing",
                        "Tailscale is not installed yet. Click 'Install & Start Tailscale' first."
                            .to_owned(),
                    )
                })?;
                let tsd_bin = find_binary(&data_dir, "tailscaled").ok_or_else(|| {
                    (
                        StatusCode::PRECONDITION_FAILED,
                        "tailscaled_missing",
                        "tailscaled daemon binary is missing. Click 'Install & Start Tailscale' to install official static binaries."
                            .to_owned(),
                    )
                })?;

                let state_dir = data_dir.join("runtime").join("tailscale");
                tokio::fs::create_dir_all(&state_dir).await.map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tunnel_runtime_file_failed",
                        format!("Failed to prepare Tailscale state dir: {e}"),
                    )
                })?;
                let sock_path = tailscale_socket_path(&data_dir);
                let _ = tokio::fs::remove_file(&sock_path).await;

                let mut daemon_cmd = Command::new(&tsd_bin);
                daemon_cmd
                    .arg("--tun=userspace-networking")
                    .arg(format!("--statedir={}", state_dir.display()))
                    .arg(format!("--socket={}", sock_path.display()))
                    .arg("--port=0")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                apply_tunnel_proxy_env(&mut daemon_cmd, proxy_env.as_deref());

                let mut daemon_child = daemon_cmd.spawn().map_err(|err| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tunnel_spawn_failed",
                        format!("Failed to start userspace tailscaled: {err}"),
                    )
                })?;
                let daemon_stderr = daemon_child.stderr.take();
                let daemon_stdout = daemon_child.stdout.take();

                let generation = {
                    let mut guard = self.inner.lock().await;
                    guard.generation = guard.generation.saturating_add(1);
                    guard.logs.clear();
                    guard.tailscale_socket = Some(sock_path.clone());
                    guard.tailscale_serve_configured = false;
                    guard.snapshot = TunnelRuntimeSnapshot {
                        state: TunnelState::Starting,
                        provider: TunnelProvider::Tailscale,
                        public_url: None,
                        public_host: None,
                        started_at_ms: Some(now_millis()),
                        auth_url: None,
                        auth_qr: None,
                        last_error: None,
                        last_error_code: None,
                        egress_mode: Some("userspace".to_owned()),
                        recent_logs: Vec::new(),
                    };
                    guard.generation
                };

                let mut daemon_readers = Vec::new();
                for stream_opt in [
                    daemon_stderr.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                    daemon_stdout.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                ] {
                    let Some(mut reader) = stream_opt else {
                        continue;
                    };
                    let inner = Arc::clone(&self.inner);
                    daemon_readers.push(crate::spawn_task(async move {
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => Self::push_log(&inner, generation, &line).await,
                            }
                        }
                    }));
                }

                {
                    let mut guard = self.inner.lock().await;
                    guard.tailscale_daemon = Some(ManagedChild {
                        child: daemon_child,
                        temp_files: Vec::new(),
                        reader_tasks: daemon_readers,
                    });
                }

                // Wait for the managed userspace socket to answer `tailscale status --json`.
                let sock_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
                let mut managed_probe = None;
                while tokio::time::Instant::now() < sock_deadline {
                    if let Some(p) =
                        probe_tailscale_with_socket(&ts_bin, Some(&sock_path), local_port, true)
                            .await
                    {
                        managed_probe = Some(p);
                        break;
                    }
                    // Bail early if daemon exited immediately.
                    let snap = self.snapshot_for_data_dir(None).await;
                    if snap.state == TunnelState::Error {
                        return Ok(snap);
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }

                // If managed tailscaled already holds a valid logged-in session, expose local port immediately!
                if let Some(ref p) = managed_probe {
                    if p.running {
                        if let Some(url) = cfg
                            .custom_public_url
                            .as_deref()
                            .and_then(|u| normalize_public_url(u).ok())
                            .or_else(|| p.suggested_url.clone())
                        {
                            if let Some(msg) =
                                configure_userspace_tailscale_serve(&ts_bin, &sock_path, local_port)
                                    .await
                            {
                                Self::push_log(&self.inner, generation, &msg).await;
                            }
                            let host = extract_host(&url);
                            let mut guard = self.inner.lock().await;
                            if guard.generation == generation {
                                self.register_tailscale_protected_hosts(p, host.as_deref());
                                guard.tailscale_serve_configured = true;
                                guard.snapshot.state = TunnelState::Running;
                                guard.snapshot.public_url = Some(url);
                                guard.snapshot.public_host = host;
                                guard.snapshot.auth_url = None;
                                guard.snapshot.auth_qr = None;
                                guard.snapshot.last_error = None;
                                guard.snapshot.last_error_code = None;
                            }
                            return Ok(self.snapshot_for_data_dir(Some(&data_dir)).await);
                        }
                    }
                }

                // Launch `tailscale --socket=... up --accept-dns=false --hostname=tofu-home`
                // to obtain an interactive QR login URL (or complete login if cached).
                let mut up_cmd = Command::new(&ts_bin);
                up_cmd
                    .arg(format!("--socket={}", sock_path.display()))
                    .args(["up", "--accept-dns=false", "--hostname=tofu-home"])
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                apply_tunnel_proxy_env(&mut up_cmd, proxy_env.as_deref());

                let mut up_child = up_cmd.spawn().map_err(|err| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tunnel_spawn_failed",
                        format!("Failed to run tailscale up: {err}"),
                    )
                })?;
                let up_stderr = up_child.stderr.take();
                let up_stdout = up_child.stdout.take();

                let mut up_readers = Vec::new();
                for stream_opt in [
                    up_stderr.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                    up_stdout.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                ] {
                    let Some(mut reader) = stream_opt else {
                        continue;
                    };
                    let inner = Arc::clone(&self.inner);
                    let ready = Arc::clone(&self.url_ready);
                    up_readers.push(crate::spawn_task(async move {
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let auth_url = extract_tailscale_auth_url(&line);
                                    Self::push_log(&inner, generation, &line).await;
                                    if let Some(url) = auth_url {
                                        let qr = qr_png_data_uri(&url);
                                        let mut guard = inner.lock().await;
                                        if guard.generation == generation
                                            && guard.snapshot.state != TunnelState::Running
                                        {
                                            guard.snapshot.state = TunnelState::NeedsAuth;
                                            guard.snapshot.auth_url = Some(url);
                                            guard.snapshot.auth_qr = qr;
                                            guard.snapshot.last_error = None;
                                            guard.snapshot.last_error_code = None;
                                            ready.notify_waiters();
                                        }
                                    }
                                }
                            }
                        }
                    }));
                }

                {
                    let mut guard = self.inner.lock().await;
                    guard.managed = Some(ManagedChild {
                        child: up_child,
                        temp_files: Vec::new(),
                        reader_tasks: up_readers,
                    });
                }

                // Wait briefly for the interactive Tailscale auth QR URL (or instant login).
                let deadline =
                    tokio::time::Instant::now() + Duration::from_secs(TAILSCALE_AUTH_WAIT_SECS);
                loop {
                    let snap = self.snapshot_for_data_dir(Some(&data_dir)).await;
                    if snap.state != TunnelState::Starting {
                        return Ok(snap);
                    }
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Ok(snap);
                    }
                    let _ = tokio::time::timeout(
                        remaining.min(Duration::from_millis(400)),
                        self.url_ready.notified(),
                    )
                    .await;
                }
            }
            TunnelProvider::CloudflareQuick => {
                let bin = find_binary(&data_dir, "cloudflared").ok_or_else(|| {
                    (
                        StatusCode::PRECONDITION_FAILED,
                        "cloudflared_missing",
                        "cloudflared is not installed yet. Click 'Install cloudflared' first."
                            .to_owned(),
                    )
                })?;

                // Smart proxy handling (respecting docs/NETWORK.md: 1 attempt per distinct egress
                // route, zero blind retry storms):
                // - If `direct_mode` is enabled, connect directly with all proxy env vars stripped.
                // - Otherwise, attempt through the configured/inherited outbound proxy first; if
                //   the shared proxy exit IP triggers Cloudflare's HTTP 429 rate limit, try once
                //   directly without proxy env. Stop immediately on any second failure.
                let first_proxy = if cfg.direct_mode {
                    None
                } else {
                    proxy_env.as_deref()
                };
                let first_egress = if first_proxy.is_some() {
                    "proxy"
                } else {
                    "direct"
                };
                let first_snap = self
                    .spawn_quick_tunnel_attempt(
                        &bin,
                        local_port,
                        cfg.cloudflare_protocol,
                        first_proxy,
                        first_egress,
                        Vec::new(),
                    )
                    .await?;

                if first_proxy.is_some()
                    && first_snap.state == TunnelState::Error
                    && first_snap.last_error_code.as_deref()
                        == Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED)
                {
                    let mut prior_logs = first_snap.recent_logs;
                    prior_logs.push(
                        "[tofu] Outbound proxy IP hit Cloudflare 429; trying direct egress once without proxy."
                            .to_owned(),
                    );
                    let _ = self.stop().await;
                    let fallback_snap = self
                        .spawn_quick_tunnel_attempt(
                            &bin,
                            local_port,
                            cfg.cloudflare_protocol,
                            None,
                            "direct_fallback",
                            prior_logs,
                        )
                        .await?;
                    if fallback_snap.state == TunnelState::Error
                        && fallback_snap.last_error_code.is_none()
                    {
                        // Preserve structured `quick_tunnel_rate_limited` root cause if the
                        // direct fallback was blocked by a local firewall after proxy 429.
                        let mut guard = self.inner.lock().await;
                        guard.snapshot.last_error_code =
                            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED.to_owned());
                        guard.snapshot.last_error =
                            Some(QUICK_TUNNEL_RATE_LIMITED_DETAIL.to_owned());
                        let mut snap = guard.snapshot.clone();
                        snap.recent_logs = guard.logs.iter().cloned().collect();
                        return Ok(snap);
                    }
                    return Ok(fallback_snap);
                }

                Ok(first_snap)
            }
            TunnelProvider::CloudflareNamed => {
                let bin = find_binary(&data_dir, "cloudflared").ok_or_else(|| {
                    (
                        StatusCode::PRECONDITION_FAILED,
                        "cloudflared_missing",
                        "cloudflared is not installed yet. Click 'Install cloudflared' first."
                            .to_owned(),
                    )
                })?;
                let sealed = cfg
                    .sealed_cloudflare_token
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            "cloudflare_token_missing",
                            "Save a Cloudflare Tunnel Token in configuration before starting Named Tunnel."
                                .to_owned(),
                        )
                    })?;
                let token = open_bound_secret(
                    &routes.config_dir(),
                    sealed,
                    SECRET_PURPOSE,
                    owner,
                    "cloudflare_token",
                )
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tunnel_secret_unavailable",
                        "Could not unseal the stored Cloudflare tunnel token.".to_owned(),
                    )
                })?;
                let public_url = cfg
                    .custom_public_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                    .map(normalize_public_url)
                    .transpose()
                    .map_err(|e| (StatusCode::BAD_REQUEST, "invalid_public_url", e.to_owned()))?;
                let token_file =
                    write_private_runtime_file(&data_dir, "cf-token", token.trim().as_bytes())
                        .await
                        .map_err(|e| {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "tunnel_runtime_file_failed",
                                e,
                            )
                        })?;

                let mut cmd = Command::new(&bin);
                cmd.args([
                    "tunnel",
                    "--no-autoupdate",
                    "--protocol",
                    cfg.cloudflare_protocol.as_str(),
                    "run",
                    "--token-file",
                ])
                .arg(&token_file)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
                apply_tunnel_proxy_env(&mut cmd, proxy_env.as_deref());

                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = tokio::fs::remove_file(&token_file).await;
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "tunnel_spawn_failed",
                            format!("Failed to start cloudflared named tunnel: {err}"),
                        ));
                    }
                };
                let stderr = child.stderr.take();
                let stdout = child.stdout.take();
                let host = public_url.as_deref().and_then(extract_host);
                self.protected_hosts.replace_single(host.as_deref());

                let generation = {
                    let mut guard = self.inner.lock().await;
                    guard.generation = guard.generation.saturating_add(1);
                    guard.logs.clear();
                    guard.snapshot = TunnelRuntimeSnapshot {
                        state: TunnelState::Running,
                        provider: TunnelProvider::CloudflareNamed,
                        public_url,
                        public_host: host,
                        started_at_ms: Some(now_millis()),
                        auth_url: None,
                        auth_qr: None,
                        last_error: None,
                        last_error_code: None,
                        egress_mode: Some(if proxy_env.is_some() {
                            "proxy".to_owned()
                        } else {
                            "direct".to_owned()
                        }),
                        recent_logs: Vec::new(),
                    };
                    guard.generation
                };

                let mut reader_tasks = Vec::new();
                for stream_opt in [
                    stderr.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                    stdout.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                ] {
                    let Some(mut reader) = stream_opt else {
                        continue;
                    };
                    let inner = Arc::clone(&self.inner);
                    reader_tasks.push(crate::spawn_task(async move {
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => Self::push_log(&inner, generation, &line).await,
                            }
                        }
                    }));
                }
                {
                    let mut guard = self.inner.lock().await;
                    guard.managed = Some(ManagedChild {
                        child,
                        temp_files: vec![token_file],
                        reader_tasks,
                    });
                }
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(self.snapshot().await)
            }
            TunnelProvider::Frp => {
                let bin = find_binary(&data_dir, "frpc").ok_or_else(|| {
                    (
                        StatusCode::PRECONDITION_FAILED,
                        "frpc_missing",
                        "frpc was not found in PATH, ~/.local/bin, or <data>/bin.".to_owned(),
                    )
                })?;
                let server_addr = cfg.frp_server_addr.as_deref().ok_or_else(|| {
                    (
                        StatusCode::BAD_REQUEST,
                        "frp_config_incomplete",
                        "FRP server address is required.".to_owned(),
                    )
                })?;
                let server_port = cfg.frp_server_port.unwrap_or(7000);
                let frp_token = match cfg.sealed_frp_token.as_deref().filter(|s| !s.is_empty()) {
                    Some(sealed) => Some(
                        open_bound_secret(
                            &routes.config_dir(),
                            sealed,
                            SECRET_PURPOSE,
                            owner,
                            "frp_token",
                        )
                        .map_err(|_| {
                            (
                                StatusCode::INTERNAL_SERVER_ERROR,
                                "tunnel_secret_unavailable",
                                "Could not unseal the stored FRP auth token.".to_owned(),
                            )
                        })?,
                    ),
                    None => None,
                };
                let toml = build_frpc_toml(
                    local_port,
                    server_addr,
                    server_port,
                    frp_token.as_deref(),
                    cfg.frp_custom_domain.as_deref(),
                    cfg.frp_remote_port,
                    "tofu-home",
                )
                .map_err(|e| (StatusCode::BAD_REQUEST, "invalid_frp_config", e.to_owned()))?;

                let derived_url = if let Some(u) = cfg
                    .custom_public_url
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(normalize_public_url(u).map_err(|e| {
                        (StatusCode::BAD_REQUEST, "invalid_public_url", e.to_owned())
                    })?)
                } else if let Some(domain) = cfg
                    .frp_custom_domain
                    .as_deref()
                    .filter(|s| !s.trim().is_empty())
                {
                    Some(format!("https://{domain}"))
                } else {
                    cfg.frp_remote_port
                        .map(|p| format!("http://{server_addr}:{p}"))
                };

                let cfg_file = write_private_runtime_file(&data_dir, "frpc.toml", toml.as_bytes())
                    .await
                    .map_err(|e| {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "tunnel_runtime_file_failed",
                            e,
                        )
                    })?;

                let mut cmd = Command::new(&bin);
                cmd.args(["-c"])
                    .arg(&cfg_file)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let mut child = match cmd.spawn() {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = tokio::fs::remove_file(&cfg_file).await;
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "tunnel_spawn_failed",
                            format!("Failed to start frpc: {err}"),
                        ));
                    }
                };
                let stderr = child.stderr.take();
                let stdout = child.stdout.take();
                let host = derived_url.as_deref().and_then(extract_host);
                self.protected_hosts.replace_single(host.as_deref());

                let generation = {
                    let mut guard = self.inner.lock().await;
                    guard.generation = guard.generation.saturating_add(1);
                    guard.logs.clear();
                    guard.snapshot = TunnelRuntimeSnapshot {
                        state: TunnelState::Running,
                        provider: TunnelProvider::Frp,
                        public_url: derived_url,
                        public_host: host,
                        started_at_ms: Some(now_millis()),
                        auth_url: None,
                        auth_qr: None,
                        last_error: None,
                        last_error_code: None,
                        egress_mode: None,
                        recent_logs: Vec::new(),
                    };
                    guard.generation
                };
                let mut reader_tasks = Vec::new();
                for stream_opt in [
                    stderr.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                    stdout.map(|s| {
                        Box::new(BufReader::new(s))
                            as Box<dyn tokio::io::AsyncBufRead + Unpin + Send>
                    }),
                ] {
                    let Some(mut reader) = stream_opt else {
                        continue;
                    };
                    let inner = Arc::clone(&self.inner);
                    reader_tasks.push(crate::spawn_task(async move {
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => Self::push_log(&inner, generation, &line).await,
                            }
                        }
                    }));
                }
                {
                    let mut guard = self.inner.lock().await;
                    guard.managed = Some(ManagedChild {
                        child,
                        temp_files: vec![cfg_file],
                        reader_tasks,
                    });
                }
                tokio::time::sleep(Duration::from_millis(600)).await;
                Ok(self.snapshot().await)
            }
        }
    }
}

fn apply_tunnel_proxy_env(cmd: &mut Command, proxy_url: Option<&str>) {
    // Always keep loopback direct so cloudflared reaches local tofu-server even under a proxy.
    cmd.env("NO_PROXY", "127.0.0.1,localhost,::1");
    cmd.env("no_proxy", "127.0.0.1,localhost,::1");
    // Always strip ALL_PROXY/all_proxy so Go's dialer never inherits an incompatible
    // socks5h:// or stale host proxy variable.
    cmd.env_remove("ALL_PROXY");
    cmd.env_remove("all_proxy");
    if let Some(proxy) = proxy_url {
        cmd.env("HTTPS_PROXY", proxy);
        cmd.env("https_proxy", proxy);
        cmd.env("HTTP_PROXY", proxy);
        cmd.env("http_proxy", proxy);
    } else {
        // Explicit direct egress: clear inherited proxy environment variables.
        cmd.env_remove("HTTPS_PROXY");
        cmd.env_remove("https_proxy");
        cmd.env_remove("HTTP_PROXY");
        cmd.env_remove("http_proxy");
    }
}

fn resolve_process_env_proxy() -> Option<String> {
    for key in [
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
        "ALL_PROXY",
        "all_proxy",
    ] {
        if let Ok(val) = std::env::var(key) {
            if let Some(normalized) = normalize_tunnel_proxy_url(&val) {
                return Some(normalized);
            }
        }
    }
    None
}

fn effective_outbound_proxy(config_dir: &Path) -> Option<String> {
    resolve_outbound_proxy(config_dir).or_else(resolve_process_env_proxy)
}

fn detect_lan_connect(local_port: u16) -> Option<Value> {
    let bind = std::env::var("TOFU_BIND_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("BIND_HOST").ok())
        .unwrap_or_else(|| "0.0.0.0".to_owned())
        .trim()
        .to_ascii_lowercase();
    if matches!(bind.as_str(), "127.0.0.1" | "localhost" | "::1") {
        return None;
    }
    let sock = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    sock.connect("8.8.8.8:80").ok()?;
    let ip = sock.local_addr().ok()?.ip();
    if ip.is_loopback() || ip.is_unspecified() {
        return None;
    }
    let url = format!("http://{ip}:{local_port}");
    let label = ip.to_string();
    let deep_link = build_app_deep_link(&url, &label);
    Some(json!({
        "url": url,
        "ip": label,
        "deep_link": deep_link,
        "web_qr": qr_png_data_uri(&url),
        "app_qr": qr_png_data_uri(&deep_link),
    }))
}

fn normalize_tunnel_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
        || trimmed.starts_with("socks5://")
    {
        return Some(trimmed.to_owned());
    }
    if let Some(rest) = trimmed.strip_prefix("socks5h://") {
        // Go's `net/http` proxy dialer (`cloudflared`) understands `socks5://`
        // (and performs remote DNS resolution for SOCKS5 dialers) but rejects `socks5h://`.
        return Some(format!("socks5://{rest}"));
    }
    None
}

fn resolve_outbound_proxy(config_dir: &Path) -> Option<String> {
    let saved = tofu_core_utils::server_config::read_saved(config_dir);
    if let Some(pool) = saved.get("proxy_pool").and_then(Value::as_array) {
        for entry in pool {
            let enabled = entry
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            if !enabled {
                continue;
            }
            if let Some(url) = entry
                .get("url")
                .and_then(Value::as_str)
                .and_then(normalize_tunnel_proxy_url)
            {
                return Some(url);
            }
        }
    }
    if let Some(cfg) = saved.get("proxy_config").and_then(Value::as_object) {
        if let Some(url) = cfg
            .get("url")
            .or_else(|| cfg.get("https_proxy"))
            .or_else(|| cfg.get("http_proxy"))
            .and_then(Value::as_str)
            .and_then(normalize_tunnel_proxy_url)
        {
            return Some(url);
        }
    }
    None
}

async fn write_private_runtime_file(
    data_dir: &Path,
    prefix: &str,
    content: &[u8],
) -> Result<PathBuf, String> {
    let dir = data_dir.join("runtime").join("remote-access");
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("Failed to prepare remote-access runtime dir: {e}"))?;
    let suffix = random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()));
    let path = dir.join(format!("{prefix}-{suffix}"));
    tokio::fs::write(&path, content)
        .await
        .map_err(|e| format!("Failed to write tunnel runtime file: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).await;
    }
    Ok(path)
}

pub fn find_binary(data_dir: &Path, name: &str) -> Option<PathBuf> {
    let candidates = [
        Some(data_dir.join("bin").join(name)),
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("bin").join(name)),
    ];
    for path in candidates.into_iter().flatten() {
        if path.is_file() {
            return Some(path);
        }
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn binary_status(data_dir: &Path, name: &str, auto_install: bool) -> BinaryStatus {
    match find_binary(data_dir, name) {
        Some(path) => BinaryStatus {
            installed: true,
            path: Some(path.to_string_lossy().into_owned()),
            version: None,
            auto_install_supported: auto_install,
        },
        None => BinaryStatus {
            installed: false,
            path: None,
            version: None,
            auto_install_supported: auto_install,
        },
    }
}

fn tailscale_socket_path(data_dir: &Path) -> PathBuf {
    let preferred = data_dir.join("runtime").join("tailscale").join("ts.sock");
    // Unix domain socket sun_path limit is 108 bytes on Linux (104 on macOS).
    if preferred.as_os_str().len() < 96 {
        preferred
    } else {
        let tag = &sha256_hex(preferred.to_string_lossy().as_bytes())[..12];
        std::env::temp_dir().join(format!("tofu-ts-{tag}.sock"))
    }
}

async fn configure_userspace_tailscale_serve(
    ts_bin: &Path,
    socket: &Path,
    local_port: u16,
) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(ts_bin)
            .arg(format!("--socket={}", socket.display()))
            .args([
                "serve",
                "--bg",
                &format!("--tcp={local_port}"),
                &format!("tcp://127.0.0.1:{local_port}"),
            ])
            .stdin(Stdio::null())
            .output(),
    )
    .await;
    match out {
        Ok(Ok(output)) if output.status.success() => Some(format!(
            "[tofu] Tailscale userspace TCP forward ready on port {local_port}."
        )),
        Ok(Ok(output)) => {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            Some(format!(
                "[tofu] Tailscale serve --tcp exited with {}: {err}",
                output.status
            ))
        }
        Ok(Err(err)) => Some(format!("[tofu] Tailscale serve spawn error: {err}")),
        Err(_) => Some("[tofu] Tailscale serve timed out.".to_owned()),
    }
}

async fn probe_tailscale_with_socket(
    bin: &Path,
    socket: Option<&Path>,
    local_port: u16,
    managed_userspace: bool,
) -> Option<TailscaleProbe> {
    let mut cmd = Command::new(bin);
    if let Some(sock) = socket {
        cmd.arg(format!("--socket={}", sock.display()));
    }
    cmd.args(["status", "--json"]).stdin(Stdio::null());
    let output = tokio::time::timeout(
        Duration::from_secs(TAILSCALE_PROBE_TIMEOUT_SECS),
        cmd.output(),
    )
    .await;
    let Ok(Ok(out)) = output else {
        return None;
    };
    let doc = serde_json::from_slice::<Value>(&out.stdout).ok()?;
    let backend_state = doc
        .get("BackendState")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let running = backend_state
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("Running"));
    let auth_url = doc
        .get("AuthURL")
        .and_then(Value::as_str)
        .and_then(extract_tailscale_auth_url);
    let self_node = doc.get("Self");
    let dns_name = self_node
        .and_then(|s| s.get("DNSName"))
        .and_then(Value::as_str)
        .map(|s| s.trim().trim_end_matches('.'))
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let tailscale_ip = self_node
        .and_then(|s| s.get("TailscaleIPs"))
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .find(|ip| !ip.contains(':'))
        })
        .map(ToOwned::to_owned);
    let suggested_url = if running {
        dns_name
            .as_deref()
            .map(|d| format!("http://{d}:{local_port}"))
            .or_else(|| {
                tailscale_ip
                    .as_deref()
                    .map(|ip| format!("http://{ip}:{local_port}"))
            })
    } else {
        None
    };
    Some(TailscaleProbe {
        installed: true,
        daemon_installed: true,
        running,
        managed_userspace,
        backend_state,
        auth_url,
        dns_name,
        tailscale_ip,
        suggested_url,
    })
}

async fn probe_tailscale(data_dir: &Path, local_port: u16) -> TailscaleProbe {
    let Some(bin) = find_binary(data_dir, "tailscale") else {
        return TailscaleProbe::default();
    };
    let daemon_installed = find_binary(data_dir, "tailscaled").is_some();

    // 1. Prefer an already-running system Tailscale daemon if present.
    let system_probe = probe_tailscale_with_socket(&bin, None, local_port, false).await;
    if let Some(ref sys) = system_probe {
        if sys.running {
            return sys.clone();
        }
    }

    // 2. Check ToFu's managed rootless userspace tailscaled socket if present.
    let managed_sock = tailscale_socket_path(data_dir);
    if managed_sock.exists() {
        if let Some(managed) =
            probe_tailscale_with_socket(&bin, Some(&managed_sock), local_port, true).await
        {
            return managed;
        }
    }

    // 3. Otherwise report system daemon state (if reachable) or installed-but-stopped.
    if let Some(sys) = system_probe {
        return sys;
    }

    TailscaleProbe {
        installed: true,
        daemon_installed,
        running: false,
        managed_userspace: false,
        ..Default::default()
    }
}

fn build_tailscale_app_qrs() -> Value {
    json!({
        "universal": {
            "url": TAILSCALE_DOWNLOAD_UNIVERSAL_URL,
            "qr": qr_png_data_uri(TAILSCALE_DOWNLOAD_UNIVERSAL_URL),
        },
        "ios": {
            "url": TAILSCALE_DOWNLOAD_IOS_URL,
            "qr": qr_png_data_uri(TAILSCALE_DOWNLOAD_IOS_URL),
        },
        "android": {
            "url": TAILSCALE_DOWNLOAD_ANDROID_URL,
            "qr": qr_png_data_uri(TAILSCALE_DOWNLOAD_ANDROID_URL),
        },
    })
}

async fn load_config(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<(RemoteAccessConfig, i64), RouteStorageError> {
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CONFIG_NAMESPACE.to_owned()),
    );
    request.insert("key".to_owned(), Value::String(owner.to_string()));
    request.insert("user_id".to_owned(), Value::from(owner));
    let row = routes.query("record.get", request).await?;
    if row.is_null() {
        return Ok((RemoteAccessConfig::default(), 0));
    }
    let version = row["version"].as_i64().unwrap_or(0);
    let cfg = serde_json::from_value(row["value"].clone()).unwrap_or_default();
    Ok((cfg, version))
}

async fn save_config(
    routes: &NativeRoutes,
    owner: i64,
    version: i64,
    cfg: &RemoteAccessConfig,
) -> Result<(), RouteStorageError> {
    let mut request = Map::new();
    request.insert(
        "namespace".to_owned(),
        Value::String(CONFIG_NAMESPACE.to_owned()),
    );
    request.insert("key".to_owned(), Value::String(owner.to_string()));
    request.insert("user_id".to_owned(), Value::from(owner));
    request.insert("expected_version".to_owned(), Value::from(version));
    request.insert(
        "value".to_owned(),
        serde_json::to_value(cfg).map_err(|_| {
            RouteStorageError::new(
                "database_internal",
                "Could not serialize remote access config",
                false,
                None,
                None,
            )
        })?,
    );
    routes.command("record.put", request, None).await?;
    Ok(())
}

async fn list_mobile_tokens(routes: &NativeRoutes, owner: i64, tenant_id: &str) -> Vec<Value> {
    let mut query = Map::new();
    query.insert("owner_user_id".to_owned(), Value::from(owner));
    query.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    query.insert("include_revoked".to_owned(), Value::Bool(false));
    let Ok(rows) = routes.query("credential.list", query).await else {
        return Vec::new();
    };
    let Some(arr) = rows.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for row in arr {
        let is_mobile = row
            .get("metadata")
            .and_then(|m| m.get("kind"))
            .and_then(Value::as_str)
            == Some("remote_access_mobile")
            || row
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| n.starts_with(MOBILE_TOKEN_PREFIX));
        if !is_mobile {
            continue;
        }
        out.push(json!({
            "id": row.get("id").cloned().unwrap_or(Value::Null),
            "name": row.get("name").cloned().unwrap_or(Value::Null),
            "prefix": row.get("prefix").cloned().unwrap_or(Value::Null),
            "created_at": row.get("created_at").cloned().unwrap_or(Value::Null),
            "expires_at": row.get("expires_at").cloned().unwrap_or(Value::Null),
            "last_used_at": row.get("last_used_at").cloned().unwrap_or(Value::Null),
        }));
    }
    out
}

pub(crate) struct RemoteAccessHubSummary {
    pub active: bool,
    pub state: TunnelState,
    pub provider: TunnelProvider,
    pub public_url: Option<String>,
    pub cloudflared_installed: bool,
    pub tailscale_running: bool,
}

pub(crate) async fn hub_summary(
    routes: &NativeRoutes,
    owner: i64,
) -> Result<RemoteAccessHubSummary, RouteStorageError> {
    let (cfg, _) = load_config(routes, owner).await?;
    let data_dir = routes.data_dir();
    let cloudflared_installed = find_binary(&data_dir, "cloudflared").is_some();
    let local_port = routes
        .remote_access_supervisor()
        .map(|s| s.local_port())
        .unwrap_or(15000);
    let runtime = match routes.remote_access_supervisor() {
        Some(sup) => sup.snapshot_for_data_dir(Some(&data_dir)).await,
        None => TunnelRuntimeSnapshot {
            provider: cfg.provider,
            ..Default::default()
        },
    };
    let tailscale = probe_tailscale(&data_dir, local_port).await;
    let public_url = runtime
        .public_url
        .clone()
        .or_else(|| {
            (cfg.provider == TunnelProvider::CustomUrl)
                .then(|| cfg.custom_public_url.clone())
                .flatten()
        })
        .or_else(|| {
            (cfg.provider == TunnelProvider::Tailscale)
                .then(|| tailscale.suggested_url.clone())
                .flatten()
        });
    let active = runtime.state == TunnelState::Running && public_url.is_some();
    Ok(RemoteAccessHubSummary {
        active,
        state: runtime.state,
        provider: if active || runtime.state == TunnelState::Starting {
            runtime.provider
        } else {
            cfg.provider
        },
        public_url,
        cloudflared_installed,
        tailscale_running: tailscale.running,
    })
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    (*method == Method::PUT && path == CONFIG_PATH)
        || (*method == Method::POST
            && matches!(
                path,
                INSTALL_PATH | START_PATH | STOP_PATH | MOBILE_LINK_PATH
            ))
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let is_read = matches!(*method, Method::GET | Method::HEAD) && path == STATUS_PATH;
    if !is_read && !claims_mutation(method, path) {
        return None;
    }
    Some(serve(routes, method, path, headers, body, principal, request_id).await)
}

fn no_store_ok(
    method: &Method,
    status: StatusCode,
    data: &Value,
    request_id: &str,
) -> Response<BoxBody> {
    v4_json_response_with_headers(
        method,
        status,
        data,
        request_id,
        Some("no-store"),
        &[(
            header::REFERRER_POLICY,
            HeaderValue::from_static("no-referrer"),
        )],
    )
}

fn build_app_deep_link(url: &str, name: &str) -> String {
    let pct = |s: &str| -> String {
        url::form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>()
    };
    format!("tofu://connect?url={}&name={}", pct(url), pct(name))
}

async fn serve(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(ctx) = principal.filter(|p| p.has_scope(ADMIN_SCOPE)) else {
        return v4_forbidden(
            method,
            "Remote access management requires administrator scope.",
            path,
            request_id,
        );
    };
    if *method == Method::HEAD {
        return no_store_ok(method, StatusCode::OK, &json!({}), request_id);
    }

    let tenant_id = tenant_id_str(principal);
    let data_dir = routes.data_dir();

    if path == STATUS_PATH && *method == Method::GET {
        let (cfg, _) = match load_config(routes, owner).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let local_port = routes
            .remote_access_supervisor()
            .map(|s| s.local_port())
            .unwrap_or(15000);
        let runtime = match routes.remote_access_supervisor() {
            Some(sup) => sup.snapshot_for_data_dir(Some(&data_dir)).await,
            None => TunnelRuntimeSnapshot {
                provider: cfg.provider,
                ..Default::default()
            },
        };
        let tailscale = probe_tailscale(&data_dir, local_port).await;
        let mobile_tokens = list_mobile_tokens(routes, owner, &tenant_id).await;
        let effective_url = runtime
            .public_url
            .clone()
            .or_else(|| {
                (cfg.provider == TunnelProvider::CustomUrl)
                    .then(|| cfg.custom_public_url.clone())
                    .flatten()
            })
            .or_else(|| {
                (cfg.provider == TunnelProvider::Tailscale)
                    .then(|| tailscale.suggested_url.clone())
                    .flatten()
            });
        let connect = effective_url.as_deref().map(|url| {
            let label = extract_host(url).unwrap_or_else(|| "Tofu".to_owned());
            let deep_link = build_app_deep_link(url, &label);
            let app_qr = qr_png_data_uri(&deep_link);
            let web_qr = qr_png_data_uri(url);
            json!({
                "url": url,
                "name": label,
                "deep_link": deep_link,
                "app_qr": app_qr,
                "web_qr": web_qr,
            })
        });
        let has_unified_installer = routes.remote_access_installer().is_some();
        let has_cf_installer = has_unified_installer || routes.cloudflared_installer().is_some();
        let cloudflared_auto =
            cloudflared_release_download(std::env::consts::OS, std::env::consts::ARCH).is_some()
                && has_cf_installer;
        let tailscale_auto = tailscale_static_arch(std::env::consts::OS, std::env::consts::ARCH)
            .is_some()
            && has_unified_installer;
        let frpc_auto = frpc_release_asset_suffix(std::env::consts::OS, std::env::consts::ARCH)
            .is_some()
            && has_unified_installer;
        let mut tailscale_bin_status = binary_status(&data_dir, "tailscale", tailscale_auto);
        if tailscale_bin_status.installed && !tailscale.running && !tailscale.daemon_installed {
            // System tailscaled is not running and tailscaled binary is absent: allow auto-install.
            tailscale_bin_status.installed = false;
        }
        let auth_mode = routes.auth_mode_state().mode.as_str();
        let owner_state = crate::routes::owner_auth::state(routes);
        let owner_email = match &owner_state {
            crate::routes::owner_auth::OwnerAuthState::Ready(record) => Some(record.email.as_str()),
            _ => None,
        };
        let owner_password_configured = owner_state.configured();
        let owner_password_invalid = matches!(
            owner_state,
            crate::routes::owner_auth::OwnerAuthState::Invalid(_)
        );
        let owner_setup_available = crate::routes::owner_auth::setup_available(routes, headers);
        let lan = detect_lan_connect(local_port);
        let proxy_configured = effective_outbound_proxy(&routes.config_dir()).is_some();
        let tailscale_app_qrs = build_tailscale_app_qrs();
        let data = json!({
            "config": cfg.to_public_view(),
            "runtime": runtime,
            "binaries": {
                "cloudflared": binary_status(&data_dir, "cloudflared", cloudflared_auto),
                "tailscale": tailscale_bin_status,
                "frpc": binary_status(&data_dir, "frpc", frpc_auto),
            },
            "tailscale": tailscale,
            "tailscale_app_qrs": tailscale_app_qrs,
            "lan": lan,
            "proxy_configured": proxy_configured,
            "local_port": local_port,
            "auth_mode": auth_mode,
            "tunnel_auth_enforced": true,
            "owner_email": owner_email,
            "owner_password_configured": owner_password_configured,
            "owner_password_invalid": owner_password_invalid,
            "owner_setup_available": owner_setup_available,
            "mobile_tokens": mobile_tokens,
            "connect": connect,
        });
        return no_store_ok(method, StatusCode::OK, &data, request_id);
    }

    if path == CONFIG_PATH && *method == Method::PUT {
        let parsed = match parse_json_body(body, headers, false, false, Some(CONFIG_FIELDS)) {
            Ok(map) => map,
            Err(detail) => return v4_bad_request(method, &detail, path, request_id),
        };
        let (mut cfg, version) = match load_config(routes, owner).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        if let Some(raw_p) = parsed.get("provider").and_then(Value::as_str) {
            let Some(p) = TunnelProvider::parse(raw_p) else {
                return v4_bad_request(method, "Unknown tunnel provider.", path, request_id);
            };
            cfg.provider = p;
        }
        if let Some(auto_start) = parsed.get("auto_start").and_then(Value::as_bool) {
            cfg.auto_start = auto_start;
        }
        if let Some(raw_proto) = parsed.get("cloudflare_protocol").and_then(Value::as_str) {
            let Some(proto) = CloudflareProtocol::parse(raw_proto) else {
                return v4_bad_request(
                    method,
                    "Unknown cloudflare_protocol (use http2, auto, or quic).",
                    path,
                    request_id,
                );
            };
            cfg.cloudflare_protocol = proto;
        }
        if let Some(direct_mode) = parsed.get("direct_mode").and_then(Value::as_bool) {
            cfg.direct_mode = direct_mode;
        }
        if let Some(val) = parsed.get("custom_public_url") {
            match val {
                Value::Null => cfg.custom_public_url = None,
                Value::String(s) if s.trim().is_empty() => cfg.custom_public_url = None,
                Value::String(s) => match normalize_public_url(s) {
                    Ok(u) => cfg.custom_public_url = Some(u),
                    Err(e) => return v4_bad_request(method, e, path, request_id),
                },
                _ => {
                    return v4_bad_request(
                        method,
                        "custom_public_url must be a string.",
                        path,
                        request_id,
                    )
                }
            }
        }
        if parsed
            .get("clear_cloudflare_token")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            cfg.sealed_cloudflare_token = None;
        } else if let Some(tok) = parsed
            .get("cloudflare_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match seal_bound_secret(
                &routes.config_dir(),
                tok,
                SECRET_PURPOSE,
                owner,
                "cloudflare_token",
            ) {
                Ok(sealed) => cfg.sealed_cloudflare_token = Some(sealed),
                Err(_) => {
                    return v4_internal_error(
                        method,
                        "Could not seal Cloudflare tunnel token.",
                        path,
                        request_id,
                    )
                }
            }
        }
        if let Some(val) = parsed.get("frp_server_addr") {
            match val {
                Value::Null => cfg.frp_server_addr = None,
                Value::String(s) if s.trim().is_empty() => cfg.frp_server_addr = None,
                Value::String(s) => match validate_hostname(s) {
                    Ok(h) => cfg.frp_server_addr = Some(h),
                    Err(e) => return v4_bad_request(method, e, path, request_id),
                },
                _ => {
                    return v4_bad_request(
                        method,
                        "frp_server_addr must be a string.",
                        path,
                        request_id,
                    )
                }
            }
        }
        if let Some(val) = parsed.get("frp_server_port") {
            match val {
                Value::Null => cfg.frp_server_port = None,
                Value::Number(n) => match n.as_u64().and_then(|v| u16::try_from(v).ok()) {
                    Some(p) if p > 0 => cfg.frp_server_port = Some(p),
                    _ => {
                        return v4_bad_request(
                            method,
                            "frp_server_port must be 1..=65535.",
                            path,
                            request_id,
                        )
                    }
                },
                _ => {
                    return v4_bad_request(
                        method,
                        "frp_server_port must be an integer.",
                        path,
                        request_id,
                    )
                }
            }
        }
        if let Some(val) = parsed.get("frp_remote_port") {
            match val {
                Value::Null => cfg.frp_remote_port = None,
                Value::Number(n) => match n.as_u64().and_then(|v| u16::try_from(v).ok()) {
                    Some(p) if p > 0 => cfg.frp_remote_port = Some(p),
                    _ => {
                        return v4_bad_request(
                            method,
                            "frp_remote_port must be 1..=65535.",
                            path,
                            request_id,
                        )
                    }
                },
                _ => {
                    return v4_bad_request(
                        method,
                        "frp_remote_port must be an integer.",
                        path,
                        request_id,
                    )
                }
            }
        }
        if let Some(val) = parsed.get("frp_custom_domain") {
            match val {
                Value::Null => cfg.frp_custom_domain = None,
                Value::String(s) if s.trim().is_empty() => cfg.frp_custom_domain = None,
                Value::String(s) => match validate_hostname(s) {
                    Ok(h) => cfg.frp_custom_domain = Some(h),
                    Err(e) => return v4_bad_request(method, e, path, request_id),
                },
                _ => {
                    return v4_bad_request(
                        method,
                        "frp_custom_domain must be a string.",
                        path,
                        request_id,
                    )
                }
            }
        }
        if parsed
            .get("clear_frp_token")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            cfg.sealed_frp_token = None;
        } else if let Some(tok) = parsed
            .get("frp_token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match seal_bound_secret(
                &routes.config_dir(),
                tok,
                SECRET_PURPOSE,
                owner,
                "frp_token",
            ) {
                Ok(sealed) => cfg.sealed_frp_token = Some(sealed),
                Err(_) => {
                    return v4_internal_error(method, "Could not seal FRP token.", path, request_id)
                }
            }
        }

        cfg.updated_at_ms = now_millis();
        if let Err(err) = save_config(routes, owner, version, &cfg).await {
            return v4_storage_problem(method, &err, path, request_id, false);
        }
        routes.notify_devices_changed(owner);
        return no_store_ok(
            method,
            StatusCode::OK,
            &json!({ "config": cfg.to_public_view() }),
            request_id,
        );
    }

    if path == INSTALL_PATH && *method == Method::POST {
        let parsed = if body.is_empty() {
            Map::new()
        } else {
            match parse_json_body(body, headers, true, true, Some(INSTALL_FIELDS)) {
                Ok(map) => map,
                Err(detail) => return v4_bad_request(method, &detail, path, request_id),
            }
        };
        let binary = match parsed.get("binary").and_then(Value::as_str) {
            None => RemoteAccessBinary::Cloudflared,
            Some(raw) => match RemoteAccessBinary::parse(raw) {
                Some(b) => b,
                None => {
                    return v4_bad_request(
                        method,
                        "Unknown binary (use cloudflared, tailscale, or frpc).",
                        path,
                        request_id,
                    );
                }
            },
        };
        let result = if let Some(installer) = routes.remote_access_installer() {
            installer(binary, owner as u64).await
        } else if binary == RemoteAccessBinary::Cloudflared {
            let Some(installer) = routes.cloudflared_installer() else {
                return v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "installer_unavailable",
                    "Automatic binary installation is unavailable on this host.",
                    path,
                    request_id,
                );
            };
            installer(owner as u64).await
        } else {
            return v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "installer_unavailable",
                &format!(
                    "Automatic {} installation is unavailable on this host.",
                    binary.as_str()
                ),
                path,
                request_id,
            );
        };
        routes.notify_devices_changed(owner);
        return no_store_ok(method, StatusCode::OK, &result, request_id);
    }

    if path == START_PATH && *method == Method::POST {
        let Some(sup) = routes.remote_access_supervisor() else {
            return v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "supervisor_unavailable",
                "Remote access tunnel supervisor is unavailable on this host.",
                path,
                request_id,
            );
        };
        let parsed = if body.is_empty() {
            Map::new()
        } else {
            match parse_json_body(body, headers, true, true, Some(START_FIELDS)) {
                Ok(map) => map,
                Err(detail) => return v4_bad_request(method, &detail, path, request_id),
            }
        };
        let (mut cfg, version) = match load_config(routes, owner).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let mut changed = false;
        if let Some(raw_p) = parsed.get("provider").and_then(Value::as_str) {
            let Some(p) = TunnelProvider::parse(raw_p) else {
                return v4_bad_request(method, "Unknown tunnel provider.", path, request_id);
            };
            if cfg.provider != p {
                cfg.provider = p;
                changed = true;
            }
        }
        if let Some(raw_proto) = parsed.get("cloudflare_protocol").and_then(Value::as_str) {
            let Some(proto) = CloudflareProtocol::parse(raw_proto) else {
                return v4_bad_request(method, "Unknown cloudflare_protocol.", path, request_id);
            };
            if cfg.cloudflare_protocol != proto {
                cfg.cloudflare_protocol = proto;
                changed = true;
            }
        }
        if let Some(direct_mode) = parsed.get("direct_mode").and_then(Value::as_bool) {
            if cfg.direct_mode != direct_mode {
                cfg.direct_mode = direct_mode;
                changed = true;
            }
        }
        if let Some(raw_u) = parsed
            .get("custom_public_url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            match normalize_public_url(raw_u) {
                Ok(u) => {
                    cfg.custom_public_url = Some(u);
                    changed = true;
                }
                Err(e) => return v4_bad_request(method, e, path, request_id),
            }
        }
        if changed {
            cfg.updated_at_ms = now_millis();
            if let Err(err) = save_config(routes, owner, version, &cfg).await {
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        }
        match sup.start_with_config(routes, owner, &cfg).await {
            Ok(runtime) => {
                routes.notify_devices_changed(owner);
                let connect = runtime.public_url.as_deref().map(|url| {
                    let label = extract_host(url).unwrap_or_else(|| "Tofu".to_owned());
                    let deep_link = build_app_deep_link(url, &label);
                    json!({
                        "url": url,
                        "name": label,
                        "deep_link": deep_link,
                        "app_qr": qr_png_data_uri(&deep_link),
                        "web_qr": qr_png_data_uri(url),
                    })
                });
                return no_store_ok(
                    method,
                    StatusCode::OK,
                    &json!({
                        "config": cfg.to_public_view(),
                        "runtime": runtime,
                        "connect": connect,
                    }),
                    request_id,
                );
            }
            Err((status, code, detail)) => {
                return v4_problem_with_code(method, status, code, &detail, path, request_id);
            }
        }
    }

    if path == STOP_PATH && *method == Method::POST {
        let Some(sup) = routes.remote_access_supervisor() else {
            return no_store_ok(
                method,
                StatusCode::OK,
                &json!({ "runtime": TunnelRuntimeSnapshot::default() }),
                request_id,
            );
        };
        let runtime = sup.stop().await;
        routes.notify_devices_changed(owner);
        return no_store_ok(
            method,
            StatusCode::OK,
            &json!({ "runtime": runtime }),
            request_id,
        );
    }

    if path == MOBILE_LINK_PATH && *method == Method::POST {
        let parsed = if body.is_empty() {
            Map::new()
        } else {
            match parse_json_body(body, headers, true, true, Some(MOBILE_LINK_FIELDS)) {
                Ok(map) => map,
                Err(detail) => return v4_bad_request(method, &detail, path, request_id),
            }
        };
        let (cfg, _) = match load_config(routes, owner).await {
            Ok(v) => v,
            Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
        };
        let runtime_url = match routes.remote_access_supervisor() {
            Some(sup) => sup.snapshot().await.public_url,
            None => None,
        };
        let explicit_url = parsed
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(normalize_public_url)
            .transpose();
        let local_port = routes
            .remote_access_supervisor()
            .map(|s| s.local_port())
            .unwrap_or(15000);
        let target_url = match explicit_url {
            Ok(Some(u)) => u,
            Ok(None) => {
                let frp_fallback = (cfg.provider == TunnelProvider::Frp).then(|| {
                    if let Some(domain) = cfg
                        .frp_custom_domain
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                    {
                        Some(format!("https://{domain}"))
                    } else if let (Some(addr), Some(port)) =
                        (cfg.frp_server_addr.as_deref(), cfg.frp_remote_port)
                    {
                        Some(format!("http://{addr}:{port}"))
                    } else {
                        None
                    }
                });
                let candidate = match runtime_url
                    .or(cfg.custom_public_url)
                    .or_else(|| frp_fallback.flatten())
                {
                    Some(u) => Some(u),
                    None => probe_tailscale(&data_dir, local_port).await.suggested_url,
                };
                match candidate {
                    Some(u) => u,
                    None => {
                        return v4_bad_request(
                            method,
                            "Start a public tunnel or configure a public URL before generating a mobile login QR.",
                            path,
                            request_id,
                        )
                    }
                }
            }
            Err(e) => return v4_bad_request(method, e, path, request_id),
        };
        let ttl_days = parsed
            .get("ttl_days")
            .and_then(Value::as_i64)
            .unwrap_or(30)
            .clamp(1, 365);
        let label = parsed
            .get("label")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(48).collect::<String>())
            .unwrap_or_else(|| "Phone".to_owned());

        let token_rand = match random_hex(16) {
            Ok(hex) => hex,
            Err(msg) => return v4_internal_error(method, &msg, path, request_id),
        };
        let key_rand = match random_hex(8) {
            Ok(hex) => hex,
            Err(msg) => return v4_internal_error(method, &msg, path, request_id),
        };
        let plaintext = format!("tofu_admin_{token_rand}");
        let prefix = plaintext[..TOKEN_PREFIX_DISPLAY_LEN].to_owned();
        let key_id = format!("k_{key_rand}");
        let secret_hash = sha256_hex(plaintext.as_bytes());
        let now_sec = now_seconds();
        let expires_at = now_sec + (ttl_days as f64) * 86_400.0;
        let scopes: Vec<Value> = ALL_SCOPES
            .iter()
            .map(|s| Value::String((*s).to_owned()))
            .collect();
        let cred_name = format!("{MOBILE_TOKEN_PREFIX} · {label}");
        let account_user_id = if ctx.account_user_id.trim().is_empty() {
            owner.to_string()
        } else {
            ctx.account_user_id.clone()
        };

        let mut payload = Map::new();
        payload.insert("owner_user_id".to_owned(), Value::from(owner));
        payload.insert("tenant_id".to_owned(), Value::String(tenant_id.clone()));
        payload.insert("credential_id".to_owned(), Value::String(key_id.clone()));
        payload.insert("account_user_id".to_owned(), Value::String(account_user_id));
        payload.insert("name".to_owned(), Value::String(cred_name.clone()));
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("secret_hash".to_owned(), Value::String(secret_hash));
        payload.insert("scopes".to_owned(), Value::Array(scopes));
        payload.insert("rate_limit_rpm".to_owned(), Value::from(0));
        payload.insert("rate_limit_tpd".to_owned(), Value::from(0));
        payload.insert("created_at".to_owned(), Value::from(now_sec));
        payload.insert("expires_at".to_owned(), Value::from(expires_at));
        payload.insert(
            "metadata".to_owned(),
            json!({
                "kind": "remote_access_mobile",
                "label": label,
                "public_host": extract_host(&target_url),
            }),
        );

        if let Err(err) = routes
            .command(
                "credential.create",
                payload,
                Some(format!("credential.create:{key_id}")),
            )
            .await
        {
            return v4_storage_problem(method, &err, path, request_id, false);
        }

        let base_url = target_url.trim_end_matches('/');
        let login_url = format!("{base_url}/?token={plaintext}");
        let host_label = extract_host(base_url).unwrap_or_else(|| "Tofu".to_owned());
        let app_deep_link = build_app_deep_link(base_url, &host_label);
        let login_qr = qr_png_data_uri(&login_url);
        let app_qr = qr_png_data_uri(&app_deep_link);

        return no_store_ok(
            method,
            StatusCode::CREATED,
            &json!({
                "credential_id": key_id,
                "credential_name": cred_name,
                "credential_prefix": prefix,
                "expires_at": expires_at,
                "url": base_url,
                "login_url": login_url,
                "login_qr": login_qr,
                "app_deep_link": app_deep_link,
                "app_qr": app_qr,
            }),
            request_id,
        );
    }

    v4_bad_request(
        method,
        "Unsupported remote access operation.",
        path,
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::Arc;

    struct NoopStore;
    impl ApiStoragePort for NoopStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(json!({}))
        }
    }

    #[cfg(unix)]
    fn write_exec_script(path: &Path, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent).unwrap();
        let staged = parent.join(format!(
            ".{}.tmp",
            path.file_name().unwrap().to_string_lossy()
        ));
        std::fs::write(&staged, script).unwrap();
        std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_file(path);
        std::fs::rename(&staged, path).unwrap();
    }

    #[test]
    fn tunnel_proxy_normalizes_socks5h_and_keeps_http_socks5() {
        assert_eq!(
            normalize_tunnel_proxy_url("  http://127.0.0.1:7890  ").as_deref(),
            Some("http://127.0.0.1:7890")
        );
        assert_eq!(
            normalize_tunnel_proxy_url("socks5h://127.0.0.1:7891").as_deref(),
            Some("socks5://127.0.0.1:7891")
        );
        assert_eq!(
            normalize_tunnel_proxy_url("socks5://127.0.0.1:7891").as_deref(),
            Some("socks5://127.0.0.1:7891")
        );
        assert_eq!(normalize_tunnel_proxy_url("ftp://127.0.0.1:21"), None);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quick_tunnel_429_via_proxy_falls_back_once_direct_and_stops_on_double_429() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let config_dir = data_dir.join("config");
        std::fs::create_dir_all(&config_dir).unwrap();
        std::fs::write(
            config_dir.join("server_config.json"),
            serde_json::to_vec(&json!({
                "proxy_pool": [{ "enabled": true, "url": "http://127.0.0.1:7890" }]
            }))
            .unwrap(),
        )
        .unwrap();

        let count_file = tmp.path().join("calls.log");
        let mode_file = tmp.path().join("mode.txt");
        std::fs::write(&mode_file, "fallback_succeeds").unwrap();
        let fake_cf = data_dir.join("bin").join("cloudflared");
        write_exec_script(
            &fake_cf,
            &format!(
                "#!/bin/sh\necho \"proxy=${{HTTPS_PROXY:-NONE}}\" >> \"{count}\"\nMODE=$(cat \"{mode}\")\nif [ \"$MODE\" = \"always_429\" ] || [ -n \"$HTTPS_PROXY\" ]; then\n  echo '2026-12-16T14:26:09Z INF Requesting new quick Tunnel on trycloudflare.com...' >&2\n  echo 'quick tunnel provisioning failed with status 429' >&2\n  exit 1\nfi\necho '2026-12-16T14:26:10Z INF |  https://direct-win-42ab.trycloudflare.com  |' >&2\nsleep 30\n",
                count = count_file.display(),
                mode = mode_file.display(),
            ),
        );

        let protected = ProtectedHosts::default();
        let sup = RemoteAccessSupervisor::new(15000, protected.clone());
        let routes = NativeRoutes::with_store(Arc::new(NoopStore)).with_data_dir(&data_dir);
        let cfg = RemoteAccessConfig {
            provider: TunnelProvider::CloudflareQuick,
            direct_mode: false,
            ..Default::default()
        };

        let snap = sup.start_with_config(&routes, 1, &cfg).await.unwrap();
        assert_eq!(snap.state, TunnelState::Running, "snap={snap:?}");
        assert_eq!(
            snap.public_url.as_deref(),
            Some("https://direct-win-42ab.trycloudflare.com")
        );
        assert_eq!(snap.egress_mode.as_deref(), Some("direct_fallback"));
        assert!(snap.last_error.is_none());
        assert!(snap.last_error_code.is_none());
        assert!(protected.contains("direct-win-42ab.trycloudflare.com"));
        let calls = std::fs::read_to_string(&count_file).unwrap();
        let call_lines: Vec<&str> = calls.lines().collect();
        assert_eq!(
            call_lines,
            vec!["proxy=http://127.0.0.1:7890", "proxy=NONE"]
        );
        let _ = sup.stop().await;

        // Scenario 2: Both proxy and direct hit 429 -> structured error code, exact 2 attempts (zero retry storm).
        std::fs::remove_file(&count_file).unwrap();
        std::fs::write(&mode_file, "always_429").unwrap();
        let snap2 = sup.start_with_config(&routes, 1, &cfg).await.unwrap();
        assert_eq!(snap2.state, TunnelState::Error);
        assert_eq!(
            snap2.last_error_code.as_deref(),
            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED)
        );
        assert_eq!(snap2.egress_mode.as_deref(), Some("direct_fallback"));
        let calls2 = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(
            calls2.lines().collect::<Vec<_>>(),
            vec!["proxy=http://127.0.0.1:7890", "proxy=NONE"]
        );

        // Scenario 3: explicit `direct_mode: true` bypasses proxy immediately and makes only 1 attempt.
        std::fs::remove_file(&count_file).unwrap();
        let direct_cfg = RemoteAccessConfig {
            provider: TunnelProvider::CloudflareQuick,
            direct_mode: true,
            ..Default::default()
        };
        let snap3 = sup
            .start_with_config(&routes, 1, &direct_cfg)
            .await
            .unwrap();
        assert_eq!(snap3.state, TunnelState::Error);
        assert_eq!(
            snap3.last_error_code.as_deref(),
            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED)
        );
        assert_eq!(snap3.egress_mode.as_deref(), Some("direct"));
        let calls3 = std::fs::read_to_string(&count_file).unwrap();
        assert_eq!(calls3.lines().collect::<Vec<_>>(), vec!["proxy=NONE"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rootless_userspace_tailscale_emits_auth_qr_then_transitions_to_running_and_serves() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();
        let flag_file = tmp.path().join("ts_authed");
        let serve_log = tmp.path().join("ts_serve.log");

        let fake_tsd = data_dir.join("bin").join("tailscaled");
        write_exec_script(
            &fake_tsd,
            "#!/bin/sh\nSOCK=\"\"\nfor arg in \"$@\"; do\n  case \"$arg\" in --socket=*) SOCK=\"${arg#--socket=}\" ;; esac\ndone\n[ -n \"$SOCK\" ] && touch \"$SOCK\"\nsleep 30\n",
        );

        let fake_ts = data_dir.join("bin").join("tailscale");
        write_exec_script(
            &fake_ts,
            &format!(
                "#!/bin/sh\nSOCK=\"\"\nCMD=\"\"\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    --socket=*) SOCK=\"${{arg#--socket=}}\" ;;\n    status|up|serve) if [ -z \"$CMD\" ]; then CMD=\"$arg\"; fi ;;\n  esac\ndone\nif [ -z \"$SOCK\" ]; then exit 1; fi\ncase \"$CMD\" in\n  status)\n    if [ -f \"{flag}\" ]; then\n      echo '{{\"BackendState\":\"Running\",\"Self\":{{\"DNSName\":\"tofu-home.tailnet.ts.net.\",\"TailscaleIPs\":[\"100.64.9.9\"]}}}}'\n    else\n      echo '{{\"BackendState\":\"NeedsLogin\",\"AuthURL\":\"https://login.tailscale.com/a/testqr99\"}}'\n    fi\n    ;;\n  up)\n    echo 'To authenticate, visit:' >&2\n    echo '  https://login.tailscale.com/a/testqr99' >&2\n    while [ ! -f \"{flag}\" ]; do sleep 0.05; done\n    exit 0\n    ;;\n  serve)\n    echo \"$@\" >> \"{serve}\"\n    exit 0\n    ;;\nesac\n",
                flag = flag_file.display(),
                serve = serve_log.display(),
            ),
        );

        let protected = ProtectedHosts::default();
        let sup = RemoteAccessSupervisor::new(15000, protected.clone());
        let routes = NativeRoutes::with_store(Arc::new(NoopStore)).with_data_dir(&data_dir);
        let cfg = RemoteAccessConfig {
            provider: TunnelProvider::Tailscale,
            ..Default::default()
        };

        // 1. First start launches rootless userspace tailscaled + tailscale up -> NeedsAuth + PNG QR!
        let snap1 = sup.start_with_config(&routes, 1, &cfg).await.unwrap();
        assert_eq!(snap1.state, TunnelState::NeedsAuth, "snap1={snap1:?}");
        assert_eq!(
            snap1.auth_url.as_deref(),
            Some("https://login.tailscale.com/a/testqr99")
        );
        assert!(snap1
            .auth_qr
            .as_deref()
            .is_some_and(|qr| qr.starts_with("data:image/png;base64,")));

        // 2. Simulate user approving Tailscale login on phone -> snapshot transitions to Running + configures serve!
        std::fs::write(&flag_file, b"ok").unwrap();
        tokio::time::sleep(Duration::from_millis(120)).await;
        let snap2 = sup.snapshot_for_data_dir(Some(&data_dir)).await;
        assert_eq!(snap2.state, TunnelState::Running, "snap2={snap2:?}");
        assert_eq!(
            snap2.public_url.as_deref(),
            Some("http://tofu-home.tailnet.ts.net:15000")
        );
        assert!(snap2.auth_url.is_none());
        assert!(protected.contains("tofu-home.tailnet.ts.net"));
        assert!(protected.contains("100.64.9.9"));
        let serve_calls = std::fs::read_to_string(&serve_log).unwrap();
        assert!(
            serve_calls.contains("--tcp=15000") && serve_calls.contains("tcp://127.0.0.1:15000"),
            "unexpected serve args: {serve_calls}"
        );

        let stopped = sup.stop().await;
        assert_eq!(stopped.state, TunnelState::Stopped);
    }
}
