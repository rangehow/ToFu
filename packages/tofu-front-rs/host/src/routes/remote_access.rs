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
pub use tofu_resource_fabric::remote_access::cloudflared_release_download;
use tofu_resource_fabric::remote_access::{
    build_frpc_toml, extract_host, extract_trycloudflare_url, normalize_public_url, scrub_log_line,
    validate_hostname, BinaryStatus, CloudflareProtocol, RemoteAccessConfig, TailscaleProbe,
    TunnelProvider, TunnelRuntimeSnapshot, TunnelState, CONFIG_NAMESPACE, MOBILE_TOKEN_PREFIX,
    SECRET_PURPOSE,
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

const START_FIELDS: &[&str] = &["provider", "cloudflare_protocol", "custom_public_url"];
const MOBILE_LINK_FIELDS: &[&str] = &["label", "ttl_days", "url"];

/// Host-provided async installer for `cloudflared` using ToFu's shared outbound
/// `ResourceNetwork` (so campus proxies work during binary installation).
pub type CloudflaredInstaller =
    dyn Fn(u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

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
    generation: u64,
}

impl Default for SupervisorInner {
    fn default() -> Self {
        Self {
            snapshot: TunnelRuntimeSnapshot::default(),
            logs: VecDeque::with_capacity(MAX_LOG_LINES),
            managed: None,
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
        let mut guard = self.inner.lock().await;
        // Reconcile child exit honestly if the subprocess died asynchronously.
        let exited = match guard.managed.as_mut() {
            Some(m) => match m.child.try_wait() {
                Ok(Some(status)) => Some(format!("Tunnel process exited ({status}).")),
                Ok(None) => None,
                Err(err) => Some(format!("Tunnel process status unavailable: {err}")),
            },
            None => None,
        };
        if let Some(reason) = exited {
            if let Some(m) = guard.managed.take() {
                for task in m.reader_tasks {
                    task.abort();
                }
                for file in m.temp_files {
                    let _ = std::fs::remove_file(file);
                }
            }
            guard.snapshot.state = TunnelState::Error;
            guard.snapshot.last_error = Some(reason);
            guard.snapshot.public_url = None;
            guard.snapshot.public_host = None;
            self.protected_hosts.replace_single(None);
        }
        let mut snap = guard.snapshot.clone();
        snap.recent_logs = guard.logs.iter().cloned().collect();
        snap
    }

    pub async fn stop(&self) -> TunnelRuntimeSnapshot {
        let old = {
            let mut guard = self.inner.lock().await;
            guard.generation = guard.generation.saturating_add(1);
            guard.snapshot.state = TunnelState::Stopped;
            guard.snapshot.public_url = None;
            guard.snapshot.public_host = None;
            guard.snapshot.started_at_ms = None;
            guard.snapshot.last_error = None;
            self.protected_hosts.replace_single(None);
            guard.managed.take()
        };
        if let Some(child) = old {
            child.stop().await;
        }
        self.snapshot().await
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
        let proxy_env = resolve_outbound_proxy(&routes.config_dir());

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
                    last_error: None,
                    recent_logs: Vec::new(),
                };
                Ok(guard.snapshot.clone())
            }
            TunnelProvider::Tailscale => {
                let probe = probe_tailscale(local_port).await;
                if !probe.installed {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "tailscale_not_installed",
                        "Tailscale CLI was not found on this host. Install Tailscale or switch to Cloudflare Quick Tunnel."
                            .to_owned(),
                    ));
                }
                let url = cfg
                    .custom_public_url
                    .as_deref()
                    .and_then(|u| normalize_public_url(u).ok())
                    .or(probe.suggested_url)
                    .ok_or_else(|| {
                        (
                            StatusCode::BAD_REQUEST,
                            "tailscale_not_connected",
                            "Tailscale is installed but not signed in / running (`tailscale up`)."
                                .to_owned(),
                        )
                    })?;
                let host = extract_host(&url);
                self.protected_hosts.replace_single(host.as_deref());
                let mut guard = self.inner.lock().await;
                guard.generation = guard.generation.saturating_add(1);
                guard.logs.clear();
                guard.snapshot = TunnelRuntimeSnapshot {
                    state: TunnelState::Running,
                    provider: TunnelProvider::Tailscale,
                    public_url: Some(url),
                    public_host: host,
                    started_at_ms: Some(now_millis()),
                    last_error: None,
                    recent_logs: Vec::new(),
                };
                Ok(guard.snapshot.clone())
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
                let mut cmd = Command::new(&bin);
                cmd.args([
                    "tunnel",
                    "--no-autoupdate",
                    "--protocol",
                    cfg.cloudflare_protocol.as_str(),
                    "--url",
                    &format!("http://127.0.0.1:{local_port}"),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);
                apply_tunnel_proxy_env(&mut cmd, proxy_env.as_deref());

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
                    guard.snapshot = TunnelRuntimeSnapshot {
                        state: TunnelState::Starting,
                        provider: TunnelProvider::CloudflareQuick,
                        public_url: None,
                        public_host: None,
                        started_at_ms: Some(now_millis()),
                        last_error: None,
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
                    let protected = self.protected_hosts.clone();
                    let ready = Arc::clone(&self.url_ready);
                    reader_tasks.push(crate::spawn_task(async move {
                        let mut line = String::new();
                        loop {
                            line.clear();
                            match reader.read_line(&mut line).await {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    if let Some(url) = extract_trycloudflare_url(&line) {
                                        let host = extract_host(&url);
                                        let mut guard = inner.lock().await;
                                        if guard.generation == generation {
                                            protected.replace_single(host.as_deref());
                                            guard.snapshot.public_url = Some(url);
                                            guard.snapshot.public_host = host;
                                            guard.snapshot.state = TunnelState::Running;
                                            guard.snapshot.last_error = None;
                                            ready.notify_waiters();
                                        }
                                    }
                                    Self::push_log(&inner, generation, &line).await;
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

                // Wait briefly for the live trycloudflare.com URL so the first response already has QR.
                let deadline =
                    tokio::time::Instant::now() + Duration::from_secs(QUICK_TUNNEL_WAIT_SECS);
                loop {
                    let snap = self.snapshot().await;
                    if snap.state != TunnelState::Starting {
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
                        last_error: None,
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
                        last_error: None,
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
    if let Some(proxy) = proxy_url {
        cmd.env("HTTPS_PROXY", proxy);
        cmd.env("https_proxy", proxy);
        cmd.env("HTTP_PROXY", proxy);
        cmd.env("http_proxy", proxy);
    }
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

async fn probe_tailscale(local_port: u16) -> TailscaleProbe {
    let Some(bin) = find_binary(Path::new(""), "tailscale") else {
        return TailscaleProbe::default();
    };
    let output = tokio::time::timeout(
        Duration::from_secs(TAILSCALE_PROBE_TIMEOUT_SECS),
        Command::new(bin)
            .args(["status", "--json"])
            .stdin(Stdio::null())
            .output(),
    )
    .await;
    let Ok(Ok(out)) = output else {
        return TailscaleProbe {
            installed: true,
            running: false,
            ..Default::default()
        };
    };
    if !out.status.success() {
        return TailscaleProbe {
            installed: true,
            running: false,
            ..Default::default()
        };
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&out.stdout) else {
        return TailscaleProbe {
            installed: true,
            running: false,
            ..Default::default()
        };
    };
    let running = doc
        .get("BackendState")
        .and_then(Value::as_str)
        .is_some_and(|s| s.eq_ignore_ascii_case("Running"));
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
    TailscaleProbe {
        installed: true,
        running,
        dns_name,
        tailscale_ip,
        suggested_url,
    }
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
        Some(sup) => sup.snapshot().await,
        None => TunnelRuntimeSnapshot {
            provider: cfg.provider,
            ..Default::default()
        },
    };
    let tailscale = probe_tailscale(local_port).await;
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
            Some(sup) => sup.snapshot().await,
            None => TunnelRuntimeSnapshot {
                provider: cfg.provider,
                ..Default::default()
            },
        };
        let tailscale = probe_tailscale(local_port).await;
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
        let cloudflared_auto =
            cloudflared_release_download(std::env::consts::OS, std::env::consts::ARCH).is_some()
                && routes.cloudflared_installer().is_some();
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
        let data = json!({
            "config": cfg.to_public_view(),
            "runtime": runtime,
            "binaries": {
                "cloudflared": binary_status(&data_dir, "cloudflared", cloudflared_auto),
                "frpc": binary_status(&data_dir, "frpc", false),
            },
            "tailscale": tailscale,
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
        let Some(installer) = routes.cloudflared_installer() else {
            return v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "installer_unavailable",
                "Automatic cloudflared installation is unavailable on this host.",
                path,
                request_id,
            );
        };
        let result = installer(owner as u64).await;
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
                    None => probe_tailscale(local_port).await.suggested_url,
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
    use super::normalize_tunnel_proxy_url;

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
}
