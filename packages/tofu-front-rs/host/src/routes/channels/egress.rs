//! Shared routed HTTP & WebSocket egress helper for messaging channels.
//!
//! Respects `HTTPS_PROXY`/`HTTP_PROXY`/`ALL_PROXY`/`NO_PROXY` and managed
//! `server_config.json` proxy policy (`NetworkRoutePolicy`), supports
//! authenticated HTTP CONNECT tunneling for `wss://`, and integrates with
//! `tofu_core_utils::network_auth::mihomo_healer` so a channel target whose
//! direct or misrouted `DIRECT` path fails automatically provisions an
//! in-memory `tofu-egress` fallback listener and reconnects through it.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::IpAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use http::header::{HeaderName, HeaderValue};
use http::{Method, StatusCode};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::ServerName;
use sha1::{Digest as _, Sha1};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_tungstenite::tungstenite::{Error as WsError, Message as WsMessage};
use tokio_tungstenite::WebSocketStream;
use url::Url;

use tofu_core_utils::network_auth::mihomo_healer::{self, HealOutcome, LoopbackControllerClient};
use tofu_core_utils::network_auth::origin_key;
use tofu_core_utils::network_auth::route_specs::{
    NetworkRoutePolicy, ProxyEnvironment, RequestRoute,
};

pub(super) const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HEAL_COOLDOWN: Duration = Duration::from_secs(60);
/// Evict-only retention bound for pooled egress HTTP clients, matching
/// `crate::routes::http_client::SHARED_HTTP_CLIENT_POOL_CAPACITY`.
const HTTP_CLIENT_CACHE_CAPACITY: usize = 32;
const MAX_CONNECT_HEADER_BYTES: usize = 64 * 1024;
const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// Underlying transport stream for channel WebSockets:
/// - `Plain` / `Tls`: raw TCP or HTTP CONNECT tunnel upgraded directly via
///   `tokio-tungstenite`, preserving exact RFC 6455 Title-Case header casing
///   (`Sec-WebSocket-Key`, `Sec-WebSocket-Version`) required by strict gateways
///   such as Tencent's `Wwebsvr` (`openws.work.weixin.qq.com`).
/// - `Upgraded`: `reqwest`-upgraded fallback used for SOCKS5h proxies.
pub enum ChannelWsStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
    Upgraded(reqwest::Upgraded),
}

impl AsyncRead for ChannelWsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            Self::Upgraded(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ChannelWsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            Self::Upgraded(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            Self::Upgraded(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            Self::Upgraded(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

/// Upgraded WebSocket stream backed by direct/HTTP-CONNECT `tokio-tungstenite`
/// (with `rustls` TLS and exact Title-Case RFC 6455 headers) or `reqwest` for
/// SOCKS5h proxies.
pub type ChannelWebSocket = WebSocketStream<ChannelWsStream>;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum EgressRoute {
    Direct,
    Proxy(String),
}

#[derive(Clone, Debug)]
pub struct EgressHttpResponse {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EgressError {
    /// Failed before any request bytes reached the remote host (TCP/proxy
    /// CONNECT/TLS setup failure). Safe to failover across routes and maps to a
    /// deferred `not_connected` outbox receipt.
    ConnectFailed(String),
    /// Response read timed out after the connection was established (normal
    /// empty long-poll for WeChat `getupdates`; ambiguous for a POST send).
    ReadTimeout(String),
    /// Transport failure after the request may have been transmitted. Never
    /// retried blindly across routes for mutating requests; maps to `unknown`.
    TransportAfterSend(String),
    /// Invalid URL or header configuration.
    InvalidRequest(String),
    /// Response exceeded the safety cap.
    ResponseTooLarge,
}

impl EgressError {
    pub fn detail(&self) -> &str {
        match self {
            Self::ConnectFailed(d)
            | Self::ReadTimeout(d)
            | Self::TransportAfterSend(d)
            | Self::InvalidRequest(d) => d,
            Self::ResponseTooLarge => "Response exceeded maximum allowed size",
        }
    }

    pub fn is_connect_failed(&self) -> bool {
        matches!(self, Self::ConnectFailed(_))
    }

    pub fn is_read_timeout(&self) -> bool {
        matches!(self, Self::ReadTimeout(_))
    }
}

impl std::fmt::Display for EgressError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.detail())
    }
}

#[derive(Default)]
struct HealCache {
    /// Origin -> healed proxy listener URL (e.g. `http://127.0.0.1:17895`).
    healed_proxy: HashMap<String, String>,
    /// LRU order for `healed_proxy`, bounded by `HTTP_CLIENT_CACHE_CAPACITY`.
    healed_order: VecDeque<String>,
    /// Origin -> last heal attempt timestamp to avoid controller storms.
    last_attempt: HashMap<String, Instant>,
}

impl HealCache {
    fn get_healed_proxy(&mut self, origin: &str) -> Option<String> {
        let hit = self.healed_proxy.get(origin).cloned()?;
        if let Some(pos) = self.healed_order.iter().position(|k| k == origin) {
            self.healed_order.remove(pos);
        }
        self.healed_order.push_back(origin.to_owned());
        Some(hit)
    }

    fn record_healed_proxy(&mut self, origin: &str, proxy_url: String) {
        if let Some(existing) = self.healed_proxy.get_mut(origin) {
            *existing = proxy_url;
            if let Some(pos) = self.healed_order.iter().position(|k| k == origin) {
                self.healed_order.remove(pos);
            }
            self.healed_order.push_back(origin.to_owned());
            return;
        }
        let cap = HTTP_CLIENT_CACHE_CAPACITY.max(1);
        while self.healed_proxy.len() >= cap {
            if let Some(evicted) = self.healed_order.pop_front() {
                self.healed_proxy.remove(&evicted);
            } else {
                self.healed_proxy.clear();
                break;
            }
        }
        self.healed_proxy.insert(origin.to_owned(), proxy_url);
        self.healed_order.push_back(origin.to_owned());
    }

    fn clear_healed_proxy(&mut self, origin: &str) {
        if self.healed_proxy.remove(origin).is_some() {
            if let Some(pos) = self.healed_order.iter().position(|k| k == origin) {
                self.healed_order.remove(pos);
            }
        }
    }

    fn record_attempt(&mut self, origin: String, now: Instant) {
        self.last_attempt
            .retain(|_, prev| now.saturating_duration_since(*prev) < HEAL_COOLDOWN);
        if !self.last_attempt.contains_key(&origin) {
            let cap = HTTP_CLIENT_CACHE_CAPACITY.max(1);
            while self.last_attempt.len() >= cap {
                let Some(oldest) = self
                    .last_attempt
                    .iter()
                    .min_by_key(|(k, ts)| (**ts, k.as_str()))
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                self.last_attempt.remove(&oldest);
            }
        }
        self.last_attempt.insert(origin, now);
    }
}

fn heal_cache() -> &'static Mutex<HealCache> {
    static CACHE: OnceLock<Mutex<HealCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HealCache::default()))
}

pub fn cached_healed_proxy(origin: &str) -> Option<String> {
    heal_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get_healed_proxy(origin)
}

pub fn record_healed_proxy(origin: &str, proxy_url: String) {
    heal_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .record_healed_proxy(origin, proxy_url);
}

pub fn clear_healed_proxy(origin: &str) {
    heal_cache()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clear_healed_proxy(origin);
}

pub fn is_loopback_url(parsed: &Url) -> bool {
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.trim().to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return true;
    }
    lower
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<IpAddr>()
        .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
}

fn normalize_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let with_scheme = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let upgraded = if let Some(rest) = with_scheme.strip_prefix("socks5://") {
        format!("socks5h://{rest}")
    } else {
        with_scheme
    };
    Url::parse(&upgraded).ok()?;
    Some(upgraded)
}

fn host_matches_no_proxy(host: &str, no_proxy: &str) -> bool {
    let host_lower = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase();
    if host_lower.is_empty() {
        return false;
    }
    for entry in no_proxy.split(',') {
        let token = entry.trim().to_ascii_lowercase();
        if token.is_empty() {
            continue;
        }
        if token == "*" {
            return true;
        }
        let pattern = token
            .split(':')
            .next()
            .unwrap_or(&token)
            .trim_start_matches('.');
        if pattern.is_empty() {
            continue;
        }
        if host_lower == pattern || host_lower.ends_with(&format!(".{pattern}")) {
            return true;
        }
    }
    false
}

/// Format a URL or proxy string as origin-only (`scheme://host[:port]`),
/// stripping userinfo, path, query, and fragment. Fails closed to
/// `"[redacted-url]"` when parsing fails, the host is empty, or the scheme is
/// outside the known HTTP/WebSocket/SOCKS set so malformed URLs (including
/// embedded credentials or `bot<token>` strings) never leak into diagnostics.
pub(crate) fn redact_url_origin(raw: &str) -> String {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return "[redacted-url]".to_owned();
    };
    if !matches!(
        parsed.scheme(),
        "http" | "https" | "ws" | "wss" | "socks4" | "socks4a" | "socks5" | "socks5h"
    ) {
        return "[redacted-url]".to_owned();
    }
    let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
        return "[redacted-url]".to_owned();
    };
    match parsed.port() {
        Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
        None => format!("{}://{host}", parsed.scheme()),
    }
}

fn format_reqwest_error(err: reqwest::Error) -> String {
    err.without_url().to_string()
}

/// Send one WebSocket frame bounded by `CONNECT_TIMEOUT`.
pub(super) async fn ws_send_bounded(
    ws: &mut ChannelWebSocket,
    msg: WsMessage,
) -> Result<(), WsError> {
    ws_send_with_timeout(ws, msg, CONNECT_TIMEOUT).await
}

async fn ws_send_with_timeout<S>(
    ws: &mut WebSocketStream<S>,
    msg: WsMessage,
    timeout: Duration,
) -> Result<(), WsError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match tokio::time::timeout(timeout, ws.send(msg)).await {
        Ok(res) => res,
        Err(_) => Err(WsError::Io(io::Error::new(
            io::ErrorKind::TimedOut,
            "WebSocket send timed out",
        ))),
    }
}

/// Send a WebSocket close frame bounded by `CONNECT_TIMEOUT`, ignoring errors.
pub(super) async fn ws_close_bounded(ws: &mut ChannelWebSocket) {
    let _ = ws_send_bounded(ws, WsMessage::Close(None)).await;
}

/// Convert `ws://` / `wss://` to `http://` / `https://` for HTTP-oriented
/// route lookup, Mihomo rule matching, and HTTP/1.1 WebSocket upgrade.
pub fn to_http_url(raw_url: &str) -> Result<Url, EgressError> {
    let parsed = Url::parse(raw_url.trim()).map_err(|err| {
        EgressError::InvalidRequest(format!("Invalid URL {}: {err}", redact_url_origin(raw_url)))
    })?;
    let mut http_url = parsed.clone();
    match parsed.scheme() {
        "http" | "https" => Ok(http_url),
        "ws" => {
            http_url.set_scheme("http").map_err(|_| {
                EgressError::InvalidRequest(format!(
                    "Invalid ws URL: {}",
                    redact_url_origin(raw_url)
                ))
            })?;
            Ok(http_url)
        }
        "wss" => {
            http_url.set_scheme("https").map_err(|_| {
                EgressError::InvalidRequest(format!(
                    "Invalid wss URL: {}",
                    redact_url_origin(raw_url)
                ))
            })?;
            Ok(http_url)
        }
        _ => Err(EgressError::InvalidRequest(format!(
            "Unsupported URL scheme for {}",
            redact_url_origin(raw_url)
        ))),
    }
}

/// Pure route-candidate resolver (testable without touching process env).
pub fn resolve_route_candidates_with_env(
    http_url: &Url,
    healed_proxy: Option<&str>,
    managed_proxies: &[String],
    http_proxy: Option<&str>,
    https_proxy: Option<&str>,
    all_proxy: Option<&str>,
    no_proxy: Option<&str>,
) -> Vec<EgressRoute> {
    if is_loopback_url(http_url) {
        return vec![EgressRoute::Direct];
    }
    let mut out: Vec<EgressRoute> = Vec::new();
    let mut push_unique = |route: EgressRoute| {
        if !out.contains(&route) {
            out.push(route);
        }
    };

    // 1. Previously healed `tofu-egress` proxy takes priority for origins that
    //    earlier failed direct / misrouted-DIRECT egress.
    if let Some(healed) = healed_proxy.and_then(normalize_proxy_url) {
        push_unique(EgressRoute::Proxy(healed));
    }

    // 2. Managed routes from server_config.json (`proxy_pool` / `proxy_config`).
    for proxy in managed_proxies {
        if let Some(norm) = normalize_proxy_url(proxy) {
            push_unique(EgressRoute::Proxy(norm));
        }
    }

    // 3. Process environment proxies (honoring NO_PROXY).
    let bypassed = http_url
        .host_str()
        .zip(no_proxy)
        .is_some_and(|(host, np)| host_matches_no_proxy(host, np));
    if !bypassed {
        let primary = if http_url.scheme() == "https" {
            https_proxy.or(all_proxy).or(http_proxy)
        } else {
            http_proxy.or(all_proxy)
        };
        if let Some(norm) = primary.and_then(normalize_proxy_url) {
            push_unique(EgressRoute::Proxy(norm));
        }
    }

    // 4. Direct fallback (or primary when no proxy is configured).
    push_unique(EgressRoute::Direct);
    out
}

fn managed_proxies_from_config(http_url: &Url, config_dir: Option<&Path>) -> Vec<String> {
    let owned_dir;
    let dir = match config_dir {
        Some(dir) => dir,
        None => {
            let Some(env_dir) = std::env::var_os("TOFU_CONFIG_DIR")
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    std::env::var_os("TOFU_DATA_DIR").map(|d| {
                        let p = std::path::PathBuf::from(d);
                        let sub = p.join("config");
                        if sub.is_dir() {
                            sub
                        } else {
                            p
                        }
                    })
                })
            else {
                return Vec::new();
            };
            owned_dir = env_dir;
            &owned_dir
        }
    };
    let env = ProxyEnvironment::capture();
    let Ok(policy) = NetworkRoutePolicy::load(dir, env, std::iter::empty::<String>(), 1) else {
        return Vec::new();
    };
    let Ok(specs) = policy.specs(http_url, None, RequestRoute::Managed, |name| {
        crate::routes::fernet::vault_get_entry(dir, name)
            .ok()
            .flatten()
    }) else {
        return Vec::new();
    };
    specs
        .into_iter()
        .filter_map(|spec| spec.proxy_url().map(|u| u.as_str().to_owned()))
        .collect()
}

pub fn resolve_route_candidates(http_url: &Url, config_dir: Option<&Path>) -> Vec<EgressRoute> {
    if is_loopback_url(http_url) {
        return vec![EgressRoute::Direct];
    }
    let origin = origin_key(http_url.as_str());
    let healed = cached_healed_proxy(&origin);
    let managed = managed_proxies_from_config(http_url, config_dir);
    let env_var = |a: &str, b: &str| {
        std::env::var(a)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| std::env::var(b).ok().filter(|v| !v.trim().is_empty()))
    };
    let http_proxy = env_var("HTTP_PROXY", "http_proxy");
    let https_proxy = env_var("HTTPS_PROXY", "https_proxy");
    let all_proxy = env_var("ALL_PROXY", "all_proxy");
    let no_proxy = env_var("NO_PROXY", "no_proxy");
    resolve_route_candidates_with_env(
        http_url,
        healed.as_deref(),
        &managed,
        http_proxy.as_deref(),
        https_proxy.as_deref(),
        all_proxy.as_deref(),
        no_proxy.as_deref(),
    )
}

/// Extract percent-decoded `Basic <base64(user:pass)>` proxy auth header value
/// from a proxy URL (`http://user:pass@host:port`).
pub fn parse_proxy_auth(proxy_url: &Url) -> Option<String> {
    let raw_user = proxy_url.username();
    let raw_pass = proxy_url.password();
    if raw_user.is_empty() && raw_pass.is_none() {
        return None;
    }
    let user = percent_decode_component(raw_user);
    let pass = raw_pass.map(percent_decode_component).unwrap_or_default();
    let token = BASE64.encode(format!("{user}:{pass}").as_bytes());
    Some(format!("Basic {token}"))
}

fn percent_decode_component(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Format an RFC 9110 `CONNECT` tunnel handshake request for HTTP proxies,
/// including `Proxy-Authorization` when credentials are provided.
pub fn build_connect_request(
    target_host: &str,
    target_port: u16,
    proxy_auth: Option<&str>,
) -> Vec<u8> {
    let host_clean = target_host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']');
    let authority = if host_clean.contains(':') {
        format!("[{host_clean}]:{target_port}")
    } else {
        format!("{host_clean}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy_auth.filter(|s| !s.trim().is_empty()) {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("Proxy-Connection: Keep-Alive\r\n\r\n");
    req.into_bytes()
}

/// Validate an HTTP CONNECT proxy response head. Returns the byte offset of
/// the end of headers (`\r\n\r\n`) on HTTP 2xx, or a descriptive error.
pub fn parse_connect_response(raw: &[u8]) -> Result<usize, String> {
    let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err("incomplete proxy CONNECT response headers".to_owned());
    };
    let header_end = pos + 4;
    let head = std::str::from_utf8(&raw[..pos])
        .map_err(|_| "non-UTF8 proxy CONNECT response".to_owned())?;
    let status_line = head.lines().next().unwrap_or("");
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code_str = parts.next().unwrap_or("");
    if !version.starts_with("HTTP/1.") && version != "HTTP/2" {
        return Err(format!("malformed proxy status line: {status_line}"));
    }
    let status: u16 = code_str
        .parse()
        .map_err(|_| format!("invalid proxy status code in: {status_line}"))?;
    if (200..300).contains(&status) {
        Ok(header_end)
    } else if status == 407 {
        Err("proxy authentication required (HTTP 407)".to_owned())
    } else {
        Err(format!("proxy CONNECT refused with HTTP {status}"))
    }
}

/// Establish a raw TCP tunnel through an HTTP CONNECT proxy (with optional
/// Basic authentication).
pub async fn tunnel_http_connect(
    proxy_url: &Url,
    target_host: &str,
    target_port: u16,
    timeout: Duration,
) -> Result<TcpStream, String> {
    let proxy_host = proxy_url
        .host_str()
        .ok_or_else(|| "proxy URL missing host".to_owned())?;
    let proxy_port = proxy_url.port_or_known_default().unwrap_or(8080);
    let addr = if proxy_host.contains(':') {
        format!("[{proxy_host}]:{proxy_port}")
    } else {
        format!("{proxy_host}:{proxy_port}")
    };
    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| format!("proxy connect timed out ({addr})"))?
        .map_err(|err| format!("proxy connect failed ({addr}): {err}"))?;

    let auth = parse_proxy_auth(proxy_url);
    let req = build_connect_request(target_host, target_port, auth.as_deref());
    tokio::time::timeout(timeout, stream.write_all(&req))
        .await
        .map_err(|_| "proxy CONNECT write timed out".to_owned())?
        .map_err(|err| format!("proxy CONNECT write failed: {err}"))?;

    let mut buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    loop {
        let n = tokio::time::timeout(timeout, stream.read(&mut chunk))
            .await
            .map_err(|_| "proxy CONNECT response timed out".to_owned())?
            .map_err(|err| format!("proxy CONNECT read failed: {err}"))?;
        if n == 0 {
            return Err("proxy closed connection before CONNECT response".to_owned());
        }
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > MAX_CONNECT_HEADER_BYTES {
            return Err("proxy CONNECT response headers exceeded limit".to_owned());
        }
        if buf.windows(4).any(|w| w == b"\r\n\r\n") {
            parse_connect_response(&buf)?;
            return Ok(stream);
        }
    }
}

/// Discover a live local Mihomo/Clash controller (checking `mihomo_healer`
/// defaults plus loopback `127.0.0.1:19090` used on this host) and run
/// read-only-selector `tofu-egress` healing synchronously (never mutating
/// host-wide Mihomo `Selector` groups or reloading Mihomo when `tofu-egress`
/// is already listening).
fn heal_origin_with<F>(http_url: &str, heal_fn: F) -> HealOutcome
where
    F: FnOnce(&str) -> HealOutcome,
{
    let origin = origin_key(http_url);
    if origin.is_empty() {
        return HealOutcome::NoAction {
            reason: "target URL has no valid origin".to_owned(),
        };
    }
    {
        let mut cache = heal_cache().lock().unwrap_or_else(|p| p.into_inner());
        let now = Instant::now();
        if cache
            .last_attempt
            .get(&origin)
            .is_some_and(|prev| now.saturating_duration_since(*prev) < HEAL_COOLDOWN)
        {
            if let Some(existing) = cache.get_healed_proxy(&origin) {
                return HealOutcome::EgressBypassInjected {
                    group: "cached".to_owned(),
                    listener_url: existing,
                };
            }
            return HealOutcome::NoAction {
                reason: "heal cooldown active".to_owned(),
            };
        }
        cache.record_attempt(origin.clone(), now);
    }

    // Forward only the `scheme://host:port` origin so userinfo, query strings,
    // and path tokens (such as Telegram `/bot<token>/...`) never reach the
    // controller or probe target.
    let outcome = heal_fn(&origin);
    if let HealOutcome::EgressBypassInjected {
        ref listener_url, ..
    } = outcome
    {
        record_healed_proxy(&origin, listener_url.clone());
    }
    outcome
}

fn heal_origin_blocking(http_url: &str) -> HealOutcome {
    heal_origin_with(http_url, |origin| {
        let Some(endpoint) = mihomo_healer::discover_controller() else {
            return HealOutcome::NoAction {
                reason: "no local Mihomo/Clash controller detected".to_owned(),
            };
        };
        let client = LoopbackControllerClient::new(endpoint);
        mihomo_healer::heal_origin_readonly_selector(&client, origin)
    })
}

async fn try_heal_route(http_url: &Url) -> Option<EgressRoute> {
    if is_loopback_url(http_url) {
        return None;
    }
    let origin = origin_key(http_url.as_str());
    if origin.is_empty() {
        return None;
    }
    let outcome = crate::spawn_blocking(move || heal_origin_blocking(&origin))
        .await
        .ok()?;
    match outcome {
        HealOutcome::EgressBypassInjected { listener_url, .. } => {
            normalize_proxy_url(&listener_url).map(EgressRoute::Proxy)
        }
        HealOutcome::NodeRotated { .. } => {
            let candidates = resolve_route_candidates(http_url, None);
            candidates
                .into_iter()
                .find(|route| matches!(route, EgressRoute::Proxy(_)))
        }
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HttpClientKey {
    route: EgressRoute,
    http1_only: bool,
}

#[derive(Default)]
struct HttpClientCache {
    entries: HashMap<HttpClientKey, (reqwest::Client, u64)>,
    order: VecDeque<HttpClientKey>,
    next_id: u64,
}

impl HttpClientCache {
    fn get(&mut self, key: &HttpClientKey) -> Option<(reqwest::Client, u64)> {
        let hit = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(hit)
    }

    fn insert_or_get(
        &mut self,
        key: HttpClientKey,
        client: reqwest::Client,
        capacity: usize,
    ) -> (reqwest::Client, u64) {
        if let Some(existing) = self.get(&key) {
            return existing;
        }
        let cap = capacity.max(1);
        while self.entries.len() >= cap {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                self.entries.clear();
                break;
            }
        }
        self.next_id = self.next_id.saturating_add(1);
        let entry = (client, self.next_id);
        self.entries.insert(key.clone(), entry.clone());
        self.order.push_back(key);
        entry
    }

    fn get_or_build_with<F>(
        cache_lock: &Mutex<Self>,
        route: &EgressRoute,
        http1_only: bool,
        capacity: usize,
        build: F,
    ) -> Result<(reqwest::Client, u64), EgressError>
    where
        F: FnOnce(&EgressRoute, bool) -> Result<reqwest::Client, EgressError>,
    {
        let key = HttpClientKey {
            route: route.clone(),
            http1_only,
        };
        if let Some(hit) = cache_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&key)
        {
            return Ok(hit);
        }
        let built = build(route, http1_only)?;
        Ok(cache_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert_or_get(key, built, capacity))
    }
}

fn http_client_cache() -> &'static Mutex<HttpClientCache> {
    static CACHE: OnceLock<Mutex<HttpClientCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HttpClientCache::default()))
}

fn cached_http_client(
    route: &EgressRoute,
    http1_only: bool,
) -> Result<reqwest::Client, EgressError> {
    HttpClientCache::get_or_build_with(
        http_client_cache(),
        route,
        http1_only,
        HTTP_CLIENT_CACHE_CAPACITY,
        build_http_client,
    )
    .map(|(client, _)| client)
}

fn build_http_client(
    route: &EgressRoute,
    http1_only: bool,
) -> Result<reqwest::Client, EgressError> {
    crate::ensure_tls_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(CONNECT_TIMEOUT);
    if http1_only {
        builder = builder.http1_only();
    }
    match route {
        EgressRoute::Direct => {
            builder = builder.no_proxy();
        }
        EgressRoute::Proxy(proxy_url) => {
            let proxy = reqwest::Proxy::all(proxy_url).map_err(|err| {
                EgressError::InvalidRequest(format!(
                    "Invalid proxy URL {}: {}",
                    redact_url_origin(proxy_url),
                    format_reqwest_error(err)
                ))
            })?;
            builder = builder.proxy(proxy);
        }
    }
    builder.build().map_err(|err| {
        EgressError::ConnectFailed(format!(
            "Failed building HTTP client: {}",
            format_reqwest_error(err)
        ))
    })
}

fn classify_reqwest_send_error(err: reqwest::Error) -> EgressError {
    let is_connect = err.is_connect() || err.is_dns();
    let is_timeout = err.is_timeout();
    let detail = format_reqwest_error(err);
    let lower = detail.to_ascii_lowercase();
    if is_connect
        || lower.contains("connect")
        || lower.contains("proxy")
        || lower.contains("dns")
        || lower.contains("tls")
        || lower.contains("handshake")
        || lower.contains("certificate")
    {
        return EgressError::ConnectFailed(detail);
    }
    if is_timeout {
        return EgressError::ReadTimeout(detail);
    }
    EgressError::TransportAfterSend(detail)
}

async fn send_http_once(
    route: &EgressRoute,
    method: &Method,
    url: &Url,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
    max_bytes: usize,
) -> Result<EgressHttpResponse, EgressError> {
    let client = cached_http_client(route, false)?;
    let mut req = client.request(method.clone(), url.clone()).timeout(timeout);
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| EgressError::InvalidRequest(format!("Invalid header name: {name}")))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| EgressError::InvalidRequest(format!("Invalid header value for {name}")))?;
        req = req.header(header_name, header_value);
    }
    if let Some(bytes) = body {
        req = req.body(bytes.to_vec());
    }
    let response = req.send().await.map_err(classify_reqwest_send_error)?;
    let status = response.status().as_u16();
    let mut resp_headers = HashMap::new();
    for (k, v) in response.headers() {
        if let Ok(text) = v.to_str() {
            resp_headers.insert(k.as_str().to_ascii_lowercase(), text.to_owned());
        }
    }
    let mut stream = response.bytes_stream();
    let mut out = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|err| {
            if err.is_timeout() {
                EgressError::ReadTimeout(format_reqwest_error(err))
            } else {
                EgressError::TransportAfterSend(format_reqwest_error(err))
            }
        })?;
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(EgressError::ResponseTooLarge);
        }
        out.extend_from_slice(&chunk);
    }
    Ok(EgressHttpResponse {
        status,
        headers: resp_headers,
        body: out,
    })
}

/// Perform a routed HTTP request with automatic candidate failover on pre-send
/// connection setup failures and `mihomo_healer` `tofu-egress` fallback.
///
/// Only pre-send `ConnectFailed` errors fail over to another route or trigger
/// healing; read timeouts and post-send transport errors propagate immediately
/// so non-idempotent POST sends are never duplicated blindly.
pub async fn http_request(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<&[u8]>,
    timeout: Duration,
    max_bytes: usize,
    config_dir: Option<&Path>,
) -> Result<EgressHttpResponse, EgressError> {
    let parsed_method = Method::from_bytes(method.as_bytes())
        .map_err(|err| EgressError::InvalidRequest(format!("Invalid HTTP method: {err}")))?;
    let url = to_http_url(raw_url)?;
    let candidates = resolve_route_candidates(&url, config_dir);
    let mut last_connect_err: Option<EgressError> = None;

    for route in &candidates {
        match send_http_once(
            route,
            &parsed_method,
            &url,
            headers,
            body,
            timeout,
            max_bytes,
        )
        .await
        {
            Ok(resp) => return Ok(resp),
            Err(err @ EgressError::ConnectFailed(_)) => {
                last_connect_err = Some(err);
                continue;
            }
            Err(other) => return Err(other),
        }
    }

    // All configured routes failed before sending any request bytes. Attempt
    // in-memory Mihomo healing (`tofu-egress` bypass or selector rotation).
    if let Some(healed_route) = try_heal_route(&url).await {
        match send_http_once(
            &healed_route,
            &parsed_method,
            &url,
            headers,
            body,
            timeout,
            max_bytes,
        )
        .await
        {
            Ok(resp) => return Ok(resp),
            Err(EgressError::ConnectFailed(detail))
                if detail.to_ascii_lowercase().contains("connection refused") =>
            {
                tokio::time::sleep(Duration::from_millis(150)).await;
                return send_http_once(
                    &healed_route,
                    &parsed_method,
                    &url,
                    headers,
                    body,
                    timeout,
                    max_bytes,
                )
                .await;
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_connect_err
        .unwrap_or_else(|| EgressError::ConnectFailed("No egress route connected".to_owned())))
}

/// Compute the expected RFC 6455 `Sec-WebSocket-Accept` header value.
pub fn websocket_accept_key(client_key: &str) -> String {
    let mut sha = Sha1::new();
    sha.update(client_key.as_bytes());
    sha.update(WS_GUID.as_bytes());
    BASE64.encode(sha.finalize())
}

fn generate_websocket_key() -> String {
    let mut nonce = [0u8; 16];
    let _ = SystemRandom::new().fill(&mut nonce);
    BASE64.encode(nonce)
}

fn ws_tls_connector() -> Result<TlsConnector, EgressError> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    let cfg = CONFIG.get_or_init(|| {
        let mut root_store = rustls::RootCertStore::empty();
        root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .map_err(|err| format!("failed configuring TLS versions: {err}"))?
        .with_root_certificates(root_store)
        .with_no_client_auth();
        // WebSocket HTTP/1.1 Upgrade requires HTTP/1.1 ALPN.
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    });
    match cfg {
        Ok(arc) => Ok(TlsConnector::from(Arc::clone(arc))),
        Err(err) => Err(EgressError::ConnectFailed(err.clone())),
    }
}

fn to_ws_url(raw_url: &str) -> Result<Url, EgressError> {
    let parsed = Url::parse(raw_url.trim()).map_err(|err| {
        EgressError::InvalidRequest(format!("Invalid URL {}: {err}", redact_url_origin(raw_url)))
    })?;
    let mut ws_url = parsed.clone();
    match parsed.scheme() {
        "ws" | "wss" => Ok(ws_url),
        "http" => {
            ws_url.set_scheme("ws").map_err(|_| {
                EgressError::InvalidRequest(format!(
                    "Invalid http URL: {}",
                    redact_url_origin(raw_url)
                ))
            })?;
            Ok(ws_url)
        }
        "https" => {
            ws_url.set_scheme("wss").map_err(|_| {
                EgressError::InvalidRequest(format!(
                    "Invalid https URL: {}",
                    redact_url_origin(raw_url)
                ))
            })?;
            Ok(ws_url)
        }
        _ => Err(EgressError::InvalidRequest(format!(
            "Unsupported WebSocket URL scheme for {}",
            redact_url_origin(raw_url)
        ))),
    }
}

async fn connect_websocket_via_tungstenite(
    tcp: TcpStream,
    ws_url: &Url,
    extra_headers: &[(String, String)],
) -> Result<ChannelWebSocket, EgressError> {
    let host = ws_url
        .host_str()
        .ok_or_else(|| EgressError::InvalidRequest("WebSocket URL missing host".to_owned()))?
        .trim_matches(['[', ']']);

    let stream = if ws_url.scheme() == "wss" {
        let connector = ws_tls_connector()?;
        let server_name = ServerName::try_from(host.to_owned()).map_err(|err| {
            EgressError::InvalidRequest(format!("Invalid TLS server name {host}: {err}"))
        })?;
        let tls = tokio::time::timeout(CONNECT_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| format!("WebSocket TLS handshake timed out for {host}"))
            .map_err(EgressError::ConnectFailed)?
            .map_err(|err| {
                EgressError::ConnectFailed(format!("WebSocket TLS handshake failed: {err}"))
            })?;
        ChannelWsStream::Tls(Box::new(tls))
    } else {
        ChannelWsStream::Plain(tcp)
    };

    let mut req = ws_url
        .as_str()
        .into_client_request()
        .map_err(|err| EgressError::InvalidRequest(format!("Invalid WebSocket request: {err}")))?;
    for (name, value) in extra_headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| EgressError::InvalidRequest(format!("Invalid header name: {name}")))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| EgressError::InvalidRequest(format!("Invalid header value for {name}")))?;
        req.headers_mut().insert(header_name, header_value);
    }

    let (ws, _response) = tokio::time::timeout(
        CONNECT_TIMEOUT,
        tokio_tungstenite::client_async_with_config(req, stream, None),
    )
    .await
    .map_err(|_| EgressError::ConnectFailed("WebSocket handshake timed out".to_owned()))?
    .map_err(|err| EgressError::ConnectFailed(format!("WebSocket handshake failed: {err}")))?;
    Ok(ws)
}

async fn connect_websocket_via_reqwest(
    route: &EgressRoute,
    http_url: &Url,
    extra_headers: &[(String, String)],
) -> Result<ChannelWebSocket, EgressError> {
    connect_websocket_via_reqwest_with_timeout(route, http_url, extra_headers, CONNECT_TIMEOUT)
        .await
}

async fn connect_websocket_via_reqwest_with_timeout(
    route: &EgressRoute,
    http_url: &Url,
    extra_headers: &[(String, String)],
    timeout: Duration,
) -> Result<ChannelWebSocket, EgressError> {
    let client = cached_http_client(route, true)?;
    let deadline = tokio::time::Instant::now() + timeout;
    let key = generate_websocket_key();
    let expected_accept = websocket_accept_key(&key);

    let mut req = client
        .get(http_url.clone())
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", &key);
    for (name, value) in extra_headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| EgressError::InvalidRequest(format!("Invalid header name: {name}")))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| EgressError::InvalidRequest(format!("Invalid header value for {name}")))?;
        req = req.header(header_name, header_value);
    }

    let response = tokio::time::timeout_at(deadline, req.send())
        .await
        .map_err(|_| EgressError::ConnectFailed("WebSocket upgrade request timed out".to_owned()))?
        .map_err(classify_reqwest_send_error)?;

    if response.status() != StatusCode::SWITCHING_PROTOCOLS {
        return Err(EgressError::ConnectFailed(format!(
            "WebSocket upgrade rejected with HTTP {}",
            response.status().as_u16()
        )));
    }
    let accept = response
        .headers()
        .get("sec-websocket-accept")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if accept != expected_accept {
        return Err(EgressError::ConnectFailed(
            "WebSocket handshake returned mismatched Sec-WebSocket-Accept".to_owned(),
        ));
    }

    let upgraded = tokio::time::timeout_at(deadline, response.upgrade())
        .await
        .map_err(|_| EgressError::ConnectFailed("WebSocket upgrade timed out".to_owned()))?
        .map_err(|err| {
            EgressError::ConnectFailed(format!(
                "WebSocket upgrade failed: {}",
                format_reqwest_error(err)
            ))
        })?;

    Ok(
        WebSocketStream::from_raw_socket(ChannelWsStream::Upgraded(upgraded), Role::Client, None)
            .await,
    )
}

async fn connect_websocket_once(
    route: &EgressRoute,
    ws_url: &Url,
    http_url: &Url,
    extra_headers: &[(String, String)],
) -> Result<ChannelWebSocket, EgressError> {
    let target_host = ws_url
        .host_str()
        .ok_or_else(|| EgressError::InvalidRequest("WebSocket URL missing host".to_owned()))?
        .trim_matches(['[', ']']);
    let target_port = ws_url
        .port_or_known_default()
        .unwrap_or(if ws_url.scheme() == "wss" { 443 } else { 80 });

    match route {
        EgressRoute::Direct => {
            let addr = if target_host.contains(':') {
                format!("[{target_host}]:{target_port}")
            } else {
                format!("{target_host}:{target_port}")
            };
            let tcp = tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect(&addr))
                .await
                .map_err(|_| {
                    EgressError::ConnectFailed(format!("WebSocket TCP connect timed out ({addr})"))
                })?
                .map_err(|err| {
                    EgressError::ConnectFailed(format!(
                        "WebSocket TCP connect failed ({addr}): {err}"
                    ))
                })?;
            connect_websocket_via_tungstenite(tcp, ws_url, extra_headers).await
        }
        EgressRoute::Proxy(proxy_raw) => {
            let proxy_url = Url::parse(proxy_raw).map_err(|err| {
                EgressError::InvalidRequest(format!(
                    "Invalid proxy URL {}: {err}",
                    redact_url_origin(proxy_raw)
                ))
            })?;
            if matches!(proxy_url.scheme(), "http" | "https") {
                let tcp =
                    tunnel_http_connect(&proxy_url, target_host, target_port, CONNECT_TIMEOUT)
                        .await
                        .map_err(EgressError::ConnectFailed)?;
                connect_websocket_via_tungstenite(tcp, ws_url, extra_headers).await
            } else {
                connect_websocket_via_reqwest(route, http_url, extra_headers).await
            }
        }
    }
}

/// Open a routed `ws://` or `wss://` WebSocket connection with automatic
/// proxy-tunneling (including authenticated HTTP CONNECT & `socks5h://`) and
/// `mihomo_healer` `tofu-egress` fallback on connection setup failure.
pub async fn connect_websocket(
    ws_url_raw: &str,
    config_dir: Option<&Path>,
    extra_headers: &[(String, String)],
) -> Result<ChannelWebSocket, EgressError> {
    let ws_url = to_ws_url(ws_url_raw)?;
    let http_url = to_http_url(ws_url_raw)?;
    let candidates = resolve_route_candidates(&http_url, config_dir);
    let mut last_err: Option<EgressError> = None;

    for route in &candidates {
        match connect_websocket_once(route, &ws_url, &http_url, extra_headers).await {
            Ok(ws) => return Ok(ws),
            Err(err @ EgressError::ConnectFailed(_)) => {
                last_err = Some(err);
                continue;
            }
            Err(other) => return Err(other),
        }
    }

    if let Some(healed_route) = try_heal_route(&http_url).await {
        match connect_websocket_once(&healed_route, &ws_url, &http_url, extra_headers).await {
            Ok(ws) => return Ok(ws),
            Err(EgressError::ConnectFailed(detail))
                if detail.to_ascii_lowercase().contains("connection refused") =>
            {
                tokio::time::sleep(Duration::from_millis(150)).await;
                return connect_websocket_once(&healed_route, &ws_url, &http_url, extra_headers)
                    .await;
            }
            Err(err) => return Err(err),
        }
    }

    Err(last_err.unwrap_or_else(|| {
        EgressError::ConnectFailed("No egress route connected for WebSocket".to_owned())
    }))
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, NativeRoutes, RouteStorageError};
    use serde_json::{Map, Value};
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    #[derive(Default)]
    struct TestStoreInner {
        records: BTreeMap<(String, String), (Value, i64)>,
        fail_get_contains: Option<String>,
    }

    pub(in crate::routes::channels) struct TestChannelStore {
        inner: Mutex<TestStoreInner>,
        pub(in crate::routes::channels) changed: Arc<tokio::sync::Notify>,
    }

    impl TestChannelStore {
        pub(in crate::routes::channels) fn new() -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(TestStoreInner::default()),
                changed: Arc::new(tokio::sync::Notify::new()),
            })
        }

        pub(in crate::routes::channels) fn seed(&self, key: &str, value: Value) {
            let mut st = self.inner.lock().unwrap();
            st.records.insert(
                (super::super::CHANNELS_NAMESPACE.to_owned(), key.to_owned()),
                (value, 1),
            );
            self.changed.notify_waiters();
        }

        pub(in crate::routes::channels) fn get(&self, key: &str) -> Option<Value> {
            self.inner
                .lock()
                .unwrap()
                .records
                .get(&(super::super::CHANNELS_NAMESPACE.to_owned(), key.to_owned()))
                .map(|(v, _)| v.clone())
        }

        pub(in crate::routes::channels) fn set_fail_get_contains(&self, needle: Option<&str>) {
            self.inner.lock().unwrap().fail_get_contains = needle.map(str::to_owned);
        }
    }

    impl ApiStoragePort for TestChannelStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            let st = self.inner.lock().unwrap();
            match operation {
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    if let Some(ref needle) = st.fail_get_contains {
                        if key.contains(needle) {
                            return Err(RouteStorageError::new(
                                "database_unavailable",
                                "simulated thread read failure",
                                true,
                                None,
                                None,
                            ));
                        }
                    }
                    Ok(st
                        .records
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(val, ver)| serde_json::json!({ "key": key, "value": val, "version": ver }))
                        .unwrap_or(Value::Null))
                }
                "record.list" => Ok(Value::Array(Vec::new())),
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            let mut st = self.inner.lock().unwrap();
            match operation {
                "record.put" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let expected = payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let cur = st
                        .records
                        .get(&(ns.clone(), key.clone()))
                        .map(|(_, v)| *v)
                        .unwrap_or(0);
                    if cur != expected {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next = cur + 1;
                    st.records.insert((ns, key.clone()), (val.clone(), next));
                    self.changed.notify_waiters();
                    Ok(serde_json::json!({ "key": key, "value": val, "version": next }))
                }
                _ => Ok(serde_json::json!({ "ok": true })),
            }
        }
    }

    pub(in crate::routes::channels) fn setup_test_routes(
        store: Arc<TestChannelStore>,
    ) -> (tempfile::TempDir, Arc<NativeRoutes>) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        let routes = NativeRoutes::with_store(store).with_data_dir(dir.path().to_path_buf());
        (dir, routes)
    }

    pub(in crate::routes::channels) async fn wait_status_until<F>(
        notify: &Arc<tokio::sync::Notify>,
        deadline: Duration,
        mut pred: F,
    ) where
        F: FnMut() -> bool,
    {
        tokio::time::timeout(deadline, async {
            loop {
                let notified = notify.notified();
                if pred() {
                    return;
                }
                notified.await;
            }
        })
        .await
        .expect("timed out waiting for expected store state");
    }

    #[test]
    fn connect_request_framing_and_basic_auth() {
        let proxy = Url::parse("http://alice:p%40ss%3A1@127.0.0.1:17890").unwrap();
        let auth = parse_proxy_auth(&proxy).unwrap();
        assert_eq!(auth, format!("Basic {}", BASE64.encode(b"alice:p@ss:1")));

        let req = build_connect_request("openws.work.weixin.qq.com", 443, Some(&auth));
        let text = String::from_utf8(req).unwrap();
        assert!(text.starts_with("CONNECT openws.work.weixin.qq.com:443 HTTP/1.1\r\n"));
        assert!(text.contains("Host: openws.work.weixin.qq.com:443\r\n"));
        assert!(text.contains(&format!("Proxy-Authorization: {auth}\r\n")));
        assert!(text.ends_with("\r\n\r\n"));

        // IPv6 host brackets and unauthenticated proxy
        let ipv6_req = build_connect_request("::1", 8443, None);
        let ipv6_text = String::from_utf8(ipv6_req).unwrap();
        assert!(ipv6_text.starts_with("CONNECT [::1]:8443 HTTP/1.1\r\n"));
        assert!(!ipv6_text.contains("Proxy-Authorization"));
    }

    #[test]
    fn connect_response_parsing_handles_ok_auth_and_errors() {
        let ok = b"HTTP/1.1 200 Connection Established\r\nProxy-Agent: mihomo\r\n\r\nEXTRA";
        assert_eq!(parse_connect_response(ok).unwrap(), ok.len() - 5);

        let auth_req = b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n";
        let err = parse_connect_response(auth_req).unwrap_err();
        assert!(err.contains("407"));

        let bad_gw = b"HTTP/1.1 502 Bad Gateway\r\n\r\n";
        assert!(parse_connect_response(bad_gw).unwrap_err().contains("502"));

        assert!(parse_connect_response(b"HTTP/1.1 200 OK\r\n").is_err());
    }

    #[test]
    fn fallback_route_selection_prioritizes_healed_and_honors_loopback_and_no_proxy() {
        let target = Url::parse("https://openws.work.weixin.qq.com/").unwrap();
        let routes = resolve_route_candidates_with_env(
            &target,
            Some("http://127.0.0.1:17895"),
            &["socks5://127.0.0.1:1080".to_owned()],
            None,
            Some("http://u:p@127.0.0.1:17890"),
            None,
            None,
        );
        assert_eq!(
            routes,
            vec![
                EgressRoute::Proxy("http://127.0.0.1:17895".to_owned()),
                EgressRoute::Proxy("socks5h://127.0.0.1:1080".to_owned()),
                EgressRoute::Proxy("http://u:p@127.0.0.1:17890".to_owned()),
                EgressRoute::Direct,
            ]
        );

        // NO_PROXY skips env proxy but keeps direct
        let bypassed = resolve_route_candidates_with_env(
            &target,
            None,
            &[],
            None,
            Some("http://u:p@127.0.0.1:17890"),
            None,
            Some("localhost,.weixin.qq.com"),
        );
        assert_eq!(bypassed, vec![EgressRoute::Direct]);

        // Loopback targets always go direct even when proxies exist
        let local = Url::parse("http://127.0.0.1:9999/ws").unwrap();
        let local_routes = resolve_route_candidates_with_env(
            &local,
            Some("http://127.0.0.1:17895"),
            &["http://127.0.0.1:17890".to_owned()],
            Some("http://127.0.0.1:17890"),
            Some("http://127.0.0.1:17890"),
            None,
            None,
        );
        assert_eq!(local_routes, vec![EgressRoute::Direct]);
    }

    #[test]
    fn websocket_accept_key_matches_rfc6455_vector() {
        assert_eq!(
            websocket_accept_key("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[tokio::test]
    async fn tunnel_http_connect_verifies_auth_and_relays_bytes() {
        tokio::time::timeout(Duration::from_secs(10), async {
            // Target echo server
            let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let target_port = target_listener.local_addr().unwrap().port();
            let target_task = crate::spawn_task(async move {
                let (mut sock, _) = target_listener.accept().await.unwrap();
                let mut buf = [0u8; 4];
                sock.read_exact(&mut buf).await.unwrap();
                assert_eq!(&buf, b"ping");
                sock.write_all(b"pong").await.unwrap();
                let _ = sock.shutdown().await;
            });

            // Mock HTTP CONNECT proxy requiring Basic auth
            let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let proxy_port = proxy_listener.local_addr().unwrap().port();
            let expected_auth = format!("Basic {}", BASE64.encode(b"tofu:secret"));
            let proxy_task = crate::spawn_task(async move {
                for _ in 0..2 {
                    let (mut client, _) = proxy_listener.accept().await.unwrap();
                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 512];
                    loop {
                        let n = client.read(&mut tmp).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&tmp[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let head = String::from_utf8_lossy(&raw);
                    if !head.contains(&format!("Proxy-Authorization: {expected_auth}\r\n")) {
                        client
                            .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n")
                            .await
                            .unwrap();
                        let _ = client.shutdown().await;
                        continue;
                    }
                    let first_line = head.lines().next().unwrap_or("");
                    let dest = first_line.split_whitespace().nth(1).unwrap();
                    let mut upstream = TcpStream::connect(dest).await.unwrap();
                    client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                }
            });

            // Bad credentials fail with 407
            let bad_proxy =
                Url::parse(&format!("http://tofu:wrong@127.0.0.1:{proxy_port}")).unwrap();
            let err =
                tunnel_http_connect(&bad_proxy, "127.0.0.1", target_port, Duration::from_secs(2))
                    .await
                    .unwrap_err();
            assert!(err.contains("407"), "unexpected error: {err}");

            // Valid credentials tunnel cleanly
            let good_proxy =
                Url::parse(&format!("http://tofu:secret@127.0.0.1:{proxy_port}")).unwrap();
            let mut tunneled = tunnel_http_connect(
                &good_proxy,
                "127.0.0.1",
                target_port,
                Duration::from_secs(2),
            )
            .await
            .unwrap();
            tunneled.write_all(b"ping").await.unwrap();
            let mut reply = [0u8; 4];
            tunneled.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"pong");
            // Close client side so proxy copy_bidirectional observes EOF and exits cleanly.
            let _ = tunneled.shutdown().await;
            drop(tunneled);

            target_task.await.unwrap();
            proxy_task.await.unwrap();
        })
        .await
        .expect("tunnel_http_connect test timed out");
    }

    #[tokio::test]
    async fn connect_websocket_exchanges_frames_over_loopback() {
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = crate::spawn_task(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                let msg = ws.next().await.unwrap().unwrap();
                assert_eq!(msg.into_text().unwrap(), "hello-ws");
                ws.send(Message::Text("ack-ws".into())).await.unwrap();
                let _ = ws.close(None).await;
            });

            let mut client =
                connect_websocket(&format!("ws://127.0.0.1:{port}/gateway"), None, &[])
                    .await
                    .unwrap();
            client.send(Message::Text("hello-ws".into())).await.unwrap();
            let reply = client.next().await.unwrap().unwrap();
            assert_eq!(reply.into_text().unwrap(), "ack-ws");
            let _ = client.close(None).await;
            drop(client);
            server.await.unwrap();
        })
        .await
        .expect("connect_websocket test timed out");
    }

    #[tokio::test]
    async fn connect_websocket_preserves_exact_title_case_sec_websocket_headers() {
        // Strict gateways like Tencent Wwebsvr (`openws.work.weixin.qq.com`)
        // reject lowercase `sec-websocket-key:` or `Sec-Websocket-Key:` with 404.
        tokio::time::timeout(Duration::from_secs(10), async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = crate::spawn_task(async move {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut raw = Vec::new();
                let mut tmp = [0u8; 1024];
                loop {
                    let n = sock.read(&mut tmp).await.unwrap();
                    assert!(n > 0);
                    raw.extend_from_slice(&tmp[..n]);
                    if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let head = String::from_utf8_lossy(&raw);
                assert!(
                    head.contains("Sec-WebSocket-Key:"),
                    "missing exact Title-Case Sec-WebSocket-Key header:\n{head}"
                );
                assert!(
                    head.contains("Sec-WebSocket-Version: 13"),
                    "missing exact Title-Case Sec-WebSocket-Version header:\n{head}"
                );
                let key = head
                    .lines()
                    .find_map(|l| l.strip_prefix("Sec-WebSocket-Key:"))
                    .unwrap()
                    .trim();
                let accept = websocket_accept_key(key);
                let resp = format!(
                    "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                let mut ws = WebSocketStream::from_raw_socket(sock, Role::Server, None).await;
                let msg = ws.next().await.unwrap().unwrap();
                assert_eq!(msg.into_text().unwrap(), "wecom-ping");
                ws.send(Message::Text("wecom-pong".into())).await.unwrap();
                let _ = ws.close(None).await;
            });

            let mut client = connect_websocket(&format!("ws://127.0.0.1:{port}/"), None, &[])
                .await
                .unwrap();
            client.send(Message::Text("wecom-ping".into())).await.unwrap();
            let reply = client.next().await.unwrap().unwrap();
            assert_eq!(reply.into_text().unwrap(), "wecom-pong");
            let _ = client.close(None).await;
            drop(client);
            server.await.unwrap();
        })
        .await
        .expect("title-case websocket header test timed out");
    }

    #[tokio::test]
    async fn errors_redact_bot_tokens_and_proxy_credentials_including_malformed_urls() {
        let bot_token = "987654:BOT_SUPERSECRET_TOKEN";
        let proxy_secret = "SUPERSECRET";

        // 1. to_http_url & to_ws_url with unsupported scheme and malformed inputs
        let bad_urls = [
            format!(
                "ftp://user:{proxy_secret}@bad.example/bot{bot_token}/getUpdates?k={bot_token}"
            ),
            format!("http://user:{proxy_secret}@bad.example:99999/bot{bot_token}/sendMessage"),
            format!("http://user:{proxy_secret}@[bad/bot{bot_token}"),
            format!("not a url user:{proxy_secret}@bad bot{bot_token}"),
            format!("ws://user:{proxy_secret}@bad:99999/bot{bot_token}"),
            format!("mailto:user:{proxy_secret}@bad.example"),
            format!("bot{bot_token}"),
        ];
        for raw in &bad_urls {
            let http_err = to_http_url(raw).unwrap_err();
            assert!(
                !http_err.detail().contains(bot_token) && !http_err.detail().contains(proxy_secret),
                "to_http_url leaked secret for {raw}: {}",
                http_err.detail()
            );
            let ws_err = to_ws_url(raw).unwrap_err();
            assert!(
                !ws_err.detail().contains(bot_token) && !ws_err.detail().contains(proxy_secret),
                "to_ws_url leaked secret for {raw}: {}",
                ws_err.detail()
            );
        }

        // 2. build_http_client & connect_websocket_once with invalid/malformed proxy URLs
        let bad_proxies = [
            format!("ftp://user:{proxy_secret}@bad"),
            format!("http://user:{proxy_secret}@bad:99999"),
            format!("http://user:{proxy_secret}@[bad"),
            format!("not-a-proxy://user:{proxy_secret}@bad"),
        ];
        let dummy_ws = Url::parse("wss://example.com/ws").unwrap();
        let dummy_http = Url::parse("https://example.com/ws").unwrap();
        for proxy in &bad_proxies {
            if let Err(err) = build_http_client(&EgressRoute::Proxy(proxy.clone()), false) {
                assert!(
                    !err.detail().contains(proxy_secret),
                    "build_http_client leaked proxy secret for {proxy}: {}",
                    err.detail()
                );
            }
            if let Err(err) = connect_websocket_once(
                &EgressRoute::Proxy(proxy.clone()),
                &dummy_ws,
                &dummy_http,
                &[],
            )
            .await
            {
                assert!(
                    !err.detail().contains(proxy_secret),
                    "connect_websocket_once leaked proxy secret for {proxy}: {}",
                    err.detail()
                );
            }
        }

        // 3. classify_reqwest_send_error strips URL containing bot token
        assert_eq!(
            redact_url_origin(&format!("http://user:{proxy_secret}@bad")),
            "http://bad"
        );
        assert_eq!(
            redact_url_origin(&format!(
                "http://user:{proxy_secret}@bad:99999/bot{bot_token}"
            )),
            "[redacted-url]"
        );
        assert_eq!(
            redact_url_origin(&format!("socks5h://user:{proxy_secret}@[::1]:1080/x?y=1#z")),
            "socks5h://[::1]:1080"
        );
        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        let client = build_http_client(&EgressRoute::Direct, false).unwrap();
        let secret_url = format!("http://127.0.0.1:{closed_port}/bot{bot_token}/getUpdates");
        let req_err = client.get(&secret_url).send().await.unwrap_err();
        let classified = classify_reqwest_send_error(req_err);
        assert!(classified.is_connect_failed());
        assert!(
            !classified.detail().contains(bot_token),
            "classify_reqwest_send_error leaked bot token: {}",
            classified.detail()
        );

        // 4. Body stream read error strips URL containing bot token
        let trunc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let trunc_port = trunc_listener.local_addr().unwrap().port();
        let trunc_task = crate::spawn_task(async move {
            let (mut sock, _) = trunc_listener.accept().await.unwrap();
            let mut buf = [0u8; 512];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\npartial")
                .await;
            let _ = sock.shutdown().await;
        });
        let trunc_url = format!("http://127.0.0.1:{trunc_port}/bot{bot_token}/getUpdates");
        let body_err = http_request(
            "GET",
            &trunc_url,
            &[],
            None,
            Duration::from_secs(5),
            4096,
            None,
        )
        .await
        .unwrap_err();
        trunc_task.await.unwrap();
        assert!(
            !body_err.detail().contains(bot_token),
            "body read error leaked bot token: {}",
            body_err.detail()
        );

        // 5. Proxy connect error with http://user:SUPERSECRET@bad (and closed proxy) never leaks password
        let closed_proxy = format!("http://user:{proxy_secret}@127.0.0.1:{closed_port}");
        let parsed_secret = Url::parse(&secret_url).unwrap();
        let proxy_err = send_http_once(
            &EgressRoute::Proxy(closed_proxy),
            &Method::GET,
            &parsed_secret,
            &[],
            None,
            Duration::from_secs(5),
            4096,
        )
        .await
        .unwrap_err();
        assert!(
            !proxy_err.detail().contains(proxy_secret) && !proxy_err.detail().contains(bot_token),
            "proxied send_http_once leaked secret: {}",
            proxy_err.detail()
        );

        // 6. http://user:SUPERSECRET@bad passed as malformed proxy (missing host / invalid scheme)
        let malformed_proxy = format!("http://user:{proxy_secret}@bad:notaport");
        let err = build_http_client(&EgressRoute::Proxy(malformed_proxy), false).unwrap_err();
        assert!(
            !err.detail().contains(proxy_secret),
            "malformed proxy leaked secret: {}",
            err.detail()
        );
    }

    #[tokio::test]
    async fn http_request_reuses_pooled_client_and_keep_alive_connection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepts = Arc::new(AtomicUsize::new(0));
        let accepts_srv = Arc::clone(&accepts);
        let server = crate::spawn_task(async move {
            let mut handled = 0usize;
            while handled < 2 {
                let Ok((mut sock, _)) = listener.accept().await else {
                    break;
                };
                accepts_srv.fetch_add(1, Ordering::AcqRel);
                let mut buf = [0u8; 2048];
                while handled < 2 {
                    let n = match tokio::time::timeout(Duration::from_secs(2), sock.read(&mut buf))
                        .await
                    {
                        Ok(Ok(n)) if n > 0 => n,
                        _ => break,
                    };
                    let _ = n;
                    sock.write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: keep-alive\r\n\r\nok",
                    )
                    .await
                    .unwrap();
                    handled += 1;
                }
            }
        });

        let url = format!("http://127.0.0.1:{port}/ping");
        let r1 = http_request("GET", &url, &[], None, Duration::from_secs(5), 1024, None)
            .await
            .unwrap();
        let r2 = http_request("GET", &url, &[], None, Duration::from_secs(5), 1024, None)
            .await
            .unwrap();
        assert_eq!(r1.body, b"ok");
        assert_eq!(r2.body, b"ok");
        server.await.unwrap();
        assert_eq!(
            accepts.load(Ordering::Acquire),
            1,
            "expected pooled reqwest::Client to reuse a single TCP keep-alive connection"
        );
    }

    #[tokio::test]
    async fn connect_websocket_via_reqwest_times_out_when_peer_stalls() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(tokio::sync::Notify::new());
        let accepted_srv = Arc::clone(&accepted);
        let release = Arc::new(tokio::sync::Notify::new());
        let release_srv = Arc::clone(&release);
        let server = crate::spawn_task(async move {
            let (_sock, _) = listener.accept().await.unwrap();
            accepted_srv.notify_one();
            release_srv.notified().await;
        });

        let url = Url::parse(&format!("http://127.0.0.1:{port}/ws")).unwrap();
        let mut handle = crate::spawn_task(async move {
            connect_websocket_via_reqwest_with_timeout(
                &EgressRoute::Direct,
                &url,
                &[],
                Duration::from_millis(80),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(2), accepted.notified())
            .await
            .expect("peer did not accept TCP connection");
        let res = tokio::time::timeout(Duration::from_secs(3), &mut handle).await;
        release.notify_one();
        let _ = server.await;
        match res {
            Ok(Ok(Err(EgressError::ConnectFailed(_)))) => {}
            Ok(Ok(Ok(_))) => panic!("unexpectedly succeeded on stalled reqwest WS upgrade"),
            Ok(Ok(Err(err))) => panic!("expected ConnectFailed, got {err:?}"),
            Ok(Err(join_err)) => panic!("task panicked: {join_err}"),
            Err(_) => {
                handle.abort();
                panic!("connect_websocket_via_reqwest hung on stalled peer without timeout");
            }
        }
    }

    #[test]
    fn heal_origin_forwards_origin_only_without_bot_token_or_userinfo() {
        let mut seen = Vec::new();
        let outcome = heal_origin_with(
            "https://heal-origin-spec.invalid/bot987654:SECRET_TOK/getUpdates?offset=1#frag",
            |target| {
                seen.push(target.to_owned());
                HealOutcome::NoAction {
                    reason: "test".to_owned(),
                }
            },
        );
        assert!(matches!(outcome, HealOutcome::NoAction { .. }));
        assert_eq!(seen, vec!["https://heal-origin-spec.invalid:443"]);

        let mut seen_userinfo = Vec::new();
        let _ = heal_origin_with(
            "https://user:SUPERSECRET@heal-userinfo-spec.invalid:8443/bot987654:SECRET_TOK/send",
            |target| {
                seen_userinfo.push(target.to_owned());
                HealOutcome::NoAction {
                    reason: "test".to_owned(),
                }
            },
        );
        assert_eq!(
            seen_userinfo,
            vec!["https://heal-userinfo-spec.invalid:8443"]
        );

        let mut called_invalid = false;
        let _ = heal_origin_with("ftp://user:SUPERSECRET@bad.invalid/botSECRET", |_| {
            called_invalid = true;
            HealOutcome::NoAction {
                reason: "unexpected".to_owned(),
            }
        });
        assert!(!called_invalid);
    }

    #[test]
    fn http_client_cache_reuses_identical_key_and_bounds_growth() {
        let cache = Mutex::new(HttpClientCache::default());
        let builds = AtomicUsize::new(0);
        let mk = |route: &EgressRoute, http1_only: bool| {
            builds.fetch_add(1, Ordering::AcqRel);
            build_http_client(route, http1_only)
        };

        let (_, id1) =
            HttpClientCache::get_or_build_with(&cache, &EgressRoute::Direct, false, 4, mk).unwrap();
        let (_, id2) =
            HttpClientCache::get_or_build_with(&cache, &EgressRoute::Direct, false, 4, mk).unwrap();
        assert_eq!(id1, id2, "identical (route, http1_only) must reuse client");
        assert_eq!(builds.load(Ordering::Acquire), 1);

        let (_, id_h1) =
            HttpClientCache::get_or_build_with(&cache, &EgressRoute::Direct, true, 4, mk).unwrap();
        assert_ne!(id1, id_h1, "http1_only must be part of the cache key");
        assert_eq!(builds.load(Ordering::Acquire), 2);

        // Insert many distinct dynamic proxy routes while periodically touching Direct.
        for i in 0..16 {
            let proxy = EgressRoute::Proxy(format!("http://127.0.0.1:{}", 20000 + i));
            HttpClientCache::get_or_build_with(&cache, &proxy, false, 4, mk).unwrap();
            let (_, direct_id) =
                HttpClientCache::get_or_build_with(&cache, &EgressRoute::Direct, false, 4, mk)
                    .unwrap();
            assert_eq!(direct_id, id1, "hot Direct entry should stay retained");
        }
        let guard = cache.lock().unwrap();
        assert_eq!(guard.entries.len(), 4);
        assert_eq!(guard.order.len(), 4);
    }

    #[tokio::test]
    async fn ws_send_with_timeout_returns_timed_out_on_stalled_stream() {
        let (client_io, _server_io) = tokio::io::duplex(1);
        let mut ws = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
        let payload = "x".repeat(64);
        let err = ws_send_with_timeout(
            &mut ws,
            Message::Text(payload.into()),
            Duration::from_millis(50),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, WsError::Io(ref io_err) if io_err.kind() == io::ErrorKind::TimedOut),
            "expected TimedOut IO error, got {err:?}"
        );
    }

    #[test]
    fn is_loopback_url_handles_ipv4_mapped_ipv6() {
        for raw in [
            "http://localhost:8080/hook",
            "http://127.0.0.1:8080/hook",
            "http://[::1]:8080/hook",
            "http://[::ffff:127.0.0.1]:8080/hook",
            "http://[::ffff:127.0.0.2]:8080/hook",
        ] {
            let parsed = Url::parse(raw).unwrap();
            assert!(is_loopback_url(&parsed), "expected loopback: {raw}");
        }
        for raw in [
            "http://[::ffff:1.1.1.1]:8080/hook",
            "http://[::ffff:10.0.0.1]:8080/hook",
            "http://[::127.0.0.1]:8080/hook",
        ] {
            let parsed = Url::parse(raw).unwrap();
            assert!(!is_loopback_url(&parsed), "expected non-loopback: {raw}");
        }
    }

    #[test]
    fn heal_cache_bounds_entries_and_prunes_expired_attempts() {
        let prefix = "https://heal-bound-test-";
        let total = HTTP_CLIENT_CACHE_CAPACITY + 16;
        let expired_origin = format!("{prefix}expired.example:443");
        let expired_at = Instant::now()
            .checked_sub(HEAL_COOLDOWN + Duration::from_secs(5))
            .expect("monotonic clock past HEAL_COOLDOWN");
        {
            let mut guard = heal_cache().lock().unwrap_or_else(|p| p.into_inner());
            guard
                .last_attempt
                .insert(expired_origin.clone(), expired_at);
        }

        for idx in 0..total {
            let origin = format!("{prefix}{idx}.example:443");
            record_healed_proxy(&origin, format!("http://127.0.0.1:{}", 30000 + idx));
            let _ = heal_origin_with(&origin, |_| HealOutcome::NoAction {
                reason: "test".to_owned(),
            });
        }

        let mut guard = heal_cache().lock().unwrap_or_else(|p| p.into_inner());
        let healed_len = guard.healed_proxy.len();
        let healed_order_len = guard.healed_order.len();
        let attempt_len = guard.last_attempt.len();
        let expired_present = guard.last_attempt.contains_key(&expired_origin);
        guard.healed_proxy.retain(|k, _| !k.starts_with(prefix));
        guard.healed_order.retain(|k| !k.starts_with(prefix));
        guard.last_attempt.retain(|k, _| !k.starts_with(prefix));
        drop(guard);

        assert!(
            healed_len <= HTTP_CLIENT_CACHE_CAPACITY,
            "healed_proxy exceeded cap: {healed_len} > {HTTP_CLIENT_CACHE_CAPACITY}"
        );
        assert_eq!(healed_len, healed_order_len);
        assert!(
            attempt_len <= HTTP_CLIENT_CACHE_CAPACITY,
            "last_attempt exceeded cap: {attempt_len} > {HTTP_CLIENT_CACHE_CAPACITY}"
        );
        assert!(
            !expired_present,
            "expired last_attempt entry must be pruned on insert"
        );

        // Deterministic LRU + cooldown pruning + oldest eviction on an isolated HealCache.
        let mut local = HealCache::default();
        let hot = "https://hot.example:443";
        local.record_healed_proxy(hot, "http://127.0.0.1:40000".into());
        for idx in 1..=HTTP_CLIENT_CACHE_CAPACITY {
            let origin = format!("https://peer-{idx}.example:443");
            local.record_healed_proxy(&origin, format!("http://127.0.0.1:{}", 40000 + idx));
            assert_eq!(
                local.get_healed_proxy(hot).as_deref(),
                Some("http://127.0.0.1:40000"),
                "recently accessed origin must stay retained"
            );
        }
        assert_eq!(local.healed_proxy.len(), HTTP_CLIENT_CACHE_CAPACITY);
        assert_eq!(local.healed_order.len(), HTTP_CLIENT_CACHE_CAPACITY);
        local.record_healed_proxy(hot, "http://127.0.0.1:49999".into());
        assert_eq!(local.healed_proxy.len(), HTTP_CLIENT_CACHE_CAPACITY);
        assert_eq!(local.healed_order.len(), HTTP_CLIENT_CACHE_CAPACITY);
        local.clear_healed_proxy(hot);
        assert_eq!(local.healed_proxy.len(), HTTP_CLIENT_CACHE_CAPACITY - 1);
        assert_eq!(local.healed_order.len(), HTTP_CLIENT_CACHE_CAPACITY - 1);

        let t0 = Instant::now();
        local.record_attempt("https://stale.example:443".into(), t0);
        local.record_attempt(
            "https://fresh.example:443".into(),
            t0 + Duration::from_secs(10),
        );
        local.record_attempt("https://trigger.example:443".into(), t0 + HEAL_COOLDOWN);
        assert!(!local.last_attempt.contains_key("https://stale.example:443"));
        assert!(local.last_attempt.contains_key("https://fresh.example:443"));

        let base = t0 + HEAL_COOLDOWN + Duration::from_secs(1);
        for idx in 0..(HTTP_CLIENT_CACHE_CAPACITY + 4) {
            local.record_attempt(
                format!("https://burst-{idx}.example:443"),
                base + Duration::from_millis(idx as u64),
            );
        }
        assert_eq!(local.last_attempt.len(), HTTP_CLIENT_CACHE_CAPACITY);
        assert!(!local
            .last_attempt
            .contains_key("https://burst-0.example:443"));
        assert!(local.last_attempt.contains_key(&format!(
            "https://burst-{}.example:443",
            HTTP_CLIENT_CACHE_CAPACITY + 3
        )));
    }
}
