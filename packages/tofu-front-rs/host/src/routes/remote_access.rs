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
use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tofu_resource_fabric::remote_access::{
    build_frpc_toml, classify_tunnel_logs, extract_host, extract_tailscale_auth_url,
    extract_tailscale_serve_enable_url, extract_trycloudflare_url, is_quick_tunnel_rate_limited,
    normalize_public_url, scrub_log_line, validate_hostname, BinaryStatus, CloudflareProtocol,
    RemoteAccessConfig, TailscaleProbe, TunnelProvider, TunnelRuntimeSnapshot, TunnelState,
    CONFIG_NAMESPACE, ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED, ERROR_CODE_TAILSCALE_SERVE_FAILED,
    ERROR_CODE_TAILSCALE_SERVE_NOT_ENABLED, MOBILE_TOKEN_PREFIX, QUICK_TUNNEL_RATE_LIMITED_DETAIL,
    QUICK_TUNNEL_RATE_LIMITED_DIRECT_TIMEOUT_DETAIL, SECRET_PURPOSE,
    TAILSCALE_DOWNLOAD_ANDROID_URL, TAILSCALE_DOWNLOAD_IOS_URL, TAILSCALE_DOWNLOAD_UNIVERSAL_URL,
};
pub use tofu_resource_fabric::remote_access::{
    cloudflared_release_download, frpc_release_asset_suffix, tailscale_static_arch,
    RemoteAccessBinary,
};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, BufReader};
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

/// Exact-invalidation single-entry cache for a non-secret QR PNG data URI.
/// Replaced immediately whenever the exact payload string changes (zero TTL or
/// debounce hyperparameters, never held across encoding or `.await`).
struct CachedQrSlot {
    inner: std::sync::Mutex<Option<(String, Option<String>)>>,
}

impl CachedQrSlot {
    const fn new() -> Self {
        Self {
            inner: std::sync::Mutex::new(None),
        }
    }

    fn get_or_encode(&self, payload: &str) -> Option<String> {
        self.get_or_encode_with(payload, qr_png_data_uri)
    }

    fn get_or_encode_with<F>(&self, payload: &str, encode: F) -> Option<String>
    where
        F: FnOnce(&str) -> Option<String>,
    {
        {
            let guard = self
                .inner
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((cached_payload, cached_qr)) = guard.as_ref() {
                if cached_payload == payload {
                    return cached_qr.clone();
                }
            }
        }
        let encoded = encode(payload);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some((payload.to_owned(), encoded.clone()));
        encoded
    }
}

static TAILSCALE_APP_QRS: OnceLock<Value> = OnceLock::new();
static CONNECT_WEB_QR_CACHE: CachedQrSlot = CachedQrSlot::new();
static CONNECT_APP_QR_CACHE: CachedQrSlot = CachedQrSlot::new();
static LAN_WEB_QR_CACHE: CachedQrSlot = CachedQrSlot::new();
static LAN_APP_QR_CACHE: CachedQrSlot = CachedQrSlot::new();
static TAILSCALE_AUTH_QR_CACHE: CachedQrSlot = CachedQrSlot::new();

/// Host-provided async installer for `cloudflared` (legacy single-binary hook).
pub type CloudflaredInstaller =
    dyn Fn(u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

/// Host-provided async installer for remote-access binaries (`cloudflared`,
/// `tailscale` + `tailscaled`, `frpc`) through ToFu's shared outbound
/// `ResourceNetwork`.
pub type RemoteAccessInstaller =
    dyn Fn(RemoteAccessBinary, u64) -> Pin<Box<dyn Future<Output = Value> + Send>> + Send + Sync;

/// Read one `\n`-terminated (or EOF-terminated) line from `reader` into `out`,
/// retaining at most `max_bytes` raw bytes and draining any excess bytes
/// through the next `\n` without buffering them so subsequent lines remain
/// aligned and child writers cannot stall on a full pipe.
///
/// Clears `out` on entry. Returns `Ok(0)` only on immediate EOF; otherwise
/// returns the total byte count consumed (saturating at `usize::MAX`). Invalid
/// UTF-8 bytes are converted lossily so malformed log output cannot terminate
/// the reader task; when truncation splits an otherwise valid trailing UTF-8
/// code point at `max_bytes`, the incomplete trailing bytes are dropped so the
/// retained string stays within `max_bytes`.
async fn read_bounded_async_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> std::io::Result<usize> {
    out.clear();
    let mut buf = Vec::new();
    let mut total_read: usize = 0;
    let mut truncated = false;
    loop {
        let available = match reader.fill_buf().await {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        let (slice_end, found_newline) = match available.iter().position(|&b| b == b'\n') {
            Some(idx) => (idx + 1, true),
            None => (available.len(), false),
        };
        let remaining = max_bytes.saturating_sub(buf.len());
        let take = slice_end.min(remaining);
        if take > 0 {
            buf.extend_from_slice(&available[..take]);
        }
        if slice_end > take {
            truncated = true;
        }
        reader.consume(slice_end);
        total_read = total_read.saturating_add(slice_end);
        if found_newline {
            break;
        }
    }
    if total_read == 0 {
        return Ok(0);
    }
    match String::from_utf8(buf) {
        Ok(text) => *out = text,
        Err(err) => {
            let utf8_err = err.utf8_error();
            let mut bytes = err.into_bytes();
            if truncated && utf8_err.error_len().is_none() {
                bytes.truncate(utf8_err.valid_up_to());
                *out = String::from_utf8(bytes)
                    .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
            } else {
                *out = String::from_utf8_lossy(&bytes).into_owned();
            }
        }
    }
    Ok(total_read)
}

struct ManagedChild {
    child: Child,
    temp_files: Vec<PathBuf>,
    reader_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl ManagedChild {
    async fn stop(self) {
        let _ = self
            .stop_until(tokio::time::Instant::now() + Duration::from_secs(3))
            .await;
    }

    fn start_kill_and_abort_readers(&mut self) {
        let current_id = tokio::task::try_id();
        for task in self.reader_tasks.drain(..) {
            if current_id.is_none() || Some(task.id()) != current_id {
                task.abort();
            }
        }
        let _ = self.child.start_kill();
    }

    async fn stop_until(mut self, deadline: tokio::time::Instant) -> bool {
        self.start_kill_and_abort_readers();
        let remaining = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .min(Duration::from_secs(3));
        let reaped = if remaining.is_zero() {
            matches!(self.child.try_wait(), Ok(Some(_)))
        } else {
            tokio::time::timeout(remaining, self.child.wait())
                .await
                .is_ok()
        };
        let mut files_cleaned = true;
        for file in self.temp_files {
            if tokio::time::timeout_at(deadline, tokio::fs::remove_file(file))
                .await
                .is_err()
            {
                files_cleaned = false;
            }
        }
        reaped && files_cleaned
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

impl SupervisorInner {
    fn push_log_raw(&mut self, raw: &str) {
        let line = scrub_log_line(raw);
        if line.is_empty() {
            return;
        }
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.pop_front();
        }
        self.logs.push_back(line);
    }

    fn snapshot_with_logs(&self) -> TunnelRuntimeSnapshot {
        let mut snap = self.snapshot.clone();
        snap.recent_logs = self.logs.iter().cloned().collect();
        snap
    }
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
///
/// Lock ordering: `lifecycle_lock` -> `serve_lock` -> `inner`.
/// `inner` is never held across `.await`, and `lifecycle_epoch` is bumped
/// before awaiting `lifecycle_lock` so a concurrent `stop` or superseding
/// `start` wakes and cancels an in-flight startup wait immediately.
pub struct RemoteAccessSupervisor {
    local_port: AtomicU16,
    protected_hosts: ProtectedHosts,
    lifecycle_lock: Mutex<()>,
    lifecycle_epoch: AtomicU64,
    serve_lock: Mutex<()>,
    inner: Arc<Mutex<SupervisorInner>>,
    url_ready: Arc<Notify>,
}

impl RemoteAccessSupervisor {
    pub fn new(local_port: u16, protected_hosts: ProtectedHosts) -> Self {
        Self {
            local_port: AtomicU16::new(local_port),
            protected_hosts,
            lifecycle_lock: Mutex::new(()),
            lifecycle_epoch: AtomicU64::new(0),
            serve_lock: Mutex::new(()),
            inner: Arc::new(Mutex::new(SupervisorInner::default())),
            url_ready: Arc::new(Notify::new()),
        }
    }

    fn lifecycle_superseded(&self, epoch: u64) -> bool {
        self.lifecycle_epoch.load(Ordering::SeqCst) != epoch
    }

    async fn wait_for_ready_or_cancel(&self, epoch: u64, duration: Duration) -> bool {
        let notified = self.url_ready.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.lifecycle_superseded(epoch) {
            return true;
        }
        if !duration.is_zero() {
            let _ = tokio::time::timeout(duration, notified).await;
        }
        self.lifecycle_superseded(epoch)
    }

    async fn wait_cancelled(&self, epoch: u64) {
        loop {
            let notified = self.url_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lifecycle_superseded(epoch) {
                return;
            }
            notified.await;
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
        self.snapshot_with_tailscale_probe(data_dir, false, |dir, port| async move {
            probe_tailscale(&dir, port).await
        })
        .await
        .0
    }

    async fn snapshot_with_tailscale_probe<F, Fut>(
        &self,
        data_dir: Option<&Path>,
        always_probe: bool,
        probe_fn: F,
    ) -> (TunnelRuntimeSnapshot, Option<TailscaleProbe>)
    where
        F: FnOnce(PathBuf, u16) -> Fut,
        Fut: Future<Output = TailscaleProbe>,
    {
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

            let child_failed = exited
                .as_ref()
                .is_some_and(|(_, reason, _)| reason.is_some());
            let check_ts = if is_tailscale_auth && !child_failed && daemon_exited.is_none() {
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
                    guard.snapshot.serve_enable_url = None;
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
                guard.snapshot.serve_enable_url = None;
                guard.snapshot.public_url = None;
                guard.snapshot.public_host = None;
                guard.snapshot.auth_url = None;
                guard.snapshot.auth_qr = None;
                self.protected_hosts.replace_single(None);
            }
        }

        let mut cached_probe = None;
        if let Some(dir) = data_dir {
            if tailscale_check.is_some() || always_probe {
                let mut probe = probe_fn(dir.to_path_buf(), local_port).await;
                if let Some((gen, sock_opt, serve_done)) = tailscale_check {
                    let stopped_managed = self
                        .reconcile_tailscale_probe(
                            gen,
                            dir,
                            sock_opt.as_deref(),
                            serve_done,
                            local_port,
                            None,
                            &probe,
                            false,
                        )
                        .await;
                    if stopped_managed {
                        probe.running = false;
                        probe.suggested_url = None;
                    }
                }
                cached_probe = Some(probe);
            }
        }

        let snap = self.inner.lock().await.snapshot_with_logs();
        (snap, cached_probe)
    }

    /// Reconcile a freshly probed Tailscale state for `gen`, running
    /// `tailscale serve --bg --tcp=<port>` for managed userspace sessions before
    /// marking the supervisor `Running`. Returns `true` if a managed userspace
    /// daemon was stopped because `tailscale serve` failed.
    #[allow(clippy::too_many_arguments)]
    async fn reconcile_tailscale_probe(
        &self,
        gen: u64,
        data_dir: &Path,
        sock_opt: Option<&Path>,
        serve_done: bool,
        local_port: u16,
        custom_public_url: Option<String>,
        probe: &TailscaleProbe,
        blocking_serve_lock: bool,
    ) -> bool {
        if probe.running {
            let Some(url) = custom_public_url.or_else(|| probe.suggested_url.clone()) else {
                return false;
            };
            let mut serve_log = None;
            let mut serve_configured = serve_done;
            if probe.managed_userspace && !serve_done {
                let _serve_guard = if blocking_serve_lock {
                    self.serve_lock.lock().await
                } else {
                    match self.serve_lock.try_lock() {
                        Ok(guard) => guard,
                        Err(_) => return false,
                    }
                };
                {
                    let guard = self.inner.lock().await;
                    if guard.generation != gen
                        || guard.tailscale_serve_configured
                        || !matches!(
                            guard.snapshot.state,
                            TunnelState::Starting | TunnelState::NeedsAuth
                        )
                    {
                        return false;
                    }
                }
                let sock = match sock_opt {
                    Some(sock) => Ok(sock.to_path_buf()),
                    None => tailscale_socket_path(data_dir, false),
                };
                let serve_result = match (sock, find_binary(data_dir, "tailscale")) {
                    (Err(err), _) => Err(TailscaleServeError {
                        code: ERROR_CODE_TAILSCALE_SERVE_FAILED,
                        detail: format!(
                            "Tailscale control socket directory is unavailable or unsafe: {err}"
                        ),
                        log_line: format!(
                            "[tofu] Refusing unsafe Tailscale control socket path: {err}"
                        ),
                        enable_url: None,
                    }),
                    (Ok(sock), Some(ts_bin)) => {
                        configure_userspace_tailscale_serve(&ts_bin, &sock, local_port).await
                    }
                    (Ok(_), None) => Err(TailscaleServeError {
                        code: ERROR_CODE_TAILSCALE_SERVE_FAILED,
                        detail: format!(
                            "Tailscale CLI binary was not found to forward port {local_port} in userspace mode."
                        ),
                        log_line: "[tofu] Tailscale CLI binary not found for userspace serve."
                            .to_owned(),
                        enable_url: None,
                    }),
                };
                match serve_result {
                    Ok(msg) => {
                        serve_log = Some(msg);
                        serve_configured = true;
                    }
                    Err(serve_err) => {
                        let applied = {
                            let mut guard = self.inner.lock().await;
                            if guard.generation == gen {
                                guard.push_log_raw(&serve_err.log_line);
                                guard.tailscale_serve_configured = false;
                                guard.snapshot.state = TunnelState::Error;
                                guard.snapshot.public_url = None;
                                guard.snapshot.public_host = None;
                                guard.snapshot.auth_url = None;
                                guard.snapshot.auth_qr = None;
                                guard.snapshot.last_error = Some(serve_err.detail);
                                guard.snapshot.last_error_code = Some(serve_err.code.to_owned());
                                guard.snapshot.serve_enable_url = serve_err.enable_url;
                                self.protected_hosts.replace_single(None);
                                true
                            } else {
                                false
                            }
                        };
                        if applied {
                            self.terminate_tailscale_children_for_generation(gen).await;
                        }
                        return applied;
                    }
                }
            }
            let host = extract_host(&url);
            let mut guard = self.inner.lock().await;
            if guard.generation == gen {
                if let Some(msg) = serve_log {
                    guard.push_log_raw(&msg);
                }
                self.register_tailscale_protected_hosts(probe, host.as_deref());
                if probe.managed_userspace {
                    guard.tailscale_serve_configured = serve_configured;
                }
                guard.snapshot.state = TunnelState::Running;
                guard.snapshot.public_url = Some(url);
                guard.snapshot.public_host = host;
                guard.snapshot.auth_url = None;
                guard.snapshot.auth_qr = None;
                guard.snapshot.last_error = None;
                guard.snapshot.last_error_code = None;
                guard.snapshot.serve_enable_url = None;
            }
        } else if let Some(ref auth_url) = probe.auth_url {
            let qr = TAILSCALE_AUTH_QR_CACHE.get_or_encode(auth_url);
            let mut guard = self.inner.lock().await;
            if guard.generation == gen
                && !matches!(
                    guard.snapshot.state,
                    TunnelState::Running | TunnelState::Error | TunnelState::Stopped
                )
            {
                guard.snapshot.state = TunnelState::NeedsAuth;
                guard.snapshot.auth_url = Some(auth_url.clone());
                guard.snapshot.auth_qr = qr;
                guard.snapshot.serve_enable_url = None;
            }
        }
        false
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

    /// Terminate the active child process for `generation` (if it still matches)
    /// without clearing the current error snapshot or diagnostic logs.
    async fn terminate_managed_child_for_generation(&self, generation: u64) {
        let old = {
            let mut guard = self.inner.lock().await;
            if guard.generation == generation {
                guard.managed.take()
            } else {
                None
            }
        };
        if let Some(child) = old {
            child.stop().await;
        }
    }

    async fn terminate_tailscale_children_for_generation(&self, generation: u64) {
        let (old_child, old_daemon, old_sock) = {
            let mut guard = self.inner.lock().await;
            if guard.generation == generation {
                (
                    guard.managed.take(),
                    guard.tailscale_daemon.take(),
                    guard.tailscale_socket.take(),
                )
            } else {
                (None, None, None)
            }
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
    }

    fn reset_inner_to_stopped(
        guard: &mut SupervisorInner,
        protected_hosts: &ProtectedHosts,
    ) -> (Option<ManagedChild>, Option<ManagedChild>, Option<PathBuf>) {
        guard.generation = guard.generation.saturating_add(1);
        guard.snapshot.state = TunnelState::Stopped;
        guard.snapshot.public_url = None;
        guard.snapshot.public_host = None;
        guard.snapshot.started_at_ms = None;
        guard.snapshot.auth_url = None;
        guard.snapshot.auth_qr = None;
        guard.snapshot.last_error = None;
        guard.snapshot.last_error_code = None;
        guard.snapshot.serve_enable_url = None;
        guard.snapshot.egress_mode = None;
        guard.tailscale_serve_configured = false;
        protected_hosts.replace_single(None);
        (
            guard.managed.take(),
            guard.tailscale_daemon.take(),
            guard.tailscale_socket.take(),
        )
    }

    /// Supersede any in-flight start immediately without blocking on
    /// `lifecycle_lock` so callers can wake startup waits when shutdown begins.
    pub fn begin_stop(&self) {
        self.lifecycle_epoch.fetch_add(1, Ordering::SeqCst);
        self.url_ready.notify_waiters();
    }

    pub async fn stop(&self) -> TunnelRuntimeSnapshot {
        self.begin_stop();
        let _lifecycle = self.lifecycle_lock.lock().await;
        self.stop_locked().await
    }

    /// Supersede any in-flight start and stop managed children within
    /// `deadline`. Returns `Some(snapshot)` when `lifecycle_lock` was acquired
    /// and cleanup finished within `deadline`, or `None` if `deadline` elapsed
    /// (after bumping `lifecycle_epoch`, notifying startup waits, and
    /// best-effort terminating any registered child without blocking on
    /// `lifecycle_lock`).
    pub async fn stop_until(
        &self,
        deadline: tokio::time::Instant,
    ) -> Option<TunnelRuntimeSnapshot> {
        self.begin_stop();
        let Ok(_lifecycle) = tokio::time::timeout_at(deadline, self.lifecycle_lock.lock()).await
        else {
            // `inner` is never held across `.await`, so try a non-blocking take
            // to signal registered children immediately without blocking past
            // `deadline`; the superseded `lifecycle_lock` holder will unwind on
            // the bumped `lifecycle_epoch`.
            if let Ok(mut guard) = self.inner.try_lock() {
                let (old_child, old_daemon, _) =
                    Self::reset_inner_to_stopped(&mut guard, &self.protected_hosts);
                drop(guard);
                self.url_ready.notify_waiters();
                if let Some(mut child) = old_child {
                    child.start_kill_and_abort_readers();
                }
                if let Some(mut daemon) = old_daemon {
                    daemon.start_kill_and_abort_readers();
                }
            }
            return None;
        };
        let (snapshot, completed) = self.stop_locked_until(Some(deadline)).await;
        completed.then_some(snapshot)
    }

    async fn stop_locked(&self) -> TunnelRuntimeSnapshot {
        self.stop_locked_until(None).await.0
    }

    async fn stop_locked_until(
        &self,
        deadline: Option<tokio::time::Instant>,
    ) -> (TunnelRuntimeSnapshot, bool) {
        let (old_child, old_daemon, old_sock) = {
            let mut guard = match deadline {
                Some(dl) => match tokio::time::timeout_at(dl, self.inner.lock()).await {
                    Ok(guard) => guard,
                    Err(_) => return (TunnelRuntimeSnapshot::default(), false),
                },
                None => self.inner.lock().await,
            };
            Self::reset_inner_to_stopped(&mut guard, &self.protected_hosts)
        };
        self.url_ready.notify_waiters();
        let stop_child = async {
            match (old_child, deadline) {
                (Some(child), Some(dl)) => child.stop_until(dl).await,
                (Some(child), None) => {
                    child.stop().await;
                    true
                }
                (None, _) => true,
            }
        };
        let stop_daemon = async {
            match (old_daemon, deadline) {
                (Some(daemon), Some(dl)) => daemon.stop_until(dl).await,
                (Some(daemon), None) => {
                    daemon.stop().await;
                    true
                }
                (None, _) => true,
            }
        };
        let (child_ok, daemon_ok) = tokio::join!(stop_child, stop_daemon);
        let sock_ok = match (old_sock, deadline) {
            (Some(sock), Some(dl)) => tokio::time::timeout_at(dl, tokio::fs::remove_file(sock))
                .await
                .is_ok(),
            (Some(sock), None) => {
                let _ = tokio::fs::remove_file(sock).await;
                true
            }
            (None, _) => true,
        };
        let snapshot = match deadline {
            Some(dl) => match tokio::time::timeout_at(dl, self.inner.lock()).await {
                Ok(guard) => guard.snapshot_with_logs(),
                Err(_) => return (TunnelRuntimeSnapshot::default(), false),
            },
            None => self.inner.lock().await.snapshot_with_logs(),
        };
        (snapshot, child_ok && daemon_ok && sock_ok)
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_quick_tunnel_attempt(
        &self,
        bin: &Path,
        local_port: u16,
        protocol: CloudflareProtocol,
        proxy_url: Option<&str>,
        egress_mode: &'static str,
        prior_logs: Vec<String>,
        my_epoch: u64,
        wait_duration: Duration,
    ) -> Result<(TunnelRuntimeSnapshot, u64), (StatusCode, &'static str, String)> {
        if self.lifecycle_superseded(my_epoch) {
            return Ok((self.stop_locked().await, 0));
        }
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
                serve_enable_url: None,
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
                    match read_bounded_async_line(
                        &mut reader,
                        &mut line,
                        crate::MAX_NATIVE_JSON_BODY_BYTES,
                    )
                    .await
                    {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            let rate_limited = is_quick_tunnel_rate_limited(&line);
                            let url_opt = extract_trycloudflare_url(&line);
                            Self::push_log(&inner, generation, &line).await;
                            if let Some(url) = url_opt {
                                let host = extract_host(&url);
                                let mut guard = inner.lock().await;
                                if guard.generation == generation
                                    && !matches!(
                                        guard.snapshot.state,
                                        TunnelState::Error | TunnelState::Stopped
                                    )
                                {
                                    protected.replace_single(host.as_deref());
                                    guard.snapshot.public_url = Some(url);
                                    guard.snapshot.public_host = host;
                                    guard.snapshot.state = TunnelState::Running;
                                    guard.snapshot.last_error = None;
                                    guard.snapshot.last_error_code = None;
                                    guard.snapshot.serve_enable_url = None;
                                    ready.notify_waiters();
                                }
                            } else if rate_limited {
                                // Stop the matching generation's child immediately on any 429
                                // (including late 429s emitted after the initial wait window)
                                // so cloudflared cannot run internal retry loops.
                                let (to_stop, updated) = {
                                    let mut guard = inner.lock().await;
                                    if guard.generation == generation
                                        && guard.snapshot.state != TunnelState::Stopped
                                    {
                                        protected.replace_single(None);
                                        guard.snapshot.state = TunnelState::Error;
                                        guard.snapshot.public_url = None;
                                        guard.snapshot.public_host = None;
                                        guard.snapshot.last_error_code =
                                            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED.to_owned());
                                        guard.snapshot.last_error =
                                            Some(QUICK_TUNNEL_RATE_LIMITED_DETAIL.to_owned());
                                        guard.snapshot.serve_enable_url = None;
                                        let mut managed = guard.managed.take();
                                        if let Some(ref mut m) = managed {
                                            let _ = m.child.start_kill();
                                        }
                                        (managed, true)
                                    } else {
                                        (None, false)
                                    }
                                };
                                if let Some(managed) = to_stop {
                                    managed.stop().await;
                                }
                                if updated {
                                    ready.notify_waiters();
                                    break;
                                }
                            }
                        }
                    }
                }
            }));
        }

        let managed = ManagedChild {
            child,
            temp_files: Vec::new(),
            reader_tasks,
        };
        let orphan = {
            let mut guard = self.inner.lock().await;
            if guard.generation == generation
                && matches!(
                    guard.snapshot.state,
                    TunnelState::Starting | TunnelState::Running
                )
                && !self.lifecycle_superseded(my_epoch)
            {
                guard.managed = Some(managed);
                None
            } else {
                Some(managed)
            }
        };
        if let Some(managed) = orphan {
            managed.stop().await;
        }

        // Wait briefly for the live trycloudflare.com URL or an early error (e.g. 429).
        let deadline = tokio::time::Instant::now() + wait_duration;
        loop {
            let notified = self.url_ready.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.lifecycle_superseded(my_epoch) {
                return Ok((self.stop_locked().await, generation));
            }
            let snap = self.snapshot().await;
            if snap.state != TunnelState::Starting {
                if snap.last_error_code.as_deref() == Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED) {
                    self.terminate_managed_child_for_generation(generation)
                        .await;
                }
                return Ok((snap, generation));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok((snap, generation));
            }
            let _ = tokio::time::timeout(remaining.min(Duration::from_millis(500)), notified).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn start_quick_tunnel_with_wait(
        &self,
        bin: &Path,
        local_port: u16,
        protocol: CloudflareProtocol,
        proxy_env: Option<&str>,
        direct_mode: bool,
        my_epoch: u64,
        wait_duration: Duration,
    ) -> Result<TunnelRuntimeSnapshot, (StatusCode, &'static str, String)> {
        // Smart proxy handling (respecting docs/NETWORK.md: 1 attempt per distinct egress
        // route, zero blind retry storms):
        // - If `direct_mode` is enabled, connect directly with all proxy env vars stripped.
        // - Otherwise, attempt through the configured/inherited outbound proxy first; if
        //   the shared proxy exit IP triggers Cloudflare's HTTP 429 rate limit, try once
        //   directly without proxy env. Stop immediately on any second failure or timeout.
        let first_proxy = if direct_mode { None } else { proxy_env };
        let first_egress = if first_proxy.is_some() {
            "proxy"
        } else {
            "direct"
        };
        let (first_snap, _) = self
            .spawn_quick_tunnel_attempt(
                bin,
                local_port,
                protocol,
                first_proxy,
                first_egress,
                Vec::new(),
                my_epoch,
                wait_duration,
            )
            .await?;

        if self.lifecycle_superseded(my_epoch) {
            return Ok(self.stop_locked().await);
        }

        if first_proxy.is_some()
            && first_snap.state == TunnelState::Error
            && first_snap.last_error_code.as_deref() == Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED)
        {
            let mut prior_logs = first_snap.recent_logs;
            prior_logs.push(
                "[tofu] Outbound proxy IP hit Cloudflare 429; trying direct egress once without proxy."
                    .to_owned(),
            );
            let _ = self.stop_locked().await;
            if self.lifecycle_superseded(my_epoch) {
                return Ok(self.inner.lock().await.snapshot_with_logs());
            }
            let (fallback_snap, fallback_gen) = self
                .spawn_quick_tunnel_attempt(
                    bin,
                    local_port,
                    protocol,
                    None,
                    "direct_fallback",
                    prior_logs,
                    my_epoch,
                    wait_duration,
                )
                .await?;
            if self.lifecycle_superseded(my_epoch) {
                return Ok(self.stop_locked().await);
            }
            if fallback_snap.state != TunnelState::Running {
                let to_stop = {
                    let mut guard = self.inner.lock().await;
                    if guard.generation != fallback_gen
                        || matches!(
                            guard.snapshot.state,
                            TunnelState::Running | TunnelState::Stopped
                        )
                    {
                        return Ok(guard.snapshot_with_logs());
                    }
                    let timed_out = guard.snapshot.state == TunnelState::Starting;
                    self.protected_hosts.replace_single(None);
                    guard.snapshot.state = TunnelState::Error;
                    guard.snapshot.public_url = None;
                    guard.snapshot.public_host = None;
                    guard.snapshot.serve_enable_url = None;
                    if timed_out {
                        guard.snapshot.last_error_code =
                            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED.to_owned());
                        guard.snapshot.last_error =
                            Some(QUICK_TUNNEL_RATE_LIMITED_DIRECT_TIMEOUT_DETAIL.to_owned());
                        guard.push_log_raw(
                            "[tofu] Direct fallback timed out without connecting after proxy HTTP 429.",
                        );
                    } else if guard.snapshot.last_error_code.is_none() {
                        // Preserve structured `quick_tunnel_rate_limited` root cause if the
                        // direct fallback was blocked by a local firewall after proxy 429.
                        guard.snapshot.last_error_code =
                            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED.to_owned());
                        guard.snapshot.last_error =
                            Some(QUICK_TUNNEL_RATE_LIMITED_DETAIL.to_owned());
                    }
                    guard.managed.take()
                };
                if let Some(child) = to_stop {
                    child.stop().await;
                }
                return Ok(self.inner.lock().await.snapshot_with_logs());
            }
            return Ok(fallback_snap);
        }

        Ok(first_snap)
    }

    async fn push_log(inner: &Arc<Mutex<SupervisorInner>>, generation: u64, raw: &str) {
        let mut guard = inner.lock().await;
        if guard.generation != generation {
            return;
        }
        guard.push_log_raw(raw);
    }

    async fn start_with_config(
        &self,
        routes: &NativeRoutes,
        owner: i64,
        cfg: &RemoteAccessConfig,
    ) -> Result<TunnelRuntimeSnapshot, (StatusCode, &'static str, String)> {
        let my_epoch = self.lifecycle_epoch.fetch_add(1, Ordering::SeqCst) + 1;
        self.url_ready.notify_waiters();
        let _lifecycle = self.lifecycle_lock.lock().await;
        if self.lifecycle_superseded(my_epoch) {
            return Ok(self.snapshot_for_data_dir(None).await);
        }

        // Stop any existing managed process first.
        let _ = self.stop_locked().await;
        if self.lifecycle_superseded(my_epoch) {
            return Ok(self.snapshot_for_data_dir(None).await);
        }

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
                    serve_enable_url: None,
                    egress_mode: None,
                    recent_logs: Vec::new(),
                };
                Ok(guard.snapshot.clone())
            }
            TunnelProvider::Tailscale => {
                // 1. Reuse an already-running system (or managed) Tailscale session immediately.
                let probe_res = tokio::select! {
                    p = probe_tailscale(&data_dir, local_port) => Some(p),
                    _ = self.wait_cancelled(my_epoch) => None,
                };
                let Some(probe) = probe_res else {
                    return Ok(self.stop_locked().await);
                };
                if probe.running {
                    let custom_url = cfg
                        .custom_public_url
                        .as_deref()
                        .and_then(|u| normalize_public_url(u).ok());
                    let url = custom_url
                        .clone()
                        .or_else(|| probe.suggested_url.clone())
                        .ok_or_else(|| {
                            (
                                StatusCode::BAD_REQUEST,
                                "tailscale_not_connected",
                                "Tailscale is running but has not assigned an address yet."
                                    .to_owned(),
                            )
                        })?;
                    if probe.managed_userspace {
                        let generation = {
                            let mut guard = self.inner.lock().await;
                            guard.generation = guard.generation.saturating_add(1);
                            guard.logs.clear();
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
                                serve_enable_url: None,
                                egress_mode: Some("userspace".to_owned()),
                                recent_logs: Vec::new(),
                            };
                            guard.generation
                        };
                        let cancelled = tokio::select! {
                            biased;
                            _ = self.wait_cancelled(my_epoch) => true,
                            _ = self.reconcile_tailscale_probe(
                                generation, &data_dir, None, false, local_port, custom_url, &probe,
                                true,
                            ) => false,
                        };
                        if cancelled || self.lifecycle_superseded(my_epoch) {
                            return Ok(self.stop_locked().await);
                        }
                        return Ok(self.inner.lock().await.snapshot_with_logs());
                    }
                    let host = extract_host(&url);
                    self.register_tailscale_protected_hosts(&probe, host.as_deref());
                    let mut guard = self.inner.lock().await;
                    guard.generation = guard.generation.saturating_add(1);
                    guard.logs.clear();
                    guard.tailscale_serve_configured = false;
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
                        serve_enable_url: None,
                        egress_mode: Some("system".to_owned()),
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
                if self.lifecycle_superseded(my_epoch) {
                    return Ok(self.stop_locked().await);
                }
                let sock_path = tailscale_socket_path(&data_dir, true).map_err(|e| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tunnel_runtime_file_failed",
                        format!("Failed to prepare Tailscale socket dir: {e}"),
                    )
                })?;
                if tokio::fs::symlink_metadata(&sock_path)
                    .await
                    .is_ok_and(|meta| meta.file_type().is_symlink())
                {
                    return Err((
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "tunnel_runtime_file_failed",
                        "Refusing symlink at Tailscale control socket path.".to_owned(),
                    ));
                }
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
                        serve_enable_url: None,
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
                            match read_bounded_async_line(
                                &mut reader,
                                &mut line,
                                crate::MAX_NATIVE_JSON_BODY_BYTES,
                            )
                            .await
                            {
                                Ok(0) | Err(_) => break,
                                Ok(_) => Self::push_log(&inner, generation, &line).await,
                            }
                        }
                    }));
                }

                let daemon_managed = ManagedChild {
                    child: daemon_child,
                    temp_files: Vec::new(),
                    reader_tasks: daemon_readers,
                };
                let orphan_daemon = {
                    let mut guard = self.inner.lock().await;
                    if guard.generation == generation && !self.lifecycle_superseded(my_epoch) {
                        guard.tailscale_daemon = Some(daemon_managed);
                        None
                    } else {
                        Some(daemon_managed)
                    }
                };
                if let Some(daemon) = orphan_daemon {
                    daemon.stop().await;
                    return Ok(self.stop_locked().await);
                }

                // Wait for the managed userspace socket to answer `tailscale status --json`.
                let sock_deadline = tokio::time::Instant::now() + Duration::from_secs(6);
                let mut managed_probe = None;
                while tokio::time::Instant::now() < sock_deadline {
                    if self.lifecycle_superseded(my_epoch) {
                        return Ok(self.stop_locked().await);
                    }
                    let probe_res = tokio::select! {
                        p = probe_tailscale_with_socket(&ts_bin, Some(&sock_path), local_port, true) => Some(p),
                        _ = self.wait_cancelled(my_epoch) => None,
                    };
                    let Some(probe_opt) = probe_res else {
                        return Ok(self.stop_locked().await);
                    };
                    if let Some(p) = probe_opt {
                        managed_probe = Some(p);
                        break;
                    }
                    // Bail early if daemon exited immediately.
                    let snap = self.snapshot_for_data_dir(None).await;
                    if snap.state == TunnelState::Error {
                        return Ok(snap);
                    }
                    if self
                        .wait_for_ready_or_cancel(my_epoch, Duration::from_millis(150))
                        .await
                    {
                        return Ok(self.stop_locked().await);
                    }
                }

                if self.lifecycle_superseded(my_epoch) {
                    return Ok(self.stop_locked().await);
                }

                // If managed tailscaled already holds a valid logged-in session, expose local port immediately!
                if let Some(ref p) = managed_probe {
                    if p.running {
                        let custom_url = cfg
                            .custom_public_url
                            .as_deref()
                            .and_then(|u| normalize_public_url(u).ok());
                        if custom_url.is_some() || p.suggested_url.is_some() {
                            let cancelled = tokio::select! {
                                biased;
                                _ = self.wait_cancelled(my_epoch) => true,
                                _ = self.reconcile_tailscale_probe(
                                    generation,
                                    &data_dir,
                                    Some(&sock_path),
                                    false,
                                    local_port,
                                    custom_url,
                                    p,
                                    true,
                                ) => false,
                            };
                            if cancelled || self.lifecycle_superseded(my_epoch) {
                                return Ok(self.stop_locked().await);
                            }
                            return Ok(self.inner.lock().await.snapshot_with_logs());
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

                let mut up_child = match up_cmd.spawn() {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = self.stop_locked().await;
                        return Err((
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "tunnel_spawn_failed",
                            format!("Failed to run tailscale up: {err}"),
                        ));
                    }
                };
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
                            match read_bounded_async_line(
                                &mut reader,
                                &mut line,
                                crate::MAX_NATIVE_JSON_BODY_BYTES,
                            )
                            .await
                            {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {
                                    let auth_url = extract_tailscale_auth_url(&line);
                                    Self::push_log(&inner, generation, &line).await;
                                    if let Some(url) = auth_url {
                                        let qr = TAILSCALE_AUTH_QR_CACHE.get_or_encode(&url);
                                        let mut guard = inner.lock().await;
                                        if guard.generation == generation
                                            && !matches!(
                                                guard.snapshot.state,
                                                TunnelState::Running
                                                    | TunnelState::Error
                                                    | TunnelState::Stopped
                                            )
                                        {
                                            guard.snapshot.state = TunnelState::NeedsAuth;
                                            guard.snapshot.auth_url = Some(url);
                                            guard.snapshot.auth_qr = qr;
                                            guard.snapshot.last_error = None;
                                            guard.snapshot.last_error_code = None;
                                            guard.snapshot.serve_enable_url = None;
                                            ready.notify_waiters();
                                        }
                                    }
                                }
                            }
                        }
                    }));
                }

                let up_managed = ManagedChild {
                    child: up_child,
                    temp_files: Vec::new(),
                    reader_tasks: up_readers,
                };
                let orphan_up = {
                    let mut guard = self.inner.lock().await;
                    if guard.generation == generation && !self.lifecycle_superseded(my_epoch) {
                        guard.managed = Some(up_managed);
                        None
                    } else {
                        Some(up_managed)
                    }
                };
                if let Some(managed) = orphan_up {
                    managed.stop().await;
                    return Ok(self.stop_locked().await);
                }

                // Wait briefly for the interactive Tailscale auth QR URL (or instant login).
                let deadline =
                    tokio::time::Instant::now() + Duration::from_secs(TAILSCALE_AUTH_WAIT_SECS);
                loop {
                    let notified = self.url_ready.notified();
                    tokio::pin!(notified);
                    notified.as_mut().enable();
                    if self.lifecycle_superseded(my_epoch) {
                        return Ok(self.stop_locked().await);
                    }
                    let snap = tokio::select! {
                        biased;
                        _ = self.wait_cancelled(my_epoch) => {
                            return Ok(self.stop_locked().await);
                        }
                        snap = self.snapshot_for_data_dir(Some(&data_dir)) => snap,
                    };
                    if self.lifecycle_superseded(my_epoch) {
                        return Ok(self.stop_locked().await);
                    }
                    if snap.state != TunnelState::Starting {
                        return Ok(snap);
                    }
                    let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        return Ok(snap);
                    }
                    let _ =
                        tokio::time::timeout(remaining.min(Duration::from_millis(400)), notified)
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
                self.start_quick_tunnel_with_wait(
                    &bin,
                    local_port,
                    cfg.cloudflare_protocol,
                    proxy_env.as_deref(),
                    cfg.direct_mode,
                    my_epoch,
                    Duration::from_secs(QUICK_TUNNEL_WAIT_SECS),
                )
                .await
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

                if self.lifecycle_superseded(my_epoch) {
                    let _ = tokio::fs::remove_file(&token_file).await;
                    return Ok(self.stop_locked().await);
                }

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
                        serve_enable_url: None,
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
                            match read_bounded_async_line(
                                &mut reader,
                                &mut line,
                                crate::MAX_NATIVE_JSON_BODY_BYTES,
                            )
                            .await
                            {
                                Ok(0) | Err(_) => break,
                                Ok(_) => Self::push_log(&inner, generation, &line).await,
                            }
                        }
                    }));
                }
                let managed = ManagedChild {
                    child,
                    temp_files: vec![token_file],
                    reader_tasks,
                };
                let orphan = {
                    let mut guard = self.inner.lock().await;
                    if guard.generation == generation && !self.lifecycle_superseded(my_epoch) {
                        guard.managed = Some(managed);
                        None
                    } else {
                        Some(managed)
                    }
                };
                if let Some(managed) = orphan {
                    managed.stop().await;
                    return Ok(self.stop_locked().await);
                }
                if self
                    .wait_for_ready_or_cancel(my_epoch, Duration::from_millis(600))
                    .await
                {
                    return Ok(self.stop_locked().await);
                }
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

                if self.lifecycle_superseded(my_epoch) {
                    let _ = tokio::fs::remove_file(&cfg_file).await;
                    return Ok(self.stop_locked().await);
                }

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
                        serve_enable_url: None,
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
                            match read_bounded_async_line(
                                &mut reader,
                                &mut line,
                                crate::MAX_NATIVE_JSON_BODY_BYTES,
                            )
                            .await
                            {
                                Ok(0) | Err(_) => break,
                                Ok(_) => Self::push_log(&inner, generation, &line).await,
                            }
                        }
                    }));
                }
                let managed = ManagedChild {
                    child,
                    temp_files: vec![cfg_file],
                    reader_tasks,
                };
                let orphan = {
                    let mut guard = self.inner.lock().await;
                    if guard.generation == generation && !self.lifecycle_superseded(my_epoch) {
                        guard.managed = Some(managed);
                        None
                    } else {
                        Some(managed)
                    }
                };
                if let Some(managed) = orphan {
                    managed.stop().await;
                    return Ok(self.stop_locked().await);
                }
                if self
                    .wait_for_ready_or_cancel(my_epoch, Duration::from_millis(600))
                    .await
                {
                    return Ok(self.stop_locked().await);
                }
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

fn is_usable_lan_ip(ip: std::net::IpAddr) -> bool {
    !(tofu_contracts::net::is_loopback_or_mapped(ip) || ip.is_unspecified())
}

fn detect_lan_url(local_port: u16) -> Option<(String, String)> {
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
    if !is_usable_lan_ip(ip) {
        return None;
    }
    Some((format!("http://{ip}:{local_port}"), ip.to_string()))
}

fn detect_lan_connect(local_port: u16) -> Option<Value> {
    let (url, label) = detect_lan_url(local_port)?;
    let deep_link = build_app_deep_link(&url, &label);
    Some(json!({
        "url": url,
        "ip": label,
        "deep_link": deep_link,
        "web_qr": LAN_WEB_QR_CACHE.get_or_encode(&url),
        "app_qr": LAN_APP_QR_CACHE.get_or_encode(&deep_link),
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
    write_private_runtime_file_with_suffix(data_dir, prefix, content, random_hex(8)).await
}

async fn write_private_runtime_file_with_suffix(
    data_dir: &Path,
    prefix: &str,
    content: &[u8],
    suffix: Result<String, String>,
) -> Result<PathBuf, String> {
    let suffix = suffix.map_err(|e| format!("Failed to generate tunnel runtime filename: {e}"))?;
    let path = data_dir
        .join("runtime")
        .join("remote-access")
        .join(format!("{prefix}-{suffix}"));
    let bytes = content.to_vec();
    let target = path.clone();
    crate::spawn_blocking(move || {
        tofu_core_utils::json_store::write_private_bytes_atomic(&target, &bytes)
    })
    .await
    .map_err(|e| format!("Failed to write tunnel runtime file: {e}"))?
    .map_err(|e| format!("Failed to write tunnel runtime file: {e}"))?;
    Ok(path)
}

pub fn find_binary_with_suffix<P, I>(
    name: &str,
    search_dirs: I,
    exe_suffix: &str,
) -> Option<PathBuf>
where
    P: AsRef<Path>,
    I: IntoIterator<Item = P>,
{
    if name.trim().is_empty() {
        return None;
    }
    let already_suffixed = !exe_suffix.is_empty()
        && name
            .get(name.len().saturating_sub(exe_suffix.len())..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(exe_suffix));
    let candidate_name = if exe_suffix.is_empty() || already_suffixed {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(format!("{name}{exe_suffix}"))
    };
    for dir in search_dirs {
        let candidate = dir.as_ref().join(candidate_name.as_ref());
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn find_binary(data_dir: &Path, name: &str) -> Option<PathBuf> {
    let mut dirs = vec![data_dir.join("bin")];
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        dirs.push(PathBuf::from(home).join(".local").join("bin"));
    }
    if let Some(paths) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&paths));
    }
    find_binary_with_suffix(name, dirs, std::env::consts::EXE_SUFFIX)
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

// Unix domain socket `sun_path` limit is 108 bytes on Linux (104 on macOS).
const TAILSCALE_SOCKET_PATH_MAX_BYTES: usize = 96;

#[cfg(unix)]
fn verify_private_unix_dir(
    path: &Path,
    expected_uid: u32,
    require_rwx: bool,
) -> std::io::Result<std::fs::File> {
    use rustix::fs::{fstat, open, FileType, Mode, OFlags};
    let fd = open(
        path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|err| std::io::Error::from_raw_os_error(err.raw_os_error()))?;
    let st = fstat(&fd).map_err(|err| std::io::Error::from_raw_os_error(err.raw_os_error()))?;
    if FileType::from_raw_mode(st.st_mode) != FileType::Directory {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "socket directory is not a directory",
        ));
    }
    if st.st_uid != expected_uid {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "socket directory is not owned by the current user",
        ));
    }
    let mode_ok = if require_rwx {
        st.st_mode & 0o777 == 0o700
    } else {
        st.st_mode & 0o077 == 0
    };
    if !mode_ok {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "socket directory must be mode 0700",
        ));
    }
    Ok(std::fs::File::from(fd))
}

#[cfg(unix)]
fn ensure_private_unix_dir(path: &Path, expected_uid: u32, create: bool) -> std::io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    if !create {
        verify_private_unix_dir(path, expected_uid, true)?;
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.mode(0o700);
    let created = match builder.create(path) {
        Ok(()) => true,
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => false,
        Err(err) => return Err(err),
    };
    let file = verify_private_unix_dir(path, expected_uid, !created)?;
    if created {
        file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
        verify_private_unix_dir(path, expected_uid, true)?;
    }
    Ok(())
}

fn tailscale_socket_path_with_env(
    data_dir: &Path,
    xdg_runtime_dir: Option<&std::ffi::OsStr>,
    temp_dir: &Path,
    create: bool,
) -> std::io::Result<PathBuf> {
    let preferred = data_dir.join("runtime").join("tailscale").join("ts.sock");
    if preferred.as_os_str().len() < TAILSCALE_SOCKET_PATH_MAX_BYTES {
        return Ok(preferred);
    }
    let tag = &sha256_hex(preferred.to_string_lossy().as_bytes())[..12];
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let uid = rustix::process::getuid().as_raw();
        if let Some(raw_xdg) = xdg_runtime_dir.filter(|raw| !raw.is_empty()) {
            let xdg_path = Path::new(raw_xdg);
            if xdg_path.is_absolute() && verify_private_unix_dir(xdg_path, uid, true).is_ok() {
                let xdg_sock = xdg_path.join(format!("tofu-ts-{tag}.sock"));
                if xdg_sock.as_os_str().as_bytes().len() < TAILSCALE_SOCKET_PATH_MAX_BYTES {
                    return Ok(xdg_sock);
                }
            }
        }
        let dir = temp_dir.join(format!("tofu-ts-{uid}-{tag}"));
        let sock = dir.join("ts.sock");
        if sock.as_os_str().as_bytes().len() >= TAILSCALE_SOCKET_PATH_MAX_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Tailscale fallback socket path exceeds Unix sun_path budget",
            ));
        }
        ensure_private_unix_dir(&dir, uid, create)?;
        Ok(sock)
    }
    #[cfg(not(unix))]
    {
        let _ = (xdg_runtime_dir, create);
        Ok(temp_dir.join(format!("tofu-ts-{tag}.sock")))
    }
}

fn tailscale_socket_path(data_dir: &Path, create: bool) -> std::io::Result<PathBuf> {
    let xdg = std::env::var_os("XDG_RUNTIME_DIR");
    tailscale_socket_path_with_env(data_dir, xdg.as_deref(), &std::env::temp_dir(), create)
}

#[derive(Debug)]
struct TailscaleServeError {
    code: &'static str,
    detail: String,
    log_line: String,
    enable_url: Option<String>,
}

async fn configure_userspace_tailscale_serve(
    ts_bin: &Path,
    socket: &Path,
    local_port: u16,
) -> Result<String, TailscaleServeError> {
    let ts_bin = ts_bin.to_path_buf();
    let socket_arg = format!("--socket={}", socket.display());
    let out = match crate::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(ts_bin);
        cmd.arg(socket_arg)
            .args([
                "serve",
                "--bg",
                &format!("--tcp={local_port}"),
                &format!("tcp://127.0.0.1:{local_port}"),
            ])
            .stdin(Stdio::null());
        tofu_paper::build_runner::toolchain::run_command_bounded(
            &mut cmd,
            Duration::from_secs(5),
            crate::MAX_NATIVE_JSON_BODY_BYTES,
            "routes::remote_access::tailscale_serve",
        )
    })
    .await
    {
        Ok(res) => res,
        Err(err) => Err(std::io::Error::other(err)),
    };
    match out {
        Ok(output) if output.status.success() => Ok(format!(
            "[tofu] Tailscale userspace TCP forward ready on port {local_port}."
        )),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let combined = match (stderr.is_empty(), stdout.is_empty()) {
                (false, false) => format!("{stderr}\n{stdout}"),
                (false, true) => stderr,
                (true, false) => stdout,
                (true, true) => String::new(),
            };
            let enable_url = extract_tailscale_serve_enable_url(&combined);
            let lower = combined.to_ascii_lowercase();
            let not_enabled =
                enable_url.is_some() || (lower.contains("serve") && lower.contains("not enabled"));
            let summary = scrub_log_line(&combined);
            let (code, detail) = if not_enabled {
                (
                    ERROR_CODE_TAILSCALE_SERVE_NOT_ENABLED,
                    format!(
                        "Tailscale Serve is not enabled on your tailnet, so port {local_port} cannot be forwarded in userspace mode. Enable Serve in the Tailscale admin console and retry."
                    ),
                )
            } else if !summary.is_empty() {
                (
                    ERROR_CODE_TAILSCALE_SERVE_FAILED,
                    format!(
                        "Tailscale serve failed to forward port {local_port} ({}): {summary}",
                        output.status
                    ),
                )
            } else {
                (
                    ERROR_CODE_TAILSCALE_SERVE_FAILED,
                    format!(
                        "Tailscale serve failed to forward port {local_port} ({}).",
                        output.status
                    ),
                )
            };
            let log_line = if summary.is_empty() {
                format!(
                    "[tofu] Tailscale serve --tcp exited with {}.",
                    output.status
                )
            } else {
                format!(
                    "[tofu] Tailscale serve --tcp exited with {}: {summary}",
                    output.status
                )
            };
            Err(TailscaleServeError {
                code,
                detail,
                log_line,
                enable_url,
            })
        }
        Err(err) if err.kind() == std::io::ErrorKind::TimedOut => Err(TailscaleServeError {
            code: ERROR_CODE_TAILSCALE_SERVE_FAILED,
            detail: format!("Timed out waiting for tailscale serve to forward port {local_port}."),
            log_line: "[tofu] Tailscale serve timed out.".to_owned(),
            enable_url: None,
        }),
        Err(err) => Err(TailscaleServeError {
            code: ERROR_CODE_TAILSCALE_SERVE_FAILED,
            detail: format!("Failed to launch tailscale serve for port {local_port}: {err}"),
            log_line: format!("[tofu] Tailscale serve spawn error: {err}"),
            enable_url: None,
        }),
    }
}

async fn probe_tailscale_with_socket(
    bin: &Path,
    socket: Option<&Path>,
    local_port: u16,
    managed_userspace: bool,
) -> Option<TailscaleProbe> {
    let bin = bin.to_path_buf();
    let socket_arg = socket.map(|sock| format!("--socket={}", sock.display()));
    let out = crate::spawn_blocking(move || {
        let mut cmd = std::process::Command::new(bin);
        if let Some(arg) = socket_arg {
            cmd.arg(arg);
        }
        cmd.args(["status", "--json"]);
        crate::routes::update::run_command_bounded(
            &mut cmd,
            Duration::from_secs(TAILSCALE_PROBE_TIMEOUT_SECS),
            "routes::remote_access::tailscale_status",
        )
    })
    .await
    .ok()??;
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
    if let Ok(managed_sock) = tailscale_socket_path(data_dir, false) {
        let present = tokio::fs::symlink_metadata(&managed_sock)
            .await
            .is_ok_and(|meta| !meta.file_type().is_symlink());
        if present {
            if let Some(managed) =
                probe_tailscale_with_socket(&bin, Some(&managed_sock), local_port, true).await
            {
                return managed;
            }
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
    TAILSCALE_APP_QRS
        .get_or_init(|| {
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
        })
        .clone()
}

fn build_connect_payload(url: &str) -> Value {
    let label = extract_host(url).unwrap_or_else(|| "Tofu".to_owned());
    let deep_link = build_app_deep_link(url, &label);
    json!({
        "url": url,
        "name": label,
        "deep_link": deep_link,
        "app_qr": CONNECT_APP_QR_CACHE.get_or_encode(&deep_link),
        "web_qr": CONNECT_WEB_QR_CACHE.get_or_encode(url),
    })
}

fn frp_derived_url(cfg: &RemoteAccessConfig) -> Option<String> {
    if cfg.provider != TunnelProvider::Frp {
        return None;
    }
    if let Some(domain) = cfg
        .frp_custom_domain
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(format!("https://{domain}"))
    } else if let (Some(addr), Some(port)) = (cfg.frp_server_addr.as_deref(), cfg.frp_remote_port) {
        Some(format!("http://{addr}:{port}"))
    } else {
        None
    }
}

fn system_tailscale_fallback_url(
    runtime: &TunnelRuntimeSnapshot,
    tailscale: &TailscaleProbe,
) -> Option<String> {
    if !tailscale.running || tailscale.managed_userspace {
        return None;
    }
    if runtime.provider == TunnelProvider::Tailscale && runtime.state == TunnelState::Error {
        return None;
    }
    tailscale.suggested_url.clone()
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct OriginKey {
    scheme: String,
    host: String,
    port: u16,
}

fn origin_key(raw: &str) -> Option<OriginKey> {
    let parsed = url::Url::parse(raw).ok()?;
    let scheme = parsed.scheme().to_ascii_lowercase();
    if !matches!(scheme.as_str(), "http" | "https") {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_matches(['[', ']'])
        .to_ascii_lowercase();
    if host.is_empty() {
        return None;
    }
    let port = parsed.port_or_known_default()?;
    Some(OriginKey { scheme, host, port })
}

fn parse_authority_origin(scheme: &str, raw_authority: &str) -> Option<OriginKey> {
    let trimmed = raw_authority.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|c| {
            c.is_control() || c.is_whitespace() || matches!(c, '@' | '/' | '?' | '#' | ',')
        })
    {
        return None;
    }
    let authority: http::uri::Authority = trimmed.parse().ok()?;
    origin_key(&format!("{scheme}://{authority}"))
}

fn insert_tailscale_allowed_origins(
    allowed: &mut BTreeSet<OriginKey>,
    local_port: u16,
    runtime: &TunnelRuntimeSnapshot,
    tailscale: &TailscaleProbe,
) {
    let userspace_running =
        runtime.provider == TunnelProvider::Tailscale && runtime.state == TunnelState::Running;
    if !tailscale.running || (tailscale.managed_userspace && !userspace_running) {
        return;
    }
    if let Some(ref url) = tailscale.suggested_url {
        if let Some(key) = origin_key(url) {
            allowed.insert(key);
        }
    }
    if let Some(ref dns) = tailscale.dns_name {
        if let Some(key) = origin_key(&format!("http://{dns}:{local_port}")) {
            allowed.insert(key);
        }
    }
    if let Some(ref ip) = tailscale.tailscale_ip {
        if let Some(key) = origin_key(&format!("http://{ip}:{local_port}")) {
            allowed.insert(key);
        }
    }
}

fn collect_allowed_mobile_link_origins(
    headers: &HeaderMap,
    local_port: u16,
    lan_url: Option<&str>,
    runtime: &TunnelRuntimeSnapshot,
    cfg: &RemoteAccessConfig,
    canonical_public_url: Option<&str>,
    tailscale: Option<&TailscaleProbe>,
) -> BTreeSet<OriginKey> {
    let mut allowed = BTreeSet::new();

    let forwarded_proto = headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "http" | "https"))
        .unwrap_or_else(|| "http".to_owned());
    let forwarded_host = headers
        .get("x-forwarded-host")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let host_header = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    if let Some(fh) = forwarded_host {
        if let Some(key) = parse_authority_origin(&forwarded_proto, fh) {
            allowed.insert(key);
        }
        if let Some(h) = host_header {
            if let Some(key) = parse_authority_origin("http", h) {
                allowed.insert(key);
            }
        }
    } else if let Some(h) = host_header {
        if let Some(key) = parse_authority_origin(&forwarded_proto, h) {
            allowed.insert(key);
        }
    }

    for loopback in [
        format!("http://127.0.0.1:{local_port}"),
        format!("http://localhost:{local_port}"),
        format!("http://[::1]:{local_port}"),
    ] {
        if let Some(key) = origin_key(&loopback) {
            allowed.insert(key);
        }
    }

    if let Some(url) = lan_url {
        if let Some(key) = origin_key(url) {
            allowed.insert(key);
        }
    }

    if runtime.state == TunnelState::Running {
        if let Some(ref url) = runtime.public_url {
            if let Some(key) = origin_key(url) {
                allowed.insert(key);
            }
        }
    }

    if let Some(ref url) = cfg.custom_public_url {
        if let Some(key) = origin_key(url) {
            allowed.insert(key);
        }
    }
    if let Some(url) = frp_derived_url(cfg) {
        if let Some(key) = origin_key(&url) {
            allowed.insert(key);
        }
    }
    if let Some(url) = canonical_public_url {
        if let Some(key) = origin_key(url) {
            allowed.insert(key);
        }
    }

    if let Some(ts) = tailscale {
        insert_tailscale_allowed_origins(&mut allowed, local_port, runtime, ts);
    }

    allowed
}

fn is_mobile_link_url_allowed(candidate: &str, allowed: &BTreeSet<OriginKey>) -> bool {
    origin_key(candidate).is_some_and(|key| allowed.contains(&key))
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
    let (runtime, tailscale) = match routes.remote_access_supervisor() {
        Some(sup) => {
            let (snap, probe) = sup
                .snapshot_with_tailscale_probe(Some(&data_dir), true, |dir, port| async move {
                    probe_tailscale(&dir, port).await
                })
                .await;
            (snap, probe.unwrap_or_default())
        }
        None => (
            TunnelRuntimeSnapshot {
                provider: cfg.provider,
                ..Default::default()
            },
            probe_tailscale(&data_dir, local_port).await,
        ),
    };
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
                .then(|| system_tailscale_fallback_url(&runtime, &tailscale))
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

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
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
        let (runtime, tailscale) = match routes.remote_access_supervisor() {
            Some(sup) => {
                let (snap, probe) = sup
                    .snapshot_with_tailscale_probe(Some(&data_dir), true, |dir, port| async move {
                        probe_tailscale(&dir, port).await
                    })
                    .await;
                (snap, probe.unwrap_or_default())
            }
            None => (
                TunnelRuntimeSnapshot {
                    provider: cfg.provider,
                    ..Default::default()
                },
                probe_tailscale(&data_dir, local_port).await,
            ),
        };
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
                    .then(|| system_tailscale_fallback_url(&runtime, &tailscale))
                    .flatten()
            });
        let connect = effective_url.as_deref().map(build_connect_payload);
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
                let connect = runtime.public_url.as_deref().map(build_connect_payload);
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
        let runtime = match routes.remote_access_supervisor() {
            Some(sup) => sup.snapshot().await,
            None => TunnelRuntimeSnapshot::default(),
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
        let canonical_public_url = std::env::var("TOFU_PUBLIC_URL")
            .ok()
            .and_then(|s| normalize_public_url(&s).ok());
        let lan_url = detect_lan_url(local_port).map(|(url, _)| url);
        let target_url = match explicit_url {
            Ok(Some(u)) => {
                let mut allowed = collect_allowed_mobile_link_origins(
                    headers,
                    local_port,
                    lan_url.as_deref(),
                    &runtime,
                    &cfg,
                    canonical_public_url.as_deref(),
                    None,
                );
                if !is_mobile_link_url_allowed(&u, &allowed) {
                    let ts = probe_tailscale(&data_dir, local_port).await;
                    insert_tailscale_allowed_origins(&mut allowed, local_port, &runtime, &ts);
                }
                if !is_mobile_link_url_allowed(&u, &allowed) {
                    return v4_problem_with_code(
                        method,
                        StatusCode::BAD_REQUEST,
                        "mobile_link_origin_not_allowed",
                        "Mobile login URL origin must match this server, a detected LAN address, an active tunnel, or the configured public URL.",
                        path,
                        request_id,
                    );
                }
                u
            }
            Ok(None) => {
                let runtime_url = (runtime.state == TunnelState::Running)
                    .then(|| runtime.public_url.clone())
                    .flatten();
                let candidate = match runtime_url
                    .or_else(|| cfg.custom_public_url.clone())
                    .or_else(|| frp_derived_url(&cfg))
                    .or(canonical_public_url)
                {
                    Some(u) => Some(u),
                    None => {
                        let ts = probe_tailscale(&data_dir, local_port).await;
                        system_tailscale_fallback_url(&runtime, &ts)
                    }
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

    /// Materialize an executable script inside a short-lived `/bin/sh` child so
    /// the multi-threaded test process never holds a writable fd to the inode
    /// (preventing Linux `ETXTBSY` races under concurrent `Command::spawn`).
    #[cfg(unix)]
    fn write_exec_script(path: &Path, script: &str) {
        use std::io::Write as _;

        let parent = path.parent().unwrap();
        std::fs::create_dir_all(parent).unwrap();
        let mut child = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                r#"tmp="$1.tmp.$$"; cat > "$tmp" && chmod 755 "$tmp" && mv -f "$tmp" "$1""#,
                "_",
            ])
            .arg(path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn /bin/sh to write fixture script");
        if let Some(mut stdin) = child.stdin.take() {
            stdin
                .write_all(script.as_bytes())
                .expect("write fixture script bytes");
        }
        let status = child.wait().expect("wait for fixture script writer");
        assert!(
            status.success(),
            "fixture script writer exited with {status}"
        );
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

    impl RemoteAccessSupervisor {
        async fn start_quick_tunnel_for_test(
            &self,
            bin: &Path,
            proxy_env: Option<&str>,
            direct_mode: bool,
            wait_duration: Duration,
        ) -> Result<TunnelRuntimeSnapshot, (StatusCode, &'static str, String)> {
            let my_epoch = self.lifecycle_epoch.fetch_add(1, Ordering::SeqCst) + 1;
            self.url_ready.notify_waiters();
            let _lifecycle = self.lifecycle_lock.lock().await;
            if self.lifecycle_superseded(my_epoch) {
                return Ok(self.snapshot_for_data_dir(None).await);
            }
            let _ = self.stop_locked().await;
            self.start_quick_tunnel_with_wait(
                bin,
                self.local_port(),
                CloudflareProtocol::Http2,
                proxy_env,
                direct_mode,
                my_epoch,
                wait_duration,
            )
            .await
        }
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    fn admin_principal() -> AuthContext {
        AuthContext {
            key_id: "k_test".to_owned(),
            name: "test-admin".to_owned(),
            scopes: BTreeSet::from([ADMIN_SCOPE.to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(1),
            account_user_id: "1".to_owned(),
            tenant_id: Some("default".to_owned()),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tailscale_serve_failure_sets_error_and_extracts_enable_url() {
        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(data_dir.join("config")).unwrap();
        let flag_file = tmp.path().join("ts_authed");

        let fake_tsd = data_dir.join("bin").join("tailscaled");
        write_exec_script(
            &fake_tsd,
            "#!/bin/sh\nSOCK=\"\"\nfor arg in \"$@\"; do\n  case \"$arg\" in --socket=*) SOCK=\"${arg#--socket=}\" ;; esac\ndone\n[ -n \"$SOCK\" ] && touch \"$SOCK\"\nexec sleep 30\n",
        );

        let fake_ts = data_dir.join("bin").join("tailscale");
        write_exec_script(
            &fake_ts,
            &format!(
                "#!/bin/sh\nSOCK=\"\"\nCMD=\"\"\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    --socket=*) SOCK=\"${{arg#--socket=}}\" ;;\n    status|up|serve) if [ -z \"$CMD\" ]; then CMD=\"$arg\"; fi ;;\n  esac\ndone\nif [ -z \"$SOCK\" ]; then exit 1; fi\ncase \"$CMD\" in\n  status)\n    if [ -f \"{flag}\" ]; then\n      echo '{{\"BackendState\":\"Running\",\"Self\":{{\"DNSName\":\"tofu-home.tailnet.ts.net.\",\"TailscaleIPs\":[\"100.64.9.9\"]}}}}'\n    else\n      echo '{{\"BackendState\":\"NeedsLogin\",\"AuthURL\":\"https://login.tailscale.com/a/testqr77\"}}'\n    fi\n    ;;\n  up)\n    echo 'https://login.tailscale.com/a/testqr77' >&2\n    while [ ! -f \"{flag}\" ]; do sleep 0.02; done\n    exit 0\n    ;;\n  serve)\n    echo 'Serve is not enabled on your tailnet.' >&2\n    echo 'To enable, visit: https://login.tailscale.com/f/serve?node=nABC123' >&2\n    exit 1\n    ;;\nesac\n",
                flag = flag_file.display(),
            ),
        );

        let protected = ProtectedHosts::default();
        let sup = Arc::new(RemoteAccessSupervisor::new(15000, protected.clone()));
        let routes = NativeRoutes::with_store(Arc::new(NoopStore))
            .with_data_dir(&data_dir)
            .with_remote_access_supervisor(Arc::clone(&sup));
        let cfg = RemoteAccessConfig {
            provider: TunnelProvider::Tailscale,
            ..Default::default()
        };

        let snap1 = sup.start_with_config(&routes, 1, &cfg).await.unwrap();
        assert_eq!(snap1.state, TunnelState::NeedsAuth, "snap1={snap1:?}");

        std::fs::write(&flag_file, b"ok").unwrap();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let snap2 = sup.snapshot_for_data_dir(Some(&data_dir)).await;
        assert_eq!(snap2.state, TunnelState::Error, "snap2={snap2:?}");
        assert_eq!(
            snap2.last_error_code.as_deref(),
            Some(ERROR_CODE_TAILSCALE_SERVE_NOT_ENABLED)
        );
        assert_eq!(
            snap2.serve_enable_url.as_deref(),
            Some("https://login.tailscale.com/f/serve?node=nABC123")
        );
        assert!(snap2.public_url.is_none());
        assert!(!protected.contains("tofu-home.tailnet.ts.net"));
        {
            let guard = sup.inner.lock().await;
            assert!(!guard.tailscale_serve_configured);
            assert!(guard.tailscale_daemon.is_none());
        }
        // Managed userspace or errored Tailscale probe must never produce a fallback connect URL.
        let running_userspace = TailscaleProbe {
            installed: true,
            daemon_installed: true,
            running: true,
            managed_userspace: true,
            suggested_url: Some("http://tofu-home.tailnet.ts.net:15000".to_owned()),
            ..Default::default()
        };
        assert_eq!(
            system_tailscale_fallback_url(&snap2, &running_userspace),
            None
        );
        let running_system = TailscaleProbe {
            managed_userspace: false,
            ..running_userspace
        };
        assert_eq!(system_tailscale_fallback_url(&snap2, &running_system), None);

        // Also verify direct already-logged-in startup fails truthfully with tailscale_serve_failed
        // when `serve` exits non-zero without an enable URL.
        write_exec_script(
            &fake_ts,
            "#!/bin/sh\nSOCK=\"\"\nCMD=\"\"\nfor arg in \"$@\"; do\n  case \"$arg\" in\n    --socket=*) SOCK=\"${arg#--socket=}\" ;;\n    status|serve) if [ -z \"$CMD\" ]; then CMD=\"$arg\"; fi ;;\n  esac\ndone\nif [ -z \"$SOCK\" ]; then exit 1; fi\nif [ \"$CMD\" = \"status\" ]; then\n  echo '{\"BackendState\":\"Running\",\"Self\":{\"DNSName\":\"tofu-home.tailnet.ts.net.\",\"TailscaleIPs\":[\"100.64.9.9\"]}}'\n  exit 0\nfi\necho 'permission denied: ACL blocks serve' >&2\nexit 1\n",
        );
        let snap3 = sup.start_with_config(&routes, 1, &cfg).await.unwrap();
        assert_eq!(snap3.state, TunnelState::Error, "snap3={snap3:?}");
        assert_eq!(
            snap3.last_error_code.as_deref(),
            Some(ERROR_CODE_TAILSCALE_SERVE_FAILED)
        );
        assert!(snap3.serve_enable_url.is_none());
        assert!(snap3.public_url.is_none());
        assert!(!sup.inner.lock().await.tailscale_serve_configured);

        let _ = sup.stop().await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quick_tunnel_proxy_429_direct_fallback_timeout_preserves_error_and_kills_child() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("fallback.pid");
        let fake_cf = tmp.path().join("cloudflared");
        write_exec_script(
            &fake_cf,
            &format!(
                "#!/bin/sh\nif [ -n \"$HTTPS_PROXY\" ]; then\n  echo 'quick tunnel provisioning failed with status 429' >&2\n  exit 1\nfi\necho \"$$\" > \"{pid}\"\necho 'INF Requesting new quick Tunnel on trycloudflare.com...' >&2\nexec sleep 30\n",
                pid = pid_file.display(),
            ),
        );

        let sup = RemoteAccessSupervisor::new(15000, ProtectedHosts::default());
        let snap = sup
            .start_quick_tunnel_for_test(
                &fake_cf,
                Some("http://127.0.0.1:7890"),
                false,
                Duration::from_millis(180),
            )
            .await
            .unwrap();
        assert_eq!(snap.state, TunnelState::Error, "snap={snap:?}");
        assert_eq!(
            snap.last_error_code.as_deref(),
            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED)
        );
        assert_eq!(snap.egress_mode.as_deref(), Some("direct_fallback"));
        assert!(snap.public_url.is_none());
        assert!(
            snap.last_error
                .as_deref()
                .is_some_and(|m| m.contains("timed out") && m.contains("Tailscale")),
            "unexpected detail: {:?}",
            snap.last_error
        );
        assert!(sup.inner.lock().await.managed.is_none());
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            !pid_is_alive(pid),
            "fallback child {pid} leaked after timeout"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn quick_tunnel_late_429_transitions_to_error_and_terminates_matching_child() {
        let tmp = tempfile::tempdir().unwrap();
        let pid_file = tmp.path().join("late.pid");
        let trigger_file = tmp.path().join("emit_429");
        let fake_cf = tmp.path().join("cloudflared");
        write_exec_script(
            &fake_cf,
            &format!(
                "#!/bin/sh\necho \"$$\" > \"{pid}\"\necho 'INF Requesting new quick Tunnel on trycloudflare.com...' >&2\nwhile [ ! -f \"{trig}\" ]; do sleep 0.02; done\necho 'quick tunnel provisioning failed with status 429' >&2\nexec sleep 30\n",
                pid = pid_file.display(),
                trig = trigger_file.display(),
            ),
        );

        let sup = RemoteAccessSupervisor::new(15000, ProtectedHosts::default());
        let snap = sup
            .start_quick_tunnel_for_test(&fake_cf, None, true, Duration::from_millis(120))
            .await
            .unwrap();
        assert_eq!(snap.state, TunnelState::Starting, "snap={snap:?}");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(
            pid_is_alive(pid),
            "child should still be alive before late 429"
        );
        let old_gen = sup.inner.lock().await.generation;

        std::fs::write(&trigger_file, b"go").unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        let mut final_snap = sup.snapshot().await;
        while tokio::time::Instant::now() < deadline && final_snap.state == TunnelState::Starting {
            tokio::time::sleep(Duration::from_millis(30)).await;
            final_snap = sup.snapshot().await;
        }
        assert_eq!(final_snap.state, TunnelState::Error, "final={final_snap:?}");
        assert_eq!(
            final_snap.last_error_code.as_deref(),
            Some(ERROR_CODE_QUICK_TUNNEL_RATE_LIMITED)
        );
        // Wait briefly for `ManagedChild::stop` inside the reader task to finish reaping.
        let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while tokio::time::Instant::now() < reap_deadline && pid_is_alive(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(sup.inner.lock().await.managed.is_none());
        assert!(
            !pid_is_alive(pid),
            "late-429 child {pid} was not terminated"
        );

        // Starting a newer tunnel and terminating the stale generation must leave the new child intact.
        let pid2_file = tmp.path().join("new.pid");
        let fake_cf_ok = tmp.path().join("cloudflared-ok");
        write_exec_script(
            &fake_cf_ok,
            &format!(
                "#!/bin/sh\necho \"$$\" > \"{pid}\"\necho 'INF |  https://fresh-99aa.trycloudflare.com  |' >&2\nexec sleep 30\n",
                pid = pid2_file.display(),
            ),
        );
        let snap2 = sup
            .start_quick_tunnel_for_test(&fake_cf_ok, None, true, Duration::from_secs(2))
            .await
            .unwrap();
        assert_eq!(snap2.state, TunnelState::Running);
        let pid2: u32 = std::fs::read_to_string(&pid2_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        sup.terminate_managed_child_for_generation(old_gen).await;
        assert!(
            pid_is_alive(pid2),
            "newer tunnel child {pid2} must not be killed"
        );
        assert_eq!(sup.snapshot().await.state, TunnelState::Running);
        let _ = sup.stop().await;
    }

    #[test]
    fn find_binary_with_suffix_handles_windows_exe_and_unix_names() {
        let tmp = tempfile::tempdir().unwrap();
        let dir1 = tmp.path().join("d1");
        let dir2 = tmp.path().join("d2");
        std::fs::create_dir_all(&dir1).unwrap();
        std::fs::create_dir_all(&dir2).unwrap();
        std::fs::write(dir1.join("cloudflared.exe"), b"").unwrap();
        std::fs::write(dir1.join("tailscale.exe"), b"").unwrap();
        std::fs::write(dir1.join("frpc"), b"").unwrap();
        std::fs::write(dir1.join("UPPER.EXE"), b"").unwrap();
        std::fs::write(dir2.join("cloudflared"), b"").unwrap();
        std::fs::write(dir2.join("frpc.exe"), b"").unwrap();

        let dirs = [dir1.as_path(), dir2.as_path()];
        assert_eq!(
            find_binary_with_suffix("cloudflared", dirs, ".exe"),
            Some(dir1.join("cloudflared.exe"))
        );
        assert_eq!(
            find_binary_with_suffix("cloudflared.exe", dirs, ".exe"),
            Some(dir1.join("cloudflared.exe"))
        );
        assert_eq!(
            find_binary_with_suffix("UPPER.EXE", dirs, ".exe"),
            Some(dir1.join("UPPER.EXE"))
        );
        assert_eq!(
            find_binary_with_suffix("frpc", dirs, ".exe"),
            Some(dir2.join("frpc.exe"))
        );
        assert_eq!(
            find_binary_with_suffix("cloudflared", dirs, ""),
            Some(dir2.join("cloudflared"))
        );
        assert_eq!(
            find_binary_with_suffix("frpc", dirs, ""),
            Some(dir1.join("frpc"))
        );
        assert_eq!(find_binary_with_suffix("tailscale", dirs, ""), None);
        assert_eq!(find_binary_with_suffix("", dirs, ".exe"), None);
    }

    #[test]
    fn qr_cache_returns_identical_bytes_and_updates_on_url_change() {
        use std::sync::atomic::AtomicUsize;

        let slot = CachedQrSlot::new();
        let calls = AtomicUsize::new(0);
        let encode = |payload: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            qr_png_data_uri(payload)
        };

        let url_a = "https://alpha.trycloudflare.com";
        let url_b = "https://beta.trycloudflare.com";
        let expected_a = qr_png_data_uri(url_a);
        let expected_b = qr_png_data_uri(url_b);
        assert!(expected_a.is_some());
        assert_ne!(expected_a, expected_b);

        assert_eq!(slot.get_or_encode_with(url_a, encode), expected_a);
        assert_eq!(slot.get_or_encode_with(url_a, encode), expected_a);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        assert_eq!(slot.get_or_encode_with(url_b, encode), expected_b);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(slot.get_or_encode_with(url_b, encode), expected_b);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        let app_qrs = build_tailscale_app_qrs();
        assert_eq!(app_qrs, build_tailscale_app_qrs());
        assert_eq!(
            app_qrs["universal"]["qr"].as_str(),
            qr_png_data_uri(TAILSCALE_DOWNLOAD_UNIVERSAL_URL).as_deref()
        );
    }

    #[tokio::test]
    async fn status_snapshot_probes_tailscale_at_most_once() {
        use std::sync::atomic::AtomicUsize;

        let tmp = tempfile::tempdir().unwrap();
        let sup = RemoteAccessSupervisor::new(15000, ProtectedHosts::default());
        {
            let mut guard = sup.inner.lock().await;
            guard.snapshot.provider = TunnelProvider::Tailscale;
            guard.snapshot.state = TunnelState::NeedsAuth;
        }
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let (snap, probe) = sup
            .snapshot_with_tailscale_probe(Some(tmp.path()), true, move |_dir, _port| async move {
                calls_ref.fetch_add(1, Ordering::SeqCst);
                TailscaleProbe {
                    installed: true,
                    daemon_installed: true,
                    running: false,
                    managed_userspace: true,
                    auth_url: Some("https://login.tailscale.com/a/once123".to_owned()),
                    ..Default::default()
                }
            })
            .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(snap.state, TunnelState::NeedsAuth);
        assert_eq!(
            probe.and_then(|p| p.auth_url).as_deref(),
            Some("https://login.tailscale.com/a/once123")
        );
    }

    #[tokio::test]
    async fn mobile_link_validates_allowed_origins_and_sets_no_store() {
        use http_body_util::BodyExt;

        let mut headers = HeaderMap::new();
        headers.insert(header::HOST, HeaderValue::from_static("panel.example.com"));
        headers.insert("x-forwarded-proto", HeaderValue::from_static("https"));
        let runtime = TunnelRuntimeSnapshot {
            state: TunnelState::Running,
            provider: TunnelProvider::CloudflareQuick,
            public_url: Some("https://active-123.trycloudflare.com".to_owned()),
            ..Default::default()
        };
        let cfg = RemoteAccessConfig {
            provider: TunnelProvider::CloudflareNamed,
            custom_public_url: Some("https://named.example.com".to_owned()),
            ..Default::default()
        };
        let sys_ts = TailscaleProbe {
            installed: true,
            daemon_installed: true,
            running: true,
            managed_userspace: false,
            dns_name: Some("my-mac.tailnet.ts.net".to_owned()),
            tailscale_ip: Some("100.64.1.2".to_owned()),
            suggested_url: Some("http://my-mac.tailnet.ts.net:15000".to_owned()),
            ..Default::default()
        };
        let allowed = collect_allowed_mobile_link_origins(
            &headers,
            15000,
            Some("http://192.168.1.42:15000"),
            &runtime,
            &cfg,
            Some("https://canonical.example.com"),
            Some(&sys_ts),
        );

        for ok in [
            "https://panel.example.com",
            "https://panel.example.com/proxy/15000",
            "http://127.0.0.1:15000",
            "http://localhost:15000",
            "http://192.168.1.42:15000",
            "https://active-123.trycloudflare.com",
            "https://named.example.com",
            "https://canonical.example.com",
            "http://my-mac.tailnet.ts.net:15000",
            "http://100.64.1.2:15000",
        ] {
            assert!(
                is_mobile_link_url_allowed(ok, &allowed),
                "expected allow: {ok}"
            );
        }
        for bad in [
            "https://evil.example.com",
            "https://panel.example.com.evil.com",
            "https://evil-123.trycloudflare.com",
            "http://panel.example.com",
            "http://127.0.0.1:9999",
            "http://evil.tailnet.ts.net:15000",
        ] {
            assert!(
                !is_mobile_link_url_allowed(bad, &allowed),
                "expected reject: {bad}"
            );
        }

        // Stopped/errored tunnel URL and unrunning userspace Tailscale must not be allowed.
        let err_runtime = TunnelRuntimeSnapshot {
            state: TunnelState::Error,
            provider: TunnelProvider::Tailscale,
            public_url: Some("https://stale.trycloudflare.com".to_owned()),
            ..Default::default()
        };
        let userspace_ts = TailscaleProbe {
            managed_userspace: true,
            ..sys_ts
        };
        let strict_allowed = collect_allowed_mobile_link_origins(
            &HeaderMap::new(),
            15000,
            None,
            &err_runtime,
            &RemoteAccessConfig::default(),
            None,
            Some(&userspace_ts),
        );
        assert!(!is_mobile_link_url_allowed(
            "https://stale.trycloudflare.com",
            &strict_allowed
        ));
        assert!(!is_mobile_link_url_allowed(
            "http://my-mac.tailnet.ts.net:15000",
            &strict_allowed
        ));

        // End-to-end handler check: rejects external origin with 400 and sets Cache-Control: no-store.
        let tmp = tempfile::tempdir().unwrap();
        let sup = Arc::new(RemoteAccessSupervisor::new(
            15000,
            ProtectedHosts::default(),
        ));
        let routes = NativeRoutes::with_store(Arc::new(NoopStore))
            .with_data_dir(tmp.path())
            .with_remote_access_supervisor(sup);
        let admin = admin_principal();
        let mut req_headers = HeaderMap::new();
        req_headers.insert(header::HOST, HeaderValue::from_static("127.0.0.1:15000"));
        req_headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );

        let rejected = handle(
            &routes,
            &Method::POST,
            MOBILE_LINK_PATH,
            &req_headers,
            br#"{"url":"https://evil.example.com"}"#,
            Some(&admin),
            "req-1",
        )
        .await
        .unwrap();
        assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
        let rej_bytes = rejected.into_body().collect().await.unwrap().to_bytes();
        let rej_text = String::from_utf8_lossy(&rej_bytes);
        assert!(
            rej_text.contains("mobile_link_origin_not_allowed"),
            "unexpected body: {rej_text}"
        );

        let accepted = handle(
            &routes,
            &Method::POST,
            MOBILE_LINK_PATH,
            &req_headers,
            br#"{"url":"http://127.0.0.1:15000","label":"Phone"}"#,
            Some(&admin),
            "req-2",
        )
        .await
        .unwrap();
        assert_eq!(accepted.status(), StatusCode::CREATED);
        assert_eq!(
            accepted
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        assert_eq!(
            accepted
                .headers()
                .get(header::REFERRER_POLICY)
                .and_then(|v| v.to_str().ok()),
            Some("no-referrer")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn concurrent_starts_serialize_without_overlap_or_orphans() {
        let tmp = tempfile::tempdir().unwrap();
        let pids_dir = tmp.path().join("pids");
        std::fs::create_dir_all(&pids_dir).unwrap();
        let overlap_file = tmp.path().join("overlap");
        let fake_cf = tmp.path().join("cloudflared");
        write_exec_script(
            &fake_cf,
            &format!(
                "#!/bin/sh\nfor f in \"{pids}\"/*; do\n  [ -e \"$f\" ] || continue\n  other=$(basename \"$f\")\n  if [ \"$other\" != \"$$\" ] && kill -0 \"$other\" 2>/dev/null; then\n    echo \"overlap $$ vs $other\" >> \"{overlap}\"\n  fi\ndone\ntouch \"{pids}/$$\"\nsleep 0.08\necho \"INF |  https://serial-$$.trycloudflare.com  |\" >&2\nexec sleep 30\n",
                pids = pids_dir.display(),
                overlap = overlap_file.display(),
            ),
        );

        let sup = Arc::new(RemoteAccessSupervisor::new(
            15000,
            ProtectedHosts::default(),
        ));
        let (r1, r2, r3, r4) = tokio::join!(
            sup.start_quick_tunnel_for_test(&fake_cf, None, true, Duration::from_secs(3)),
            sup.start_quick_tunnel_for_test(&fake_cf, None, true, Duration::from_secs(3)),
            sup.start_quick_tunnel_for_test(&fake_cf, None, true, Duration::from_secs(3)),
            sup.start_quick_tunnel_for_test(&fake_cf, None, true, Duration::from_secs(3)),
        );
        let results = [r1.unwrap(), r2.unwrap(), r3.unwrap(), r4.unwrap()];
        assert!(
            results.iter().any(|s| s.state == TunnelState::Running),
            "expected at least one running result: {results:?}"
        );
        assert!(
            !overlap_file.exists(),
            "detected overlapping spawns: {}",
            std::fs::read_to_string(&overlap_file).unwrap_or_default()
        );
        assert_eq!(sup.snapshot().await.state, TunnelState::Running);

        let alive_pids = || -> Vec<u32> {
            std::fs::read_dir(&pids_dir)
                .unwrap()
                .filter_map(|e| e.ok()?.file_name().to_string_lossy().parse::<u32>().ok())
                .filter(|pid| pid_is_alive(*pid))
                .collect()
        };
        assert_eq!(alive_pids().len(), 1, "expected exactly 1 live child");

        let stopped = sup.stop().await;
        assert_eq!(stopped.state, TunnelState::Stopped);
        assert!(
            alive_pids().is_empty(),
            "orphans remained after stop: {:?}",
            alive_pids()
        );

        // Concurrent stop cancels an in-flight slow start immediately without waiting out 10 s.
        let slow_cf = tmp.path().join("cloudflared-slow");
        write_exec_script(
            &slow_cf,
            &format!(
                "#!/bin/sh\ntouch \"{pids}/$$\"\nexec sleep 30\n",
                pids = pids_dir.display(),
            ),
        );
        let started_at = tokio::time::Instant::now();
        let sup_bg = Arc::clone(&sup);
        let slow_path = slow_cf.clone();
        let start_handle = tokio::spawn(async move {
            sup_bg
                .start_quick_tunnel_for_test(&slow_path, None, true, Duration::from_secs(10))
                .await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        let stop_snap = sup.stop().await;
        let start_snap = start_handle.await.unwrap().unwrap();
        assert!(
            started_at.elapsed() < Duration::from_secs(3),
            "stop did not cancel in-flight start promptly"
        );
        assert_eq!(stop_snap.state, TunnelState::Stopped);
        assert_eq!(start_snap.state, TunnelState::Stopped);
        assert!(
            alive_pids().is_empty(),
            "orphans remained after cancel: {:?}",
            alive_pids()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_private_runtime_file_sets_owner_only_dir_and_file_modes() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let path = write_private_runtime_file(tmp.path(), "cf-token", b"secret-token")
            .await
            .unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"secret-token");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_private_runtime_file_fails_closed_on_rng_error_and_refuses_symlinks() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let err = write_private_runtime_file_with_suffix(
            tmp.path(),
            "cf-token",
            b"secret-token",
            Err("CSPRNG read failed".to_owned()),
        )
        .await
        .unwrap_err();
        assert!(err.contains("CSPRNG"), "unexpected error: {err}");
        assert!(!tmp.path().join("runtime").exists());

        let runtime_dir = tmp.path().join("runtime").join("remote-access");
        std::fs::create_dir_all(&runtime_dir).unwrap();
        let victim = tmp.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        symlink(&victim, runtime_dir.join("cf-token-fixed")).unwrap();
        assert!(write_private_runtime_file_with_suffix(
            tmp.path(),
            "cf-token",
            b"overwrite",
            Ok("fixed".to_owned()),
        )
        .await
        .is_err());
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn stop_until_does_not_hang_when_lifecycle_lock_is_held() {
        let sup = Arc::new(RemoteAccessSupervisor::new(0, ProtectedHosts::default()));
        let epoch_before = sup.lifecycle_epoch.load(Ordering::SeqCst);
        let cancel_waiter = {
            let sup = Arc::clone(&sup);
            tokio::spawn(async move { sup.wait_cancelled(epoch_before).await })
        };
        tokio::task::yield_now().await;

        let _held = sup.lifecycle_lock.lock().await;
        #[cfg(unix)]
        let child_pid = {
            let child = Command::new("sleep")
                .arg("30")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()
                .expect("spawn sleep");
            let pid = child.id().expect("child pid");
            let mut guard = sup.inner.lock().await;
            guard.snapshot.state = TunnelState::Starting;
            guard.managed = Some(ManagedChild {
                child,
                temp_files: Vec::new(),
                reader_tasks: Vec::new(),
            });
            pid
        };
        let deadline = tokio::time::Instant::now() + Duration::from_millis(60);
        let outcome = tokio::time::timeout(Duration::from_millis(250), sup.stop_until(deadline))
            .await
            .expect("stop_until hung while lifecycle_lock was held");
        assert!(
            outcome.is_none(),
            "expected None when lifecycle_lock stayed held past deadline"
        );
        assert!(sup.lifecycle_epoch.load(Ordering::SeqCst) > epoch_before);
        {
            let guard = sup.inner.lock().await;
            assert_eq!(guard.snapshot.state, TunnelState::Stopped);
            assert!(guard.managed.is_none());
        }
        #[cfg(unix)]
        {
            let reap_deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while pid_is_alive(child_pid) && tokio::time::Instant::now() < reap_deadline {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(
                !pid_is_alive(child_pid),
                "child pid {child_pid} stayed alive"
            );
        }
        tokio::time::timeout(Duration::from_millis(100), cancel_waiter)
            .await
            .expect("wait_cancelled must wake immediately on stop_until")
            .expect("waiter joined");
    }

    #[test]
    fn is_usable_lan_ip_rejects_loopback_and_ipv4_mapped_loopback() {
        let parse = |s: &str| s.parse::<std::net::IpAddr>().expect("valid ip");
        assert!(!is_usable_lan_ip(parse("127.0.0.1")));
        assert!(!is_usable_lan_ip(parse("127.0.0.42")));
        assert!(!is_usable_lan_ip(parse("::1")));
        assert!(!is_usable_lan_ip(parse("::ffff:127.0.0.1")));
        assert_eq!(
            is_usable_lan_ip(parse("::ffff:127.0.0.1")),
            is_usable_lan_ip(parse("127.0.0.1"))
        );
        assert!(!is_usable_lan_ip(parse("0.0.0.0")));
        assert!(!is_usable_lan_ip(parse("::")));
        assert!(is_usable_lan_ip(parse("192.168.1.10")));
        assert!(is_usable_lan_ip(parse("::ffff:1.1.1.1")));
        assert_ne!(
            is_usable_lan_ip(parse("::ffff:127.0.0.1")),
            is_usable_lan_ip(parse("::ffff:1.1.1.1"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn tailscale_fallback_socket_uses_private_uid_scoped_dir() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::{symlink, PermissionsExt};

        let temp = tempfile::tempdir_in("/tmp").expect("tempdir");
        let long_data_dir = temp.path().join("a".repeat(96));
        let uid = rustix::process::getuid().as_raw();

        // 1. Short preferred path stays unchanged without creating fallback dirs.
        let short_data = Path::new("/tmp/short");
        assert_eq!(
            tailscale_socket_path(short_data, false).expect("short path"),
            short_data.join("runtime").join("tailscale").join("ts.sock")
        );

        // 2. Read-only lookup (create = false) fails closed without creating the fallback dir.
        assert!(tailscale_socket_path_with_env(&long_data_dir, None, temp.path(), false).is_err());

        // 3. Verified 0o700 XDG_RUNTIME_DIR is preferred when within the 96-byte budget.
        let xdg = tempfile::tempdir_in("/tmp").expect("xdg");
        std::fs::set_permissions(xdg.path(), std::fs::Permissions::from_mode(0o700))
            .expect("chmod xdg");
        let xdg_sock = tailscale_socket_path_with_env(
            &long_data_dir,
            Some(xdg.path().as_os_str()),
            temp.path(),
            true,
        )
        .expect("xdg socket");
        assert_eq!(xdg_sock.parent(), Some(xdg.path()));
        assert!(xdg_sock.as_os_str().as_bytes().len() < TAILSCALE_SOCKET_PATH_MAX_BYTES);

        // 4. Unsafe 0o755 or symlink XDG_RUNTIME_DIR is skipped in favor of a 0o700 UID-scoped temp subdir.
        let wide_xdg = tempfile::tempdir_in("/tmp").expect("wide xdg");
        std::fs::set_permissions(wide_xdg.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod wide xdg");
        let xdg_link_parent = tempfile::tempdir_in("/tmp").expect("xdg link parent");
        let xdg_link = xdg_link_parent.path().join("xdg-link");
        symlink(xdg.path(), &xdg_link).expect("symlink xdg");
        let sock_from_link = tailscale_socket_path_with_env(
            &long_data_dir,
            Some(xdg_link.as_os_str()),
            temp.path(),
            true,
        )
        .expect("fallback socket when xdg is symlink");
        assert_ne!(sock_from_link.parent(), Some(xdg_link.as_path()));
        let sock = tailscale_socket_path_with_env(
            &long_data_dir,
            Some(wide_xdg.path().as_os_str()),
            temp.path(),
            true,
        )
        .expect("fallback socket");
        let parent = sock.parent().expect("socket parent");
        let parent_name = parent.file_name().and_then(|n| n.to_str()).unwrap_or("");
        assert_eq!(sock.file_name().and_then(|n| n.to_str()), Some("ts.sock"));
        assert!(sock.as_os_str().as_bytes().len() < TAILSCALE_SOCKET_PATH_MAX_BYTES);
        assert_ne!(parent, temp.path());
        assert!(
            parent_name.starts_with(&format!("tofu-ts-{uid}-")),
            "expected UID-scoped fallback dir, got {}",
            sock.display()
        );
        let meta = std::fs::symlink_metadata(parent).expect("parent exists");
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);

        // 5. Existing 0o755 fallback subdir is refused and never chmodded.
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o755))
            .expect("chmod wide fallback");
        assert!(tailscale_socket_path_with_env(&long_data_dir, None, temp.path(), true).is_err());
        assert_eq!(
            std::fs::symlink_metadata(parent)
                .expect("meta")
                .permissions()
                .mode()
                & 0o777,
            0o755
        );

        // 6. Existing symlink fallback subdir is refused.
        let target = temp.path().join("real");
        std::fs::create_dir(&target).expect("mkdir target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o700))
            .expect("chmod target");
        std::fs::remove_dir(parent).expect("rmdir fallback");
        symlink(&target, parent).expect("symlink fallback");
        assert!(tailscale_socket_path_with_env(&long_data_dir, None, temp.path(), true).is_err());

        // 7. Oversized temp_dir exceeding the 96-byte sun_path budget fails closed.
        let deep_temp = temp.path().join("b".repeat(80));
        assert!(tailscale_socket_path_with_env(&long_data_dir, None, &deep_temp, true).is_err());
        assert!(!deep_temp.exists());
    }

    #[tokio::test]
    async fn read_bounded_async_line_handles_newlines_caps_burst_and_drains() {
        let mut normal =
            BufReader::with_capacity(5, std::io::Cursor::new(b"alpha\nbeta\r\ntail".as_slice()));
        let mut line = String::from("stale");
        assert_eq!(
            read_bounded_async_line(&mut normal, &mut line, 64)
                .await
                .unwrap(),
            6
        );
        assert_eq!(line, "alpha\n");
        assert_eq!(
            read_bounded_async_line(&mut normal, &mut line, 64)
                .await
                .unwrap(),
            6
        );
        assert_eq!(line, "beta\r\n");
        assert_eq!(
            read_bounded_async_line(&mut normal, &mut line, 64)
                .await
                .unwrap(),
            4
        );
        assert_eq!(line, "tail");
        assert_eq!(
            read_bounded_async_line(&mut normal, &mut line, 64)
                .await
                .unwrap(),
            0
        );
        assert_eq!(line, "");

        // 1 MiB line with a tiny cap must retain at most 64 bytes and drain through `\n`
        // so the subsequent line is returned intact.
        const BURST_LEN: usize = 1024 * 1024;
        let mut burst = vec![b'a'; BURST_LEN];
        burst.extend_from_slice(b"\nnext\n");
        let mut reader = BufReader::with_capacity(13, std::io::Cursor::new(burst));
        let n = read_bounded_async_line(&mut reader, &mut line, 64)
            .await
            .unwrap();
        assert_eq!(n, BURST_LEN + 1);
        assert_eq!(line.len(), 64);
        assert_eq!(line, "a".repeat(64));
        assert_eq!(
            read_bounded_async_line(&mut reader, &mut line, 64)
                .await
                .unwrap(),
            5
        );
        assert_eq!(line, "next\n");
        assert_eq!(
            read_bounded_async_line(&mut reader, &mut line, 64)
                .await
                .unwrap(),
            0
        );

        // 1 MiB newline-less stream at EOF.
        let eof_burst = vec![b'z'; BURST_LEN];
        let mut eof_reader = BufReader::with_capacity(17, std::io::Cursor::new(eof_burst));
        assert_eq!(
            read_bounded_async_line(&mut eof_reader, &mut line, 64)
                .await
                .unwrap(),
            BURST_LEN
        );
        assert_eq!(line, "z".repeat(64));
        assert_eq!(
            read_bounded_async_line(&mut eof_reader, &mut line, 64)
                .await
                .unwrap(),
            0
        );

        // Multi-byte UTF-8 split at max_bytes drops the incomplete trailing codepoint,
        // and invalid UTF-8 bytes are decoded lossily without aborting the stream.
        let mut utf8_reader =
            BufReader::with_capacity(4, std::io::Cursor::new("h\u{00e9}llo\nok\n".as_bytes()));
        assert_eq!(
            read_bounded_async_line(&mut utf8_reader, &mut line, 2)
                .await
                .unwrap(),
            7
        );
        assert_eq!(line, "h");
        assert_eq!(
            read_bounded_async_line(&mut utf8_reader, &mut line, 64)
                .await
                .unwrap(),
            3
        );
        assert_eq!(line, "ok\n");

        let mut invalid_reader = std::io::Cursor::new(b"hi\xff!\nafter\n".as_slice());
        assert_eq!(
            read_bounded_async_line(&mut invalid_reader, &mut line, 64)
                .await
                .unwrap(),
            5
        );
        assert_eq!(line, "hi\u{fffd}!\n");
        assert_eq!(
            read_bounded_async_line(&mut invalid_reader, &mut line, 64)
                .await
                .unwrap(),
            6
        );
        assert_eq!(line, "after\n");

        // Zero cap still reports non-zero bytes consumed and drains to `\n`.
        let mut zero_reader = std::io::Cursor::new(b"discard\nkeep\n".as_slice());
        assert_eq!(
            read_bounded_async_line(&mut zero_reader, &mut line, 0)
                .await
                .unwrap(),
            8
        );
        assert_eq!(line, "");
        assert_eq!(
            read_bounded_async_line(&mut zero_reader, &mut line, 16)
                .await
                .unwrap(),
            5
        );
        assert_eq!(line, "keep\n");
    }

    #[cfg(unix)]
    async fn wait_for_pid_exit_or_kill(pid: u32) -> bool {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while pid_is_alive(pid) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let alive = pid_is_alive(pid);
        if alive {
            let _ = std::process::Command::new("kill")
                .args(["-9", &pid.to_string()])
                .status();
        }
        !alive
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_tailscale_with_socket_bounds_output_and_preserves_normal_probe() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ts.sock");
        let bin = tmp.path().join("tailscale");

        // 1. Valid JSON exceeding MAX_NATIVE_JSON_BODY_BYTES is truncated and returns None
        //    rather than being buffered in full.
        let pad_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES + 262_144;
        write_exec_script(
            &bin,
            &format!(
                "#!/bin/sh\nprintf '{{\"BackendState\":\"Running\",\"pad\":\"'\nhead -c {pad_bytes} /dev/zero | tr '\\0' 'a'\nprintf '\"}}\\n'\n"
            ),
        );
        let oversized = probe_tailscale_with_socket(&bin, Some(&sock), 15000, true).await;
        assert!(
            oversized.is_none(),
            "expected oversized tailscale JSON (> MAX_NATIVE_JSON_BODY_BYTES) to be truncated and return None"
        );

        // 2. Normal JSON stdout succeeds alongside > MAX_NATIVE_JSON_BODY_BYTES stderr
        //    (verifying concurrent draining without pipe deadlock), forwards --socket,
        //    and closes stdin to /dev/null.
        write_exec_script(
            &bin,
            &format!(
                "#!/bin/sh\n[ \"$1\" = \"--socket={}\" ] || exit 2\n[ \"$2\" = \"status\" ] || exit 3\n[ \"$3\" = \"--json\" ] || exit 4\ncat >/dev/null\nhead -c {pad_bytes} /dev/zero | tr '\\0' 'e' >&2\nprintf '{{\"BackendState\":\"Running\",\"Self\":{{\"DNSName\":\"box.tailnet.ts.net.\",\"TailscaleIPs\":[\"100.64.0.2\"]}}}}\\n'\n",
                sock.display()
            ),
        );
        let probe = probe_tailscale_with_socket(&bin, Some(&sock), 15000, true)
            .await
            .expect("normal probe should succeed");
        assert!(probe.running);
        assert!(probe.managed_userspace);
        assert_eq!(probe.dns_name.as_deref(), Some("box.tailnet.ts.net"));
        assert_eq!(
            probe.suggested_url.as_deref(),
            Some("http://box.tailnet.ts.net:15000")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn probe_tailscale_with_socket_times_out_and_kills_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("tailscale");
        let pid_file = tmp.path().join("grandchild.pid");
        write_exec_script(
            &bin,
            &format!(
                "#!/bin/sh\nsleep 15 &\necho $! > \"{pid}.tmp\" && mv \"{pid}.tmp\" \"{pid}\"\nwait\n",
                pid = pid_file.display()
            ),
        );
        let started = tokio::time::Instant::now();
        let res = probe_tailscale_with_socket(&bin, None, 15000, false).await;
        assert!(res.is_none());
        assert!(
            started.elapsed() < Duration::from_secs(TAILSCALE_PROBE_TIMEOUT_SECS + 3),
            "probe took too long: {:?}",
            started.elapsed()
        );
        let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        assert!(
            wait_for_pid_exit_or_kill(grandchild_pid).await,
            "probe timeout left grandchild pid {grandchild_pid} alive"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configure_userspace_tailscale_serve_bounds_output_and_reports_spawn_error() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ts.sock");
        let bin = tmp.path().join("tailscale");
        let pad_bytes = crate::MAX_NATIVE_JSON_BODY_BYTES + 262_144;

        // 1. Missing binary yields the spawn-error message, distinct from timeout.
        let missing = tmp.path().join("does-not-exist");
        let spawn_err = configure_userspace_tailscale_serve(&missing, &sock, 15000)
            .await
            .expect_err("missing binary must fail");
        assert_eq!(spawn_err.code, ERROR_CODE_TAILSCALE_SERVE_FAILED);
        assert!(
            spawn_err
                .detail
                .starts_with("Failed to launch tailscale serve for port 15000:"),
            "unexpected detail: {}",
            spawn_err.detail
        );
        assert!(
            spawn_err
                .log_line
                .starts_with("[tofu] Tailscale serve spawn error:"),
            "unexpected log_line: {}",
            spawn_err.log_line
        );

        // 2. Runaway stderr past MAX_NATIVE_JSON_BODY_BYTES is drained on exit 0.
        write_exec_script(
            &bin,
            &format!(
                "#!/bin/sh\ncat >/dev/null\nhead -c {pad_bytes} /dev/zero | tr '\\0' 'x' >&2\nexit 0\n"
            ),
        );
        let ok = configure_userspace_tailscale_serve(&bin, &sock, 15000)
            .await
            .expect("exit 0 with large stderr should succeed");
        assert!(ok.contains("15000"));

        // 3. Bytes emitted past MAX_NATIVE_JSON_BODY_BYTES on failure are not retained.
        write_exec_script(
            &bin,
            &format!(
                "#!/bin/sh\nhead -c {pad_bytes} /dev/zero | tr '\\0' 'x' >&2\nprintf '\\nhttps://login.tailscale.com/f/serve?node=nPASTCAP\\n' >&2\nexit 1\n"
            ),
        );
        let err = configure_userspace_tailscale_serve(&bin, &sock, 15000)
            .await
            .expect_err("exit 1 must fail");
        assert_eq!(err.code, ERROR_CODE_TAILSCALE_SERVE_FAILED);
        assert!(
            err.enable_url.is_none(),
            "expected stderr past MAX_NATIVE_JSON_BODY_BYTES to be discarded, got {:?}",
            err.enable_url
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn configure_userspace_tailscale_serve_times_out_and_kills_process_group() {
        let tmp = tempfile::tempdir().unwrap();
        let sock = tmp.path().join("ts.sock");
        let bin = tmp.path().join("tailscale");
        let pid_file = tmp.path().join("grandchild.pid");
        write_exec_script(
            &bin,
            &format!(
                "#!/bin/sh\nsleep 15 &\necho $! > \"{pid}.tmp\" && mv \"{pid}.tmp\" \"{pid}\"\nwait\n",
                pid = pid_file.display()
            ),
        );
        let err = configure_userspace_tailscale_serve(&bin, &sock, 15000)
            .await
            .expect_err("hanging tailscale serve must time out");
        assert_eq!(err.code, ERROR_CODE_TAILSCALE_SERVE_FAILED);
        assert_eq!(
            err.detail,
            "Timed out waiting for tailscale serve to forward port 15000."
        );
        assert_eq!(err.log_line, "[tofu] Tailscale serve timed out.");
        let grandchild_pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("grandchild pid recorded")
            .trim()
            .parse()
            .expect("numeric pid");
        assert!(
            wait_for_pid_exit_or_kill(grandchild_pid).await,
            "tailscale serve timeout left grandchild pid {grandchild_pid} alive"
        );
    }
}
