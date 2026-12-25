//! Shared outbound HTTP/HTTPS client, SSE channel body, SSRF guard, and
//! owner-scoped model-routing provider resolver (`unsafe_code = "forbid"`).
//!
//! Transport strategy:
//! - All outbound `http://` and `https://` requests (both buffered and
//!   unbuffered SSE streaming) use native async `reqwest::Client` backed by
//!   `rustls` + system CA roots (`rustls-platform-verifier`), with zero child
//!   processes and zero credential exposure to subprocess arguments.

use crate::routes::fernet::open_bound_secret;
use crate::routes::{NativeRoutes, RouteStore};
use crate::{BoxBody, BoxError};
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, CACHE_CONTROL, CONTENT_TYPE};
use http::{Method, Response, StatusCode};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame};
use serde_json::{Map, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::OnceLock;
use std::task::{Context, Poll};
use std::time::Duration;
use tokio::sync::mpsc;

const MAX_REDIRECT_HOPS: usize = 5;
const CONNECT_TIMEOUT_SECS: u64 = 15;

/// Zero-buffered streaming HTTP body fed by an async `mpsc::Receiver<Bytes>`.
pub(crate) struct StreamChannelBody {
    rx: mpsc::Receiver<Bytes>,
}

impl StreamChannelBody {
    // Deliberately returns the boxed body: this constructor exists to build
    // the erased streaming body, not to name the concrete struct.
    #[allow(clippy::new_ret_no_self)]
    pub(crate) fn new(rx: mpsc::Receiver<Bytes>) -> BoxBody {
        Self { rx }.boxed()
    }
}

impl Body for StreamChannelBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(chunk)) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Build a streaming `text/event-stream; charset=utf-8` SSE response.
pub(crate) fn sse_channel_response(
    rx: mpsc::Receiver<Bytes>,
    request_id: &str,
    extra_headers: &[(HeaderName, HeaderValue)],
) -> Response<BoxBody> {
    let mut response = Response::new(StreamChannelBody::new(rx));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if let Ok(val) = HeaderValue::from_str(request_id) {
        response
            .headers_mut()
            .insert(HeaderName::from_static("x-request-id"), val);
    }
    for (name, value) in extra_headers {
        response.headers_mut().insert(name.clone(), value.clone());
    }
    response
}

#[derive(Clone, Debug)]
pub(crate) struct OutboundResponse {
    pub(crate) status: u16,
    pub(crate) headers: HashMap<String, String>,
    pub(crate) body: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct OutboundError {
    pub(crate) timed_out: bool,
    pub(crate) detail: String,
    /// True only when the failure proves no request bytes reached the peer
    /// (URL/build/setup error or a connect/DNS/TLS failure before dispatch).
    /// Every ambiguous post-send failure (including body/stream errors,
    /// timeouts, and dropped connections) stays false so callers never replay
    /// another billable POST.
    pub(crate) pre_send: bool,
}

impl OutboundError {
    fn timeout(msg: impl Into<String>) -> Self {
        Self {
            timed_out: true,
            detail: msg.into(),
            pre_send: false,
        }
    }

    fn network(msg: impl Into<String>) -> Self {
        Self {
            timed_out: false,
            detail: msg.into(),
            pre_send: false,
        }
    }

    fn network_pre_send(msg: impl Into<String>) -> Self {
        Self {
            timed_out: false,
            detail: msg.into(),
            pre_send: true,
        }
    }
}

fn redirect_policy(follow_redirects: bool) -> reqwest::redirect::Policy {
    if !follow_redirects {
        return reqwest::redirect::Policy::none();
    }
    reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() > MAX_REDIRECT_HOPS {
            attempt.error("Too many redirects")
        } else if !matches!(attempt.url().scheme(), "http" | "https") {
            attempt.error("Unsupported redirect scheme")
        } else {
            attempt.follow()
        }
    })
}

fn has_nested_reqwest_url(err: &reqwest::Error) -> bool {
    std::iter::successors(std::error::Error::source(err), |s| s.source()).any(|s| {
        s.downcast_ref::<reqwest::Error>()
            .is_some_and(|inner| inner.url().is_some())
    })
}

fn sanitize_builder_error(err: reqwest::Error) -> reqwest::Error {
    let err = err.without_url();
    // `reqwest::Proxy::all` wraps `url_bad_scheme(url)` inside an outer builder
    // error, so `without_url()` alone leaves the credentialed URL on `source()`.
    if has_nested_reqwest_url(&err) {
        if let Err(clean) = reqwest::Proxy::all("http://") {
            return clean.without_url();
        }
    }
    err
}

fn format_reqwest_error(err: reqwest::Error) -> String {
    let err = err.without_url();
    if has_nested_reqwest_url(&err) {
        if err.is_builder() {
            return "builder error".to_owned();
        }
        if err.is_redirect() {
            return "error following redirect".to_owned();
        }
        if err.is_body() {
            return "request or response body error".to_owned();
        }
        if err.is_decode() {
            return "error decoding response body".to_owned();
        }
        if err.is_upgrade() {
            return "error upgrading connection".to_owned();
        }
        if err.is_request() {
            return "error sending request".to_owned();
        }
        return "HTTP client error".to_owned();
    }
    err.to_string()
}

fn build_reqwest_client(
    follow_redirects: bool,
    direct_loopback: bool,
    explicit_proxy: Option<&str>,
) -> Result<reqwest::Client, String> {
    crate::ensure_tls_crypto_provider();
    let mut builder = reqwest::Client::builder()
        .redirect(redirect_policy(follow_redirects))
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS));
    if direct_loopback {
        builder = builder.no_proxy();
    } else if let Some(proxy_url) = explicit_proxy {
        let upgraded = if proxy_url.starts_with("socks5://") {
            proxy_url.replacen("socks5://", "socks5h://", 1)
        } else {
            proxy_url.to_owned()
        };
        let proxy = reqwest::Proxy::all(&upgraded)
            .map_err(sanitize_builder_error)
            .map_err(|e| format!("Invalid proxy URL: {e}"))?;
        builder = builder.proxy(proxy);
    }
    builder
        .build()
        .map_err(sanitize_builder_error)
        .map_err(|e| format!("Failed to initialize HTTP client: {e}"))
}

type PolicyStamp = Option<(std::time::SystemTime, u64)>;
type PolicyCacheEntry = (
    std::path::PathBuf,
    PolicyStamp,
    tofu_core_utils::network_auth::route_specs::NetworkRoutePolicy,
);

fn managed_policy_cache() -> &'static std::sync::Mutex<Option<PolicyCacheEntry>> {
    static POLICY_CACHE: OnceLock<std::sync::Mutex<Option<PolicyCacheEntry>>> = OnceLock::new();
    POLICY_CACHE.get_or_init(|| std::sync::Mutex::new(None))
}

fn select_managed_proxy(
    policy: &tofu_core_utils::network_auth::route_specs::NetworkRoutePolicy,
    parsed: &url::Url,
) -> Option<String> {
    let specs = policy
        .specs(
            parsed,
            None,
            tofu_core_utils::network_auth::route_specs::RequestRoute::Managed,
            |_| None,
        )
        .ok()?;
    specs
        .first()
        .and_then(|spec| spec.proxy_url().map(|u| u.as_str().to_owned()))
}

fn cached_managed_proxy(
    config_dir: &std::path::Path,
    stamp: &PolicyStamp,
    parsed: &url::Url,
) -> Option<Option<String>> {
    let guard = managed_policy_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let (dir, cached_stamp, policy) = guard.as_ref()?;
    (dir == config_dir && cached_stamp == stamp).then(|| select_managed_proxy(policy, parsed))
}

fn load_managed_policy(
    config_dir: &std::path::Path,
) -> Option<tofu_core_utils::network_auth::route_specs::NetworkRoutePolicy> {
    let env = tofu_core_utils::network_auth::route_specs::ProxyEnvironment::capture();
    tofu_core_utils::network_auth::route_specs::NetworkRoutePolicy::load(
        config_dir,
        env,
        std::iter::empty::<String>(),
        1,
    )
    .ok()
}

async fn resolve_managed_config_dir_async() -> Option<std::path::PathBuf> {
    if let Some(dir) = std::env::var_os("TOFU_CONFIG_DIR") {
        return Some(std::path::PathBuf::from(dir));
    }
    let data_dir = std::path::PathBuf::from(std::env::var_os("TOFU_DATA_DIR")?);
    let sub = data_dir.join("config");
    if tokio::fs::metadata(&sub).await.is_ok_and(|m| m.is_dir()) {
        Some(sub)
    } else {
        Some(data_dir)
    }
}

async fn resolve_managed_proxy_in_dir(
    config_dir: std::path::PathBuf,
    parsed: &url::Url,
) -> Option<String> {
    let settings_file = config_dir.join("server_config.json");
    let stamp = tokio::fs::metadata(&settings_file)
        .await
        .ok()
        .and_then(|m| m.modified().ok().map(|t| (t, m.len())));
    if let Some(hit) = cached_managed_proxy(&config_dir, &stamp, parsed) {
        return hit;
    }
    let reload_dir = config_dir.clone();
    let policy = crate::spawn_blocking(move || load_managed_policy(&reload_dir))
        .await
        .ok()??;
    let selected = select_managed_proxy(&policy, parsed);
    let mut guard = managed_policy_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    *guard = Some((config_dir, stamp, policy));
    selected
}

async fn resolve_managed_proxy_for_url(parsed: &url::Url) -> Option<String> {
    if is_loopback_url(parsed) {
        return None;
    }
    // Consult `server_config.json` through the shared `NetworkRoutePolicy`
    // (cached by mtime + size) whenever `TOFU_CONFIG_DIR` or `TOFU_DATA_DIR`
    // is configured, so front-host outbound callers honor `proxy_pool`
    // (including `socks5h://`) and `proxy_bypass_domains`.
    let config_dir = resolve_managed_config_dir_async().await?;
    resolve_managed_proxy_in_dir(config_dir, parsed).await
}

/// Evict-only retention bound for pooled shared `reqwest::Client` instances
/// (retains the existing 32-entry bound aligned with `channels/egress.rs`).
pub(crate) const SHARED_HTTP_CLIENT_POOL_CAPACITY: usize = 32;

type ClientPoolKey = (bool, bool, Option<String>);

struct LruClientPool<V> {
    entries: HashMap<ClientPoolKey, V>,
    order: std::collections::VecDeque<ClientPoolKey>,
    capacity: usize,
}

impl<V: Clone> LruClientPool<V> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: std::collections::VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn get(&mut self, key: &ClientPoolKey) -> Option<V> {
        let hit = self.entries.get(key).cloned()?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(hit)
    }

    fn insert_or_get(&mut self, key: ClientPoolKey, value: V) -> V {
        if let Some(existing) = self.get(&key) {
            return existing;
        }
        while self.entries.len() >= self.capacity {
            if let Some(evicted) = self.order.pop_front() {
                self.entries.remove(&evicted);
            } else {
                self.entries.clear();
                break;
            }
        }
        self.entries.insert(key.clone(), value.clone());
        self.order.push_back(key);
        value
    }
}

fn shared_reqwest_client_with_proxy(
    follow_redirects: bool,
    direct_loopback: bool,
    proxy: Option<String>,
) -> Result<reqwest::Client, OutboundError> {
    static CLIENT_POOL: OnceLock<std::sync::Mutex<LruClientPool<reqwest::Client>>> =
        OnceLock::new();
    let pool = CLIENT_POOL.get_or_init(|| {
        std::sync::Mutex::new(LruClientPool::new(SHARED_HTTP_CLIENT_POOL_CAPACITY))
    });
    let key = (follow_redirects, direct_loopback, proxy.clone());
    if let Some(existing) = pool.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Ok(existing);
    }
    let built = build_reqwest_client(follow_redirects, direct_loopback, proxy.as_deref())
        .map_err(OutboundError::network_pre_send)?;
    Ok(pool
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert_or_get(key, built))
}

pub(crate) async fn shared_reqwest_client_for_url_async(
    parsed: &url::Url,
    follow_redirects: bool,
) -> Result<reqwest::Client, OutboundError> {
    let direct_loopback = is_loopback_url(parsed);
    let proxy = if direct_loopback {
        None
    } else {
        resolve_managed_proxy_for_url(parsed).await
    };
    shared_reqwest_client_with_proxy(follow_redirects, direct_loopback, proxy)
}

fn is_loopback_url(parsed: &url::Url) -> bool {
    let Some(host) = parsed.host_str() else {
        return false;
    };
    host.trim().to_ascii_lowercase().ends_with(".localhost")
        || tofu_contracts::net::is_loopback_host(host)
}

fn parse_http_url(raw_url: &str) -> Result<url::Url, OutboundError> {
    let trimmed = raw_url.trim();
    let parsed = url::Url::parse(trimmed)
        .map_err(|e| OutboundError::network_pre_send(format!("Invalid URI: {e}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(OutboundError::network_pre_send(format!(
            "Unsupported URL scheme: {}",
            parsed.scheme()
        )));
    }
    Ok(parsed)
}

fn build_reqwest_request(
    client: &reqwest::Client,
    method_str: &str,
    url: url::Url,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
) -> Result<reqwest::RequestBuilder, OutboundError> {
    let method = Method::from_bytes(method_str.as_bytes())
        .map_err(|e| OutboundError::network_pre_send(format!("Invalid method: {e}")))?;
    let mut builder = client.request(method, url);
    for (name, value) in headers {
        let header_name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| OutboundError::network_pre_send("Invalid HTTP header name"))?;
        let header_value = HeaderValue::from_str(value)
            .map_err(|_| OutboundError::network_pre_send("Invalid HTTP header value"))?;
        builder = builder.header(header_name, header_value);
    }
    if let Some(bytes) = body {
        builder = builder.body(bytes);
    }
    Ok(builder)
}

pub(crate) use tofu_contracts::net::ip_is_public;

const DNS_LOOKUP_TIMEOUT_SECS: u64 = 5;
/// Matches `reqwest::redirect::Policy::default()` (10 redirects).
const PUBLIC_FETCH_MAX_REDIRECTS: usize = 10;

enum PublicFetchHostCheck {
    Allowed,
    ResolveDns { host: String, port: u16 },
}

fn check_public_fetch_url_host(
    raw_url: &str,
    https_only: bool,
    allow_hosts_env: Option<&str>,
) -> Result<PublicFetchHostCheck, String> {
    let parsed = url::Url::parse(raw_url).map_err(|e| format!("Invalid URL: {e}"))?;
    let scheme_ok = if https_only {
        parsed.scheme() == "https"
    } else {
        matches!(parsed.scheme(), "http" | "https")
    };
    if !scheme_ok {
        return Err(if https_only {
            "Only https URLs are allowed".to_owned()
        } else {
            "Only http and https URLs are allowed".to_owned()
        });
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain credentials".to_owned());
    }
    let Some(host) = parsed.host_str() else {
        return Err("URL missing host".to_owned());
    };
    let host_clean = host
        .trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host_clean.is_empty() {
        return Err("URL missing host".to_owned());
    }
    if let Some(env_name) = allow_hosts_env {
        if let Ok(raw) = std::env::var(env_name) {
            if raw.split(',').any(|h| {
                let candidate = h
                    .trim()
                    .trim_start_matches('[')
                    .trim_end_matches(']')
                    .trim_end_matches('.');
                !candidate.is_empty() && candidate.eq_ignore_ascii_case(&host_clean)
            }) {
                return Ok(PublicFetchHostCheck::Allowed);
            }
        }
    }
    if host_clean == "localhost"
        || host_clean.ends_with(".localhost")
        || host_clean.ends_with(".local")
        || host_clean.ends_with(".internal")
        || host_clean.ends_with(".home.arpa")
    {
        return Err(format!("Host {host} is blocked by SSRF policy"));
    }
    if let Ok(ip) = host_clean.parse::<IpAddr>() {
        if !ip_is_public(ip) {
            return Err(format!("IP {ip} is blocked by SSRF policy"));
        }
        return Ok(PublicFetchHostCheck::Allowed);
    }
    let port = parsed
        .port_or_known_default()
        .unwrap_or(if https_only { 443 } else { 80 });
    Ok(PublicFetchHostCheck::ResolveDns {
        host: host_clean,
        port,
    })
}

fn check_resolved_public_addrs(
    host: &str,
    addrs: impl IntoIterator<Item = std::net::SocketAddr>,
) -> Result<(), String> {
    let mut saw_any = false;
    for addr in addrs {
        saw_any = true;
        if !ip_is_public(addr.ip()) {
            return Err(format!(
                "Resolved IP {} for {host} is blocked by SSRF policy",
                addr.ip()
            ));
        }
    }
    if !saw_any {
        return Err(format!("No IP addresses resolved for {host}"));
    }
    Ok(())
}

async fn validate_public_fetch_url_inner(
    raw_url: &str,
    https_only: bool,
    allow_hosts_env: Option<&str>,
) -> Result<(), String> {
    let PublicFetchHostCheck::ResolveDns { host, port } =
        check_public_fetch_url_host(raw_url, https_only, allow_hosts_env)?
    else {
        return Ok(());
    };
    let addrs = tokio::time::timeout(
        Duration::from_secs(DNS_LOOKUP_TIMEOUT_SECS),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .map_err(|_| format!("DNS resolution timed out for {host}"))?
    .map_err(|e| format!("DNS resolution failed for {host}: {e}"))?;
    check_resolved_public_addrs(&host, addrs)
}

/// Async SSRF guard for user-supplied remote URLs; uses bounded
/// `tokio::net::lookup_host` so DNS resolution never blocks Tokio workers.
/// Fails closed on DNS failure, timeout, empty resolution, non-public IP,
/// private host suffix, or embedded URL credentials.
pub(crate) async fn validate_public_fetch_url_async(
    raw_url: &str,
    allow_hosts_env: Option<&str>,
) -> Result<(), String> {
    validate_public_fetch_url_inner(raw_url, false, allow_hosts_env).await
}

/// Strict HTTPS-only variant of [`validate_public_fetch_url_async`].
pub(crate) async fn validate_public_https_fetch_url_async(
    raw_url: &str,
    allow_hosts_env: Option<&str>,
) -> Result<(), String> {
    validate_public_fetch_url_inner(raw_url, true, allow_hosts_env).await
}

/// Perform a bounded outbound request validating the initial URL AND every
/// redirect hop (`301`/`302`/`303`/`307`/`308`) against the SSRF policy
/// before connecting. Never follows redirects blindly.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_bytes_public_validated_redirects(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout_secs: u64,
    max_response_bytes: usize,
    https_only: bool,
    allow_hosts_env: Option<&str>,
) -> Result<OutboundResponse, OutboundError> {
    validate_public_fetch_url_inner(raw_url, https_only, allow_hosts_env)
        .await
        .map_err(OutboundError::network)?;
    request_bytes_validated_redirects_after_initial(
        method,
        raw_url,
        headers,
        body,
        timeout_secs,
        max_response_bytes,
        https_only,
        allow_hosts_env,
    )
    .await
}

fn is_sensitive_auth_header(name: &str) -> bool {
    name.eq_ignore_ascii_case("authorization")
        || name.eq_ignore_ascii_case("cookie")
        || name.eq_ignore_ascii_case("proxy-authorization")
        || name.eq_ignore_ascii_case("x-goog-api-key")
        || name.eq_ignore_ascii_case("x-api-key")
        || name.eq_ignore_ascii_case("chatgpt-account-id")
        || name.eq_ignore_ascii_case("api-key")
        || name.eq_ignore_ascii_case("zotero-api-key")
        || name.eq_ignore_ascii_case("provider-api-key")
}

/// Follow redirects with strict per-hop SSRF validation on every `Location`
/// target. Split out so tests can exercise real loopback redirect servers
/// while still asserting every redirect hop is strictly fail-closed.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn request_bytes_validated_redirects_after_initial(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout_secs: u64,
    max_response_bytes: usize,
    https_only: bool,
    allow_hosts_env: Option<&str>,
) -> Result<OutboundResponse, OutboundError> {
    let mut current_url = raw_url.to_owned();
    let mut current_method = method.to_owned();
    let mut current_body = body;
    let mut current_headers = headers.to_vec();

    for hop in 0..=PUBLIC_FETCH_MAX_REDIRECTS {
        let resp = request_bytes(
            &current_method,
            &current_url,
            &current_headers,
            current_body.clone(),
            timeout_secs,
            false,
            max_response_bytes,
        )
        .await?;

        if !matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            return Ok(resp);
        }
        if hop == PUBLIC_FETCH_MAX_REDIRECTS {
            return Err(OutboundError::network(format!(
                "Redirect limit ({PUBLIC_FETCH_MAX_REDIRECTS}) exceeded"
            )));
        }
        let Some(location) = resp
            .headers
            .get("location")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        else {
            return Ok(resp);
        };
        let base = url::Url::parse(&current_url)
            .map_err(|e| OutboundError::network(format!("Invalid base URL: {e}")))?;
        let next = base
            .join(location)
            .map_err(|e| OutboundError::network(format!("Invalid redirect Location: {e}")))?;
        let next_str = next.as_str().to_owned();
        validate_public_fetch_url_inner(&next_str, https_only, allow_hosts_env)
            .await
            .map_err(|e| OutboundError::network(format!("Blocked redirect target: {e}")))?;

        let same_origin = base.scheme() == next.scheme()
            && base.host_str() == next.host_str()
            && base.port_or_known_default() == next.port_or_known_default();
        if !same_origin {
            current_headers.retain(|(k, _)| !is_sensitive_auth_header(k));
        }
        if resp.status == 303
            || (matches!(resp.status, 301 | 302) && current_method.eq_ignore_ascii_case("POST"))
        {
            current_method = "GET".to_owned();
            current_body = None;
        }
        current_url = next_str;
    }
    Err(OutboundError::network(
        "Redirect loop terminated unexpectedly",
    ))
}

/// Perform a bounded outbound HTTP/HTTPS request using native async `reqwest`.
pub(crate) async fn request_bytes(
    method: &str,
    raw_url: &str,
    headers: &[(String, String)],
    body: Option<Vec<u8>>,
    timeout_secs: u64,
    follow_redirects: bool,
    max_response_bytes: usize,
) -> Result<OutboundResponse, OutboundError> {
    let parsed = parse_http_url(raw_url)?;
    let client = shared_reqwest_client_for_url_async(&parsed, follow_redirects).await?;
    let req = build_reqwest_request(&client, method, parsed, headers, body)?;

    let timeout_dur = Duration::from_secs(timeout_secs.max(1));
    let deadline = tokio::time::Instant::now() + timeout_dur;

    let mut resp = tokio::time::timeout_at(deadline, req.send())
        .await
        .map_err(|_| OutboundError::timeout(format!("Request timed out ({timeout_secs}s)")))?
        .map_err(|e| {
            if e.is_timeout() {
                OutboundError::timeout(format!("Request timed out ({timeout_secs}s)"))
            } else if e.is_connect() || e.is_builder() {
                OutboundError::network_pre_send(format!(
                    "HTTP request failed before send: {}",
                    format_reqwest_error(e)
                ))
            } else {
                OutboundError::network(format!("HTTP request failed: {}", format_reqwest_error(e)))
            }
        })?;

    let status = resp.status().as_u16();
    let mut resp_headers = HashMap::new();
    for (k, v) in resp.headers() {
        if let Ok(s) = v.to_str() {
            resp_headers.insert(k.as_str().to_ascii_lowercase(), s.to_owned());
        }
    }

    let mut out_bytes = Vec::new();
    loop {
        let chunk_opt = tokio::time::timeout_at(deadline, resp.chunk())
            .await
            .map_err(|_| OutboundError::timeout("Response body read timed out"))?
            .map_err(|e| {
                if e.is_timeout() {
                    OutboundError::timeout("Response body read timed out")
                } else {
                    OutboundError::network(format!("Body read failed: {}", format_reqwest_error(e)))
                }
            })?;
        let Some(chunk) = chunk_opt else {
            break;
        };
        if out_bytes.len().saturating_add(chunk.len()) > max_response_bytes {
            return Err(OutboundError::network(format!(
                "Response exceeded {max_response_bytes} byte limit"
            )));
        }
        out_bytes.extend_from_slice(&chunk);
    }

    Ok(OutboundResponse {
        status,
        headers: resp_headers,
        body: out_bytes,
    })
}

/// Send a non-redirecting provider POST with a local cancellation acknowledgement.
/// A stopped result means the in-flight request future and its connection were dropped.
pub(super) async fn post_bytes_until_stopped(
    raw_url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout_secs: u64,
    max_response_bytes: usize,
    stop: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<Option<OutboundResponse>, OutboundError> {
    if *stop.borrow() {
        return Ok(None);
    }
    tokio::select! {
        biased;
        _ = stop.wait_for(|requested| *requested) => Ok(None),
        result = request_bytes(
            "POST",
            raw_url,
            headers,
            Some(body),
            timeout_secs,
            false,
            max_response_bytes,
        ) => result.map(Some),
    }
}

/// Pre-opened upstream HTTP response stream whose status & headers have already
/// been received before emitting any SSE frames downstream (enabling true
/// pre-first-byte multi-candidate failover on 401/402/429/5xx).
pub(crate) struct OpenedStreamResponse {
    pub status: u16,
    resp: reqwest::Response,
    chunk_timeout: Duration,
}

impl OpenedStreamResponse {
    /// Borrow the upstream response headers without allocation (for example
    /// `Retry-After` or `x-ratelimit-reset*`).
    pub(crate) fn headers(&self) -> &http::HeaderMap {
        self.resp.headers()
    }

    /// Drain up to `max_bytes` from a non-2xx upstream response for error diagnostics.
    pub(crate) async fn read_error_body(mut self, max_bytes: usize) -> Vec<u8> {
        let mut out = Vec::new();
        while out.len() < max_bytes {
            let chunk_res = tokio::time::timeout(self.chunk_timeout, self.resp.chunk()).await;
            let Ok(Ok(Some(chunk))) = chunk_res else {
                break;
            };
            let take = (max_bytes - out.len()).min(chunk.len());
            out.extend_from_slice(&chunk[..take]);
        }
        out
    }

    /// Stream decoded UTF-8 lines from the already-opened upstream response into `line_tx`.
    pub(crate) async fn stream_lines_into(
        mut self,
        line_tx: mpsc::Sender<String>,
    ) -> Result<u16, OutboundError> {
        let status = self.status;
        let mut pending = Vec::<u8>::new();
        loop {
            let chunk_opt = tokio::time::timeout(self.chunk_timeout, self.resp.chunk())
                .await
                .map_err(|_| OutboundError::timeout("Upstream stream timed out"))?
                .map_err(|e| {
                    if e.is_timeout() {
                        OutboundError::timeout("Upstream stream timed out")
                    } else {
                        OutboundError::network(format!(
                            "Stream read error: {}",
                            format_reqwest_error(e)
                        ))
                    }
                })?;
            let Some(chunk) = chunk_opt else {
                break;
            };
            pending.extend_from_slice(&chunk);
            while let Some(pos) = pending.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = pending.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes)
                    .trim_end_matches(['\r', '\n'])
                    .to_owned();
                if line_tx.send(line).await.is_err() {
                    return Ok(status);
                }
            }
        }
        if !pending.is_empty() {
            let tail = String::from_utf8_lossy(&pending)
                .trim_end_matches(['\r', '\n'])
                .to_owned();
            let _ = line_tx.send(tail).await;
        }
        Ok(status)
    }
}

/// Send an upstream HTTP/HTTPS POST request and await ONLY the response headers/status.
pub(crate) async fn open_post_stream(
    raw_url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout_secs: u64,
) -> Result<OpenedStreamResponse, OutboundError> {
    let parsed = parse_http_url(raw_url)?;
    let client = shared_reqwest_client_for_url_async(&parsed, false).await?;
    let req = build_reqwest_request(&client, "POST", parsed, headers, Some(body))?;

    let chunk_timeout = Duration::from_secs(timeout_secs.max(1));
    let resp = tokio::time::timeout(chunk_timeout, req.send())
        .await
        .map_err(|_| OutboundError::timeout("Upstream connect timed out"))?
        .map_err(|e| {
            if e.is_timeout() {
                OutboundError::timeout("Upstream connect timed out")
            } else {
                OutboundError::network(format!(
                    "Upstream connect failed: {}",
                    format_reqwest_error(e)
                ))
            }
        })?;
    let status = resp.status().as_u16();
    Ok(OpenedStreamResponse {
        status,
        resp,
        chunk_timeout,
    })
}

/// Stream SSE lines from an upstream HTTP/HTTPS POST endpoint into `line_tx`.
/// Returns `Ok(status)` or `Err(OutboundError)`.
pub(crate) async fn stream_post_lines(
    raw_url: &str,
    headers: &[(String, String)],
    body: Vec<u8>,
    timeout_secs: u64,
    line_tx: mpsc::Sender<String>,
) -> Result<u16, OutboundError> {
    let opened = open_post_stream(raw_url, headers, body, timeout_secs).await?;
    opened.stream_lines_into(line_tx).await
}

#[cfg(test)]
mod native_http_client_tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;

    async fn read_http_head(
        stream: &mut tokio::net::TcpStream,
    ) -> (String, HashMap<String, String>, Vec<u8>) {
        let mut reader = BufReader::new(stream);
        let mut request_line = String::new();
        reader.read_line(&mut request_line).await.unwrap();
        let mut headers = HashMap::new();
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line).await.unwrap();
            assert_ne!(n, 0, "unexpected EOF reading request headers");
            if line == "\r\n" {
                break;
            }
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
            }
        }
        let len: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let mut body = vec![0u8; len];
        if len > 0 {
            reader.read_exact(&mut body).await.unwrap();
        }
        (request_line, headers, body)
    }

    #[tokio::test]
    async fn sends_custom_and_authorization_headers_without_spawning_child_process() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/private-headers", listener.local_addr().unwrap());
        let authorization = "Bearer local-test-secret";

        let server = crate::spawn_task(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let (req_line, headers, body) = read_http_head(&mut socket).await;
            assert!(req_line.starts_with("POST /private-headers HTTP/1.1"));
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some(authorization)
            );
            assert_eq!(
                headers.get("x-custom-trace").map(String::as_str),
                Some("trace-42")
            );
            assert_eq!(body, b"{\"ping\":true}");
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nX-Reply-Header: pong\r\nContent-Length: 2\r\n\r\nok",
                )
                .await
                .unwrap();
        });

        let resp = request_bytes(
            "POST",
            &url,
            &[
                ("Authorization".into(), authorization.into()),
                ("X-Custom-Trace".into(), "trace-42".into()),
            ],
            Some(b"{\"ping\":true}".to_vec()),
            5,
            false,
            1024,
        )
        .await
        .unwrap();
        server.await.unwrap();

        assert_eq!(resp.status, 200);
        assert_eq!(resp.body, b"ok");
        assert_eq!(
            resp.headers.get("x-reply-header").map(String::as_str),
            Some("pong")
        );
        #[cfg(target_os = "linux")]
        {
            let has_curl_child = std::fs::read_dir("/proc/self/task")
                .unwrap()
                .filter_map(Result::ok)
                .filter_map(|thread| std::fs::read_to_string(thread.path().join("children")).ok())
                .flat_map(|children| {
                    children
                        .split_whitespace()
                        .filter_map(|pid| {
                            std::fs::read_to_string(format!("/proc/{pid}/cmdline")).ok()
                        })
                        .collect::<Vec<_>>()
                })
                .any(|cmdline| cmdline.contains("curl") && cmdline.contains(&url));
            assert!(!has_curl_child, "must never spawn a curl child process");
        }
    }

    #[tokio::test]
    async fn enforces_timeout_and_max_response_bytes_guard() {
        // Timeout test: server accepts connection and holds headers open past 1s.
        let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow_url = format!("http://{}/slow", slow_listener.local_addr().unwrap());
        let slow_server = crate::spawn_task(async move {
            let (_socket, _) = slow_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(3)).await;
        });
        let err = request_bytes("GET", &slow_url, &[], None, 1, false, 1024)
            .await
            .unwrap_err();
        assert!(err.timed_out, "expected timeout error, got: {err:?}");
        slow_server.abort();

        // Max response bytes guard: server sends 64 bytes when limit is 16 bytes.
        let big_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let big_url = format!("http://{}/big", big_listener.local_addr().unwrap());
        let big_server = crate::spawn_task(async move {
            let (mut socket, _) = big_listener.accept().await.unwrap();
            let _ = read_http_head(&mut socket).await;
            let payload = "x".repeat(64);
            let reply = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{payload}",
                payload.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
        });
        let err = request_bytes("GET", &big_url, &[], None, 5, false, 16)
            .await
            .unwrap_err();
        assert!(!err.timed_out);
        assert!(err.detail.contains("exceeded 16 byte limit"), "{err:?}");
        big_server.await.unwrap();
    }

    #[tokio::test]
    async fn enforces_redirect_policy_none_and_max_five_hops() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::spawn_task(async move {
            for _ in 0..10 {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                crate::spawn_task(async move {
                    let (req_line, _, _) = read_http_head(&mut socket).await;
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let reply = match path {
                        "/hop0" => "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /hop1\r\nContent-Length: 0\r\n\r\n".to_owned(),
                        "/hop1" => "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /final\r\nContent-Length: 0\r\n\r\n".to_owned(),
                        "/final" => "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 4\r\n\r\ndone".to_owned(),
                        p if p.starts_with("/loop/") => {
                            let n: usize = p.trim_start_matches("/loop/").parse().unwrap_or(0);
                            format!("HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /loop/{}\r\nContent-Length: 0\r\n\r\n", n + 1)
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    };
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });

        // follow_redirects = false returns 302 with location header.
        let no_follow = request_bytes(
            "GET",
            &format!("http://{addr}/hop0"),
            &[],
            None,
            5,
            false,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(no_follow.status, 302);
        assert_eq!(
            no_follow.headers.get("location").map(String::as_str),
            Some("/hop1")
        );

        // follow_redirects = true follows 2 hops to 200 OK.
        let followed = request_bytes(
            "GET",
            &format!("http://{addr}/hop0"),
            &[],
            None,
            5,
            true,
            1024,
        )
        .await
        .unwrap();
        assert_eq!(followed.status, 200);
        assert_eq!(followed.body, b"done");

        // Exceeding 5 hops fails cleanly.
        let too_many = request_bytes(
            "GET",
            &format!("http://{addr}/loop/0"),
            &[],
            None,
            5,
            true,
            1024,
        )
        .await
        .unwrap_err();
        assert!(!too_many.timed_out);
        server.abort();
    }

    #[tokio::test]
    async fn validated_redirects_strip_provider_auth_headers_cross_origin() {
        const ENV_KEY: &str = "TOFU_TEST_REDIRECT_ALLOW_HOSTS_STRIP_HDRS";
        struct EnvGuard;
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                std::env::remove_var(ENV_KEY);
            }
        }
        std::env::set_var(ENV_KEY, "127.0.0.1");
        let _guard = EnvGuard;

        let target_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target_addr = target_listener.local_addr().unwrap();
        let seen_cross_headers = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let seen_cross_clone = std::sync::Arc::clone(&seen_cross_headers);
        let target_server = crate::spawn_task(async move {
            let (mut socket, _) = target_listener.accept().await.unwrap();
            let (_line, headers, _body) = read_http_head(&mut socket).await;
            *seen_cross_clone.lock().unwrap() = headers;
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 5\r\n\r\ncross",
                )
                .await
                .unwrap();
        });

        let origin_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin_addr = origin_listener.local_addr().unwrap();
        let seen_same_headers = std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));
        let seen_same_clone = std::sync::Arc::clone(&seen_same_headers);
        let origin_server = crate::spawn_task(async move {
            for _ in 0..3 {
                let Ok((mut socket, _)) = origin_listener.accept().await else {
                    break;
                };
                let seen_same = std::sync::Arc::clone(&seen_same_clone);
                crate::spawn_task(async move {
                    let (req_line, headers, _) = read_http_head(&mut socket).await;
                    let path = req_line.split_whitespace().nth(1).unwrap_or("/");
                    let reply = match path {
                        "/to-cross" => format!(
                            "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: http://{target_addr}/dest\r\nContent-Length: 0\r\n\r\n"
                        ),
                        "/to-same" => "HTTP/1.1 302 Found\r\nConnection: close\r\nLocation: /same-dest\r\nContent-Length: 0\r\n\r\n".to_owned(),
                        "/same-dest" => {
                            *seen_same.lock().unwrap() = headers;
                            "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 4\r\n\r\nsame".to_owned()
                        }
                        _ => "HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n".to_owned(),
                    };
                    let _ = socket.write_all(reply.as_bytes()).await;
                });
            }
        });

        let headers = vec![
            ("Authorization".into(), "Bearer tok".into()),
            ("Cookie".into(), "sid=1".into()),
            ("Proxy-Authorization".into(), "Basic abc".into()),
            ("X-Goog-Api-Key".into(), "goog-secret".into()),
            ("x-api-key".into(), "ant-secret".into()),
            ("ChatGPT-Account-Id".into(), "acct-secret".into()),
            ("Api-Key".into(), "azure-secret".into()),
            ("Zotero-API-Key".into(), "zotero-secret".into()),
            ("Provider-Api-Key".into(), "prov-secret".into()),
            ("X-Safe-Trace".into(), "keep-me".into()),
        ];

        let cross_resp = request_bytes_validated_redirects_after_initial(
            "GET",
            &format!("http://{origin_addr}/to-cross"),
            &headers,
            None,
            5,
            1024,
            false,
            Some(ENV_KEY),
        )
        .await
        .unwrap();
        assert_eq!(cross_resp.body, b"cross");
        target_server.await.unwrap();
        let cross_got = seen_cross_headers.lock().unwrap().clone();
        for forbidden in [
            "authorization",
            "cookie",
            "proxy-authorization",
            "x-goog-api-key",
            "x-api-key",
            "chatgpt-account-id",
            "api-key",
            "zotero-api-key",
            "provider-api-key",
        ] {
            assert!(
                !cross_got.contains_key(forbidden),
                "header {forbidden} must be stripped on cross-origin redirect, got: {cross_got:?}"
            );
        }
        assert_eq!(
            cross_got.get("x-safe-trace").map(String::as_str),
            Some("keep-me")
        );

        let same_resp = request_bytes_validated_redirects_after_initial(
            "GET",
            &format!("http://{origin_addr}/to-same"),
            &headers,
            None,
            5,
            1024,
            false,
            Some(ENV_KEY),
        )
        .await
        .unwrap();
        assert_eq!(same_resp.body, b"same");
        origin_server.await.unwrap();
        let same_got = seen_same_headers.lock().unwrap().clone();
        assert_eq!(
            same_got.get("x-goog-api-key").map(String::as_str),
            Some("goog-secret")
        );
        assert_eq!(
            same_got.get("x-api-key").map(String::as_str),
            Some("ant-secret")
        );
        assert_eq!(
            same_got.get("chatgpt-account-id").map(String::as_str),
            Some("acct-secret")
        );
        assert_eq!(
            same_got.get("api-key").map(String::as_str),
            Some("azure-secret")
        );
        assert_eq!(
            same_got.get("zotero-api-key").map(String::as_str),
            Some("zotero-secret")
        );
        assert_eq!(
            same_got.get("provider-api-key").map(String::as_str),
            Some("prov-secret")
        );
    }

    #[test]
    fn ip_is_public_rejects_special_use_and_transition_ranges() {
        for blocked in [
            "198.18.0.1",
            "198.19.255.254",
            "2001::82d3:f96",
            "2001:0000:4136:e378:8000:63bf:3fff:fdd2",
            "2002:7f00:0001::1",
            "2002:0a00:0001::1",
            "2002:a9fe:a9fe::1",
            "2002:c612:0001::1",
            "64:ff9b::127.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "64:ff9b:1:ffff::1.1.1.1",
            "fec0::1",
            "feff::1",
            "100::1",
            "100::ffff:ffff:ffff:ffff",
            "2001:2::1",
            "2001:2:0:ffff::1",
            "0.1.2.3",
            "192.0.0.1",
            "240.0.0.1",
            "2001:10::1",
            "2001:20::1",
            "::ffff:0:8.8.8.8",
            "::ffff:0:127.0.0.1",
            "4000::1",
            "5f00::1",
            "64:ff9b:2::1",
            "100:0:0:1::1",
        ] {
            let ip: IpAddr = blocked.parse().unwrap();
            assert!(!ip_is_public(ip), "expected {blocked} to be rejected");
        }
        for allowed in [
            "1.1.1.1",
            "93.184.216.34",
            "198.17.255.255",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "2001:2:1::1",
            "2002:0101:0101::1",
            "64:ff9b::1.1.1.1",
        ] {
            let ip: IpAddr = allowed.parse().unwrap();
            assert!(ip_is_public(ip), "expected {allowed} to remain public");
        }
    }

    #[test]
    fn build_reqwest_client_error_omits_proxy_credentials() {
        for bad_proxy in [
            "http://proxyuser:s3cr3t-pass@127.0.0.1:99999",
            "http://proxyuser:s3cr3t-pass@",
            "socks5://proxyuser:s3cr3t-pass@",
            "mailto:proxyuser:s3cr3t-pass@",
            "mailto:proxyuser:s3cr3t-pass@?token=xyz",
            "mailto:proxyuser:s3cr3t-pass@bad host",
            "data:proxyuser:s3cr3t-pass:bad",
        ] {
            let err = build_reqwest_client(false, false, Some(bad_proxy)).unwrap_err();
            assert!(
                !err.contains("s3cr3t-pass") && !err.contains("proxyuser") && !err.contains("xyz"),
                "proxy error for {bad_proxy} leaked credentials: {err}"
            );
        }
    }

    #[test]
    fn proxy_builder_error_strips_nested_source_credentials() {
        // Confirm `reqwest::Proxy::all` with a hostless non-HTTP scheme leaves a
        // nested URL on `source()` even after `.without_url()`, so the guard stays active.
        let raw_nested = reqwest::Proxy::all("mailto:proxyuser:s3cr3t-pass@")
            .unwrap_err()
            .without_url();
        assert!(
            has_nested_reqwest_url(&raw_nested),
            "expected nested URL in reqwest::Proxy::all error before sanitization"
        );
        let formatted_nested = format_reqwest_error(raw_nested);
        assert!(
            !formatted_nested.contains("s3cr3t-pass") && !formatted_nested.contains("proxyuser"),
            "format_reqwest_error leaked credentials: {formatted_nested}"
        );

        for bad_proxy in [
            "http://proxyuser:s3cr3t-pass@127.0.0.1:99999",
            "http://proxyuser:s3cr3t-pass@",
            "mailto:proxyuser:s3cr3t-pass@",
            "mailto:proxyuser:s3cr3t-pass@?token=xyz",
            "mailto:proxyuser:s3cr3t-pass@bad host",
            "data:proxyuser:s3cr3t-pass:bad",
        ] {
            let err = sanitize_builder_error(reqwest::Proxy::all(bad_proxy).unwrap_err());
            assert!(err.url().is_none(), "expected stripped url for {bad_proxy}");
            assert!(
                !has_nested_reqwest_url(&err),
                "expected no nested url for {bad_proxy}"
            );
            let display = err.to_string();
            let debug = format!("{err:?}");
            for (kind, text) in [("Display", display), ("Debug", debug)] {
                assert!(
                    !text.contains("s3cr3t-pass")
                        && !text.contains("proxyuser")
                        && !text.contains("xyz"),
                    "proxy error {kind} leaked credentials for {bad_proxy}: {text}"
                );
            }
            for src in std::iter::successors(std::error::Error::source(&err), |s| s.source()) {
                let s = src.to_string();
                assert!(
                    !s.contains("s3cr3t-pass") && !s.contains("proxyuser") && !s.contains("xyz"),
                    "proxy error source leaked credentials for {bad_proxy}: {s}"
                );
            }
        }
    }

    #[tokio::test]
    async fn opened_stream_response_exposes_upstream_headers() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::spawn_task(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = read_http_head(&mut socket).await;
            socket
                .write_all(
                    b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nX-RateLimit-Reset-Requests: 15s\r\nContent-Length: 0\r\n\r\n",
                )
                .await
                .unwrap();
        });

        let opened = open_post_stream(&format!("http://{addr}/chat"), &[], b"{}".to_vec(), 5)
            .await
            .unwrap_or_else(|e| panic!("expected stream open: {e:?}"));
        assert_eq!(opened.status, 429);
        assert_eq!(
            opened
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()),
            Some("42")
        );
        assert_eq!(
            opened
                .headers()
                .get("x-ratelimit-reset-requests")
                .and_then(|v| v.to_str().ok()),
            Some("15s")
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn resolve_managed_proxy_in_dir_caches_reloads_and_preserves_on_error() {
        let loopback = url::Url::parse("http://127.0.0.1:8080/x").unwrap();
        assert_eq!(resolve_managed_proxy_for_url(&loopback).await, None);

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let target = url::Url::parse("https://example.org/v1").unwrap();
        let settings = dir.join("server_config.json");

        // Missing settings file returns None without crashing.
        assert_eq!(
            resolve_managed_proxy_in_dir(dir.clone(), &target).await,
            None
        );

        // First valid load populates the shared cache entry keyed by (dir, (mtime, len)).
        let first_body = br#"{"proxy_bypass_domains":["example.org"]}"#;
        std::fs::write(&settings, first_body).unwrap();
        let first_meta = std::fs::metadata(&settings).unwrap();
        let first_stamp = Some((first_meta.modified().unwrap(), first_meta.len()));
        let first = resolve_managed_proxy_in_dir(dir.clone(), &target).await;
        assert_eq!(first, None);
        assert_eq!(
            cached_managed_proxy(&dir, &first_stamp, &target),
            Some(None)
        );

        // Second call with unchanged metadata hits the cache.
        assert_eq!(
            resolve_managed_proxy_in_dir(dir.clone(), &target).await,
            None
        );
        assert_eq!(
            cached_managed_proxy(&dir, &first_stamp, &target),
            Some(None)
        );

        // Changing file size invalidates and reloads asynchronously.
        let second_body = br#"{"proxy_bypass_domains":["example.org","extra.example"]}"#;
        std::fs::write(&settings, second_body).unwrap();
        let second_meta = std::fs::metadata(&settings).unwrap();
        let second_stamp = Some((second_meta.modified().unwrap(), second_meta.len()));
        assert_ne!(first_stamp, second_stamp);
        assert_eq!(cached_managed_proxy(&dir, &second_stamp, &target), None);
        assert_eq!(
            resolve_managed_proxy_in_dir(dir.clone(), &target).await,
            None
        );
        assert_eq!(
            cached_managed_proxy(&dir, &second_stamp, &target),
            Some(None)
        );

        // Corrupt reload returns None without overwriting the last valid cache entry.
        std::fs::write(&settings, b"{not-json").unwrap();
        assert_eq!(
            resolve_managed_proxy_in_dir(dir.clone(), &target).await,
            None
        );
        assert_eq!(
            cached_managed_proxy(&dir, &second_stamp, &target),
            Some(None)
        );
    }

    #[test]
    fn parse_http_url_errors_omit_credentials_and_query_tokens() {
        for raw in [
            "http://user:secret@bad host?token=xyz",
            "https://user:secret@127.0.0.1:99999/v1?token=xyz",
            "ftp://user:secret@example.com/file?token=xyz",
            "mailto:user:secret@host?token=xyz",
        ] {
            let err = parse_http_url(raw).unwrap_err();
            for needle in ["user", "secret", "token", "xyz"] {
                assert!(
                    !err.detail.contains(needle),
                    "parse_http_url({raw:?}) leaked {needle:?}: {}",
                    err.detail
                );
            }
        }
    }

    #[tokio::test]
    async fn runtime_request_and_stream_errors_omit_credentials_and_query_tokens() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::spawn_task(async move {
            // 1. request_bytes send error (EOF before response headers)
            let (mut s1, _) = listener.accept().await.unwrap();
            let _ = read_http_head(&mut s1).await;
            drop(s1);

            // 2. request_bytes body read error (truncated response body)
            let (mut s2, _) = listener.accept().await.unwrap();
            let _ = read_http_head(&mut s2).await;
            let _ = s2
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 200\r\n\r\npartial",
                )
                .await;
            drop(s2);

            // 3. open_post_stream connect/send error (EOF before response headers)
            let (mut s3, _) = listener.accept().await.unwrap();
            let _ = read_http_head(&mut s3).await;
            drop(s3);

            // 4. stream_lines_into read error (truncated stream body)
            let (mut s4, _) = listener.accept().await.unwrap();
            let _ = read_http_head(&mut s4).await;
            let _ = s4
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 200\r\n\r\ndata: part\n",
                )
                .await;
            drop(s4);
        });

        let assert_clean = |label: &str, err: OutboundError| {
            for needle in ["alice", "s3cr3t-pass", "api_key", "tok-xyz"] {
                assert!(
                    !err.detail.contains(needle),
                    "{label} leaked {needle:?}: {}",
                    err.detail
                );
            }
        };

        let send_err = request_bytes(
            "GET",
            &format!("http://alice:s3cr3t-pass@{addr}/req?api_key=tok-xyz"),
            &[],
            None,
            5,
            false,
            1024,
        )
        .await
        .unwrap_err();
        assert_clean("request_bytes send", send_err);

        let body_err = request_bytes(
            "GET",
            &format!("http://alice:s3cr3t-pass@{addr}/body?api_key=tok-xyz"),
            &[],
            None,
            5,
            false,
            1024,
        )
        .await
        .unwrap_err();
        assert_clean("request_bytes body", body_err);

        let open_err = match open_post_stream(
            &format!("http://alice:s3cr3t-pass@{addr}/open?api_key=tok-xyz"),
            &[],
            b"{}".to_vec(),
            5,
        )
        .await
        {
            Ok(_) => panic!("expected open_post_stream to fail on EOF"),
            Err(err) => err,
        };
        assert_clean("open_post_stream", open_err);

        let opened = open_post_stream(
            &format!("http://alice:s3cr3t-pass@{addr}/sse?api_key=tok-xyz"),
            &[],
            b"{}".to_vec(),
            5,
        )
        .await
        .unwrap_or_else(|e| panic!("expected stream open to succeed: {e:?}"));
        let (tx, _rx) = mpsc::channel(8);
        let stream_err = opened.stream_lines_into(tx).await.unwrap_err();
        assert_clean("stream_lines_into", stream_err);

        server.await.unwrap();
    }

    #[test]
    fn is_sensitive_auth_header_matches_all_credential_headers_case_insensitively() {
        for name in [
            "Authorization",
            "cookie",
            "PROXY-AUTHORIZATION",
            "X-Goog-Api-Key",
            "x-api-key",
            "ChatGPT-Account-Id",
            "Api-Key",
            "Zotero-API-Key",
            "provider-api-key",
        ] {
            assert!(is_sensitive_auth_header(name), "expected {name} sensitive");
        }
        assert!(!is_sensitive_auth_header("Accept"));
        assert!(!is_sensitive_auth_header("X-Safe-Trace"));
    }

    #[test]
    fn shared_client_pool_evicts_single_lru_entry_instead_of_clearing() {
        let mut pool = LruClientPool::new(SHARED_HTTP_CLIENT_POOL_CAPACITY);
        let key = |i: usize| (false, false, Some(format!("http://proxy-{i}.local:8080")));
        for i in 0..SHARED_HTTP_CLIENT_POOL_CAPACITY {
            assert_eq!(pool.insert_or_get(key(i), i), i);
        }
        // Touch entry 0 so entry 1 becomes least-recently-used.
        assert_eq!(pool.get(&key(0)), Some(0));
        // Duplicate insert preserves existing entry without evicting.
        assert_eq!(pool.insert_or_get(key(2), 999), 2);
        assert_eq!(pool.entries.len(), SHARED_HTTP_CLIENT_POOL_CAPACITY);

        // Inserting one entry past capacity evicts only entry 1; all other 31 survive.
        let extra = SHARED_HTTP_CLIENT_POOL_CAPACITY;
        assert_eq!(pool.insert_or_get(key(extra), extra), extra);
        assert_eq!(pool.entries.len(), SHARED_HTTP_CLIENT_POOL_CAPACITY);
        assert_eq!(pool.order.len(), SHARED_HTTP_CLIENT_POOL_CAPACITY);
        assert_eq!(pool.get(&key(1)), None);
        assert_eq!(pool.get(&key(0)), Some(0));
        assert_eq!(pool.get(&key(extra)), Some(extra));
        for i in 2..SHARED_HTTP_CLIENT_POOL_CAPACITY {
            assert!(pool.entries.contains_key(&key(i)), "entry {i} was wiped");
        }
    }

    #[tokio::test]
    async fn streams_sse_lines_and_reports_mid_stream_truncation() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = crate::spawn_task(async move {
            // Request 1: healthy chunked SSE stream with split lines + trailing line.
            let (mut socket, _) = listener.accept().await.unwrap();
            let (req_line, headers, body) = read_http_head(&mut socket).await;
            assert!(req_line.starts_with("POST /sse HTTP/1.1"));
            assert_eq!(
                headers.get("authorization").map(String::as_str),
                Some("Bearer stream-key")
            );
            assert_eq!(body, b"{\"stream\":true}");
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .await
                .unwrap();
            let part1 = b"data: one\r\ndata: t";
            socket
                .write_all(format!("{:x}\r\n", part1.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(part1).await.unwrap();
            socket.write_all(b"\r\n").await.unwrap();
            socket.flush().await.unwrap();

            let part2 = b"wo\n\ndata: [DONE]";
            socket
                .write_all(format!("{:x}\r\n", part2.len()).as_bytes())
                .await
                .unwrap();
            socket.write_all(part2).await.unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").await.unwrap();
            socket.flush().await.unwrap();
            drop(socket);

            // Request 2: 200 OK with Content-Length: 200, then truncated mid-stream.
            let (mut broken, _) = listener.accept().await.unwrap();
            let _ = read_http_head(&mut broken).await;
            broken
                .write_all(
                    b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 200\r\n\r\ndata: partial\n",
                )
                .await
                .unwrap();
            drop(broken);
        });

        let (tx, mut rx) = mpsc::channel(16);
        let status = stream_post_lines(
            &format!("http://{addr}/sse"),
            &[("Authorization".into(), "Bearer stream-key".into())],
            b"{\"stream\":true}".to_vec(),
            5,
            tx,
        )
        .await
        .unwrap();
        assert_eq!(status, 200);
        let mut lines = Vec::new();
        while let Some(line) = rx.recv().await {
            lines.push(line);
        }
        assert_eq!(lines, vec!["data: one", "data: two", "", "data: [DONE]"]);

        // A received HTTP 200 status must not hide a mid-stream transport failure.
        let (tx2, _rx2) = mpsc::channel(16);
        let err = stream_post_lines(
            &format!("http://{addr}/broken"),
            &[],
            b"{}".to_vec(),
            5,
            tx2,
        )
        .await
        .unwrap_err();
        assert!(
            !err.timed_out,
            "truncation should be a network error: {err:?}"
        );
        server.await.unwrap();
    }

    #[tokio::test]
    async fn paper_stop_cancels_in_flight_https_request_and_closes_socket() {
        let provider = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}/paper-stop", provider.local_addr().unwrap());
        let target = url.clone();
        let (cancel, mut stop) = tokio::sync::watch::channel(false);
        let request = crate::spawn_task(async move {
            post_bytes_until_stopped(&target, &[], b"{}".to_vec(), 10, 1024, &mut stop).await
        });
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), provider.accept())
            .await
            .unwrap()
            .unwrap();
        let mut client_hello = [0; 5];
        tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut client_hello))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            client_hello[0], 0x16,
            "native reqwest rustls client must start an actual TLS handshake"
        );

        cancel.send_replace(true);
        let result = tokio::time::timeout(Duration::from_secs(5), request)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(result.is_none());
        let mut pending = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), socket.read_to_end(&mut pending))
            .await
            .unwrap()
            .unwrap();
    }
}

mod canonical_chat;
mod speech;
pub(super) use speech::request_wav_speech;

/// Resolved provider target for live LLM / image / audio / embedding calls.
#[derive(Clone, Debug)]
pub(crate) struct ResolvedProviderTarget {
    pub(crate) model_id: String,
    pub(crate) wire_model: String,
    pub(crate) provider_id: String,
    pub(crate) base_url: String,
    pub(crate) protocol: String,
    pub(crate) api_key: String,
    pub(crate) extra_headers: Vec<(String, String)>,
    pub(crate) paid_chat: Option<PaidChatRoute>,
}

#[derive(Clone, Debug)]
pub(crate) struct PaidChatRoute {
    pub(crate) revision: u64,
    pub(crate) offering: String,
    pub(crate) deployment: String,
    pub(crate) output_limit: u64,
}

fn str_field<'a>(obj: &'a Map<String, Value>, key: &str) -> &'a str {
    obj.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
}

pub(super) async fn resolve_secret_plaintext(
    store: &RouteStore,
    config_dir: &std::path::Path,
    owner_user_id: i64,
    tenant_id: &str,
    secret_ref: &str,
) -> Option<String> {
    if secret_ref.is_empty() {
        return None;
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    payload.insert(
        "secret_reference".to_owned(),
        Value::String(secret_ref.to_owned()),
    );
    let Value::Object(row) = store
        .query("model_routing.secret.get", payload)
        .await
        .ok()?
    else {
        return None;
    };
    let ciphertext = str_field(&row, "ciphertext");
    if ciphertext.is_empty() {
        return None;
    }
    open_bound_secret(
        config_dir,
        ciphertext,
        "model-routing-credential",
        owner_user_id,
        secret_ref,
    )
    .ok()
}

/// Capabilities that disqualify an offering from generic `chat` / text completion.
/// Mirrors `capabilities_static.json::capability_taxonomy.chat_excluded_caps`.
const CHAT_EXCLUDED_CAPS: &[&str] = &[
    "audio_gen",
    "embedding",
    "image_gen",
    "reranking",
    "transcription",
    "tts",
    "video_gen",
];

const NON_CHAT_KINDS: &[&str] = &[
    "image_generation",
    "video_generation",
    "audio_generation",
    "speech_synthesis",
    "speech_recognition",
    "embedding",
    "reranking",
];

fn is_chat_compatible_entry(obj: &Map<String, Value>) -> bool {
    let kind = str_field(obj, "kind");
    if !kind.is_empty() && NON_CHAT_KINDS.iter().any(|k| kind.eq_ignore_ascii_case(k)) {
        return false;
    }
    if let Some(arr) = obj.get("capabilities").and_then(Value::as_array) {
        let has_chat_cap = arr.iter().any(|c| {
            c.as_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("text")
                    || s.eq_ignore_ascii_case("chat")
                    || s.eq_ignore_ascii_case("cheap")
                    || s.eq_ignore_ascii_case("thinking")
                    || s.eq_ignore_ascii_case("vision")
            })
        });
        let has_excluded = arr.iter().any(|c| {
            c.as_str().is_some_and(|s| {
                CHAT_EXCLUDED_CAPS
                    .iter()
                    .any(|ex| s.eq_ignore_ascii_case(ex))
            })
        });
        if has_excluded && !has_chat_cap {
            return false;
        }
    } else if let Some(map) = obj.get("capabilities").and_then(Value::as_object) {
        let has_chat_cap = ["text", "chat", "cheap", "thinking", "vision"]
            .iter()
            .any(|k| map.get(*k).and_then(Value::as_bool) == Some(true));
        let has_excluded = CHAT_EXCLUDED_CAPS
            .iter()
            .any(|k| map.get(*k).and_then(Value::as_bool) == Some(true));
        if has_excluded && !has_chat_cap {
            return false;
        }
    }
    true
}

/// Resolve an owner's configured provider target from `model_routing.get` for a
/// requested model/capability (`chat`, `image_gen`, `transcription`, `embedding`).
pub(crate) async fn resolve_owner_provider_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    capability: &str,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        requested_model,
        preferred_provider,
        capability,
        OwnedRouteCatalog::Flat,
    )
    .await
}

/// Resolve all healthy, credential-ready chat/text targets for an owner in
/// priority order (used by multi-candidate callers such as `/api/v4/translate`
/// so a rejected or exhausted provider falls through to healthy alternatives).
pub(crate) async fn resolve_owner_chat_candidates(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    capability: &str,
) -> Result<Vec<ResolvedProviderTarget>, String> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let doc_root = routes
        .query("model_routing.get", payload)
        .await
        .map_err(|e| format!("model-routing storage unavailable: {}", e.message))?;
    let Some(doc) = doc_root
        .as_object()
        .and_then(|o| o.get("document"))
        .and_then(Value::as_object)
    else {
        return Err(format!(
            "No {capability} model configured in owner model routing"
        ));
    };
    if doc.contains_key("contract_version") {
        if let Ok(candidates) = canonical_chat::resolve_candidates(
            routes,
            &doc_root,
            owner_user_id,
            tenant_id,
            requested_model,
            preferred_provider,
            None,
            canonical_chat::RoutePolicy::Owned,
            capability,
        )
        .await
        {
            if !candidates.is_empty() {
                return Ok(candidates);
            }
        }
    }
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        requested_model,
        preferred_provider,
        capability,
        OwnedRouteCatalog::Flat,
    )
    .await
    .map(|target| vec![target])
}

pub(crate) async fn resolve_owner_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&tofu_model_routing::domain::NativeModelSelection>,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        requested_model,
        preferred_provider,
        "chat",
        OwnedRouteCatalog::Chat {
            structured,
            policy: canonical_chat::RoutePolicy::Owned,
        },
    )
    .await
}

pub(super) async fn resolve_owner_free_local_chat_selection(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    structured: &tofu_model_routing::domain::NativeModelSelection,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        None,
        None,
        "chat",
        OwnedRouteCatalog::Chat {
            structured: Some(structured),
            policy: canonical_chat::RoutePolicy::ExplicitZeroLocal,
        },
    )
    .await
}

pub(super) async fn resolve_owner_direct_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    structured: Option<&tofu_model_routing::domain::NativeModelSelection>,
    wallet_bound: bool,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        requested_model,
        preferred_provider,
        "chat",
        OwnedRouteCatalog::DirectChat {
            structured,
            wallet_bound,
            free_policy: canonical_chat::RoutePolicy::ExplicitZeroLocal,
            paid_policy: canonical_chat::RoutePolicy::PaidLocal,
        },
    )
    .await
}

pub(super) async fn resolve_owner_headless_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    structured: &tofu_model_routing::domain::NativeModelSelection,
    wallet_bound: bool,
    tofudb: bool,
) -> Result<ResolvedProviderTarget, String> {
    let free_policy = if tofudb {
        canonical_chat::RoutePolicy::ExplicitZeroOwned
    } else {
        canonical_chat::RoutePolicy::ExplicitZeroLocal
    };
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        None,
        None,
        "chat",
        OwnedRouteCatalog::DirectChat {
            structured: Some(structured),
            wallet_bound,
            free_policy,
            paid_policy: canonical_chat::RoutePolicy::PaidHeadlessLocal,
        },
    )
    .await
}

pub(super) async fn resolve_free_local_owner_chat_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        requested_model,
        None,
        "chat",
        OwnedRouteCatalog::Chat {
            structured: None,
            policy: canonical_chat::RoutePolicy::FreeLocal,
        },
    )
    .await
}

pub(super) async fn resolve_free_local_owner_speech_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Result<ResolvedProviderTarget, String> {
    resolve_provider_target(
        routes,
        owner_user_id,
        tenant_id,
        None,
        None,
        "tts",
        OwnedRouteCatalog::Chat {
            structured: None,
            policy: canonical_chat::RoutePolicy::FreeLocal,
        },
    )
    .await
}

enum OwnedRouteCatalog<'a> {
    Flat,
    Chat {
        structured: Option<&'a tofu_model_routing::domain::NativeModelSelection>,
        policy: canonical_chat::RoutePolicy,
    },
    DirectChat {
        structured: Option<&'a tofu_model_routing::domain::NativeModelSelection>,
        wallet_bound: bool,
        free_policy: canonical_chat::RoutePolicy,
        paid_policy: canonical_chat::RoutePolicy,
    },
}

async fn resolve_provider_target(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    capability: &str,
    catalog: OwnedRouteCatalog<'_>,
) -> Result<ResolvedProviderTarget, String> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    let doc_root = routes
        .query("model_routing.get", payload)
        .await
        .map_err(|e| format!("model-routing storage unavailable: {}", e.message))?;
    let Some(doc) = doc_root
        .as_object()
        .and_then(|o| o.get("document"))
        .and_then(Value::as_object)
    else {
        return Err(format!(
            "No {capability} model configured in owner model routing"
        ));
    };

    if let OwnedRouteCatalog::DirectChat {
        structured,
        wallet_bound,
        free_policy,
        paid_policy,
    } = catalog
    {
        if doc.contains_key("contract_version") {
            let free = canonical_chat::resolve(
                routes,
                &doc_root,
                owner_user_id,
                tenant_id,
                requested_model,
                preferred_provider,
                structured,
                free_policy,
                capability,
            )
            .await;
            if free.is_ok()
                || !wallet_bound
                || !super::billing::billing_enabled_async(routes.data_dir()).await
            {
                return free;
            }
            return canonical_chat::resolve(
                routes,
                &doc_root,
                owner_user_id,
                tenant_id,
                requested_model,
                preferred_provider,
                structured,
                paid_policy,
                capability,
            )
            .await;
        }
        if structured.is_some() {
            return Err("No authorized chat route is configured for this model.".to_owned());
        }
    }

    if let OwnedRouteCatalog::Chat { structured, policy } = catalog {
        if doc.contains_key("contract_version") {
            return canonical_chat::resolve(
                routes,
                &doc_root,
                owner_user_id,
                tenant_id,
                requested_model,
                preferred_provider,
                structured,
                policy,
                capability,
            )
            .await;
        }
        if policy != canonical_chat::RoutePolicy::Owned || structured.is_some() {
            return Err("No authorized chat route is configured for this model.".to_owned());
        }
    }

    let providers = doc
        .get("providers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let connections = doc
        .get("connections")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let credentials = doc
        .get("credentials")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let offerings = doc
        .get("offerings")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let deployments = doc
        .get("deployments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let accesses = doc
        .get("provider_accesses")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let req_model = requested_model.map(str::trim).filter(|s| !s.is_empty());
    let pref_prov = preferred_provider.map(str::trim).filter(|s| !s.is_empty());

    // (model_id, wire_model, provider_id, conn_id, provider_access_id)
    let mut matched: Option<(String, String, String, String, String)> =
        if doc.contains_key("contract_version") {
            match_v2_flat_target(
                offerings,
                deployments,
                accesses,
                req_model,
                pref_prov,
                capability,
            )
        } else {
            None
        };

    // Search offerings first, then deployments. Legacy flat documents
    // only: v2 documents carry no flat provider_id/model_id/wire_model
    // fields and were matched by the join above.
    let mut candidates: Vec<&Map<String, Value>> = Vec::new();
    for item in offerings.iter().chain(deployments.iter()) {
        if doc.contains_key("contract_version") {
            break;
        }
        if let Some(obj) = item.as_object() {
            if obj.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            candidates.push(obj);
        }
    }

    for obj in &candidates {
        let prov_id = str_field(obj, "provider_id");
        if let Some(pref) = pref_prov {
            if !prov_id.eq_ignore_ascii_case(pref) {
                continue;
            }
        }
        let offering_id = str_field(obj, "offering_id");
        let model_id = str_field(obj, "model_id");
        let wire_model = {
            let wm = str_field(obj, "wire_model");
            if !wm.is_empty() {
                wm
            } else if !model_id.is_empty() {
                model_id
            } else {
                offering_id
            }
        };
        let cap_matches = if capability == "chat" {
            is_chat_compatible_entry(obj)
        } else {
            obj.get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|c| {
                        c.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case(capability))
                    })
                })
                || obj
                    .get("capabilities")
                    .and_then(Value::as_object)
                    .is_some_and(|m| m.get(capability).and_then(Value::as_bool) == Some(true))
                || str_field(obj, "kind").eq_ignore_ascii_case(capability)
        };
        if !cap_matches {
            continue;
        }
        if let Some(want) = req_model {
            let matches_model = model_id.eq_ignore_ascii_case(want)
                || wire_model.eq_ignore_ascii_case(want)
                || offering_id.eq_ignore_ascii_case(want);
            if !matches_model {
                continue;
            }
        }
        let conn_id = str_field(obj, "connection_id");
        let canonical = if !model_id.is_empty() {
            model_id
        } else {
            wire_model
        };
        matched = Some((
            canonical.to_owned(),
            wire_model.to_owned(),
            prov_id.to_owned(),
            conn_id.to_owned(),
            str_field(obj, "provider_access_id").to_owned(),
        ));
        break;
    }

    let Some((model_id, wire_model, provider_id, conn_id, provider_access_id)) = matched else {
        return Err(match req_model {
            Some(m) => format!("Model {m:?} is not configured in owner model routing"),
            None => format!("No {capability} model configured in owner model routing"),
        });
    };

    // Find connection for base_url + protocol.
    let conn_obj = connections.iter().filter_map(Value::as_object).find(|c| {
        (!conn_id.is_empty() && str_field(c, "connection_id") == conn_id)
            || (!provider_id.is_empty() && str_field(c, "provider_id") == provider_id)
    });
    let prov_obj = providers
        .iter()
        .filter_map(Value::as_object)
        .find(|p| str_field(p, "provider_id") == provider_id);

    let base_url = conn_obj
        .map(|c| str_field(c, "base_url"))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            prov_obj
                .map(|p| str_field(p, "base_url"))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .trim_end_matches('/')
        .to_owned();
    if base_url.is_empty() {
        return Err(format!(
            "Provider {provider_id:?} has no configured base_url"
        ));
    }

    let protocol = conn_obj
        .map(|c| str_field(c, "protocol"))
        .filter(|s| !s.is_empty())
        .or_else(|| {
            prov_obj
                .map(|p| str_field(p, "protocol"))
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("openai")
        .to_ascii_lowercase();

    // Resolve credential secret if present.
    let cred_obj = credentials.iter().filter_map(Value::as_object).find(|c| {
        c.get("enabled").and_then(Value::as_bool) != Some(false)
            && ((!provider_access_id.is_empty()
                && str_field(c, "provider_access_id") == provider_access_id)
                || (!provider_id.is_empty() && str_field(c, "provider_id") == provider_id))
    });
    let api_key = if let Some(cred) = cred_obj {
        let secret_ref = str_field(cred, "secret_reference");
        if !secret_ref.is_empty() {
            resolve_secret_plaintext(
                routes.route_store(),
                &routes.config_dir(),
                owner_user_id,
                tenant_id,
                secret_ref,
            )
            .await
            .unwrap_or_default()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    let mut extra_headers = Vec::new();
    if let Some(hdrs) = conn_obj
        .and_then(|c| c.get("headers"))
        .and_then(Value::as_object)
    {
        for (k, v) in hdrs {
            if let Some(vs) = v.as_str() {
                extra_headers.push((k.clone(), vs.to_owned()));
            }
        }
    }

    Ok(ResolvedProviderTarget {
        model_id,
        wire_model,
        provider_id,
        base_url,
        protocol,
        api_key,
        extra_headers,
        paid_chat: None,
    })
}

/// Join a v2 routing document the way the stored shape actually looks:
/// offering -> provider access -> provider_id, offering ->
/// deployments (`wire_model_id` + `connection_id`). Returns
/// `(model_id, wire_model, provider_id, conn_id, provider_access_id)`.
/// Media callers pass the official model id as the request and the
/// creator id as the preferred provider, so both spellings match.
/// Pending-identity offerings (no official model reference) are
/// non-callable drafts and never match.
fn match_v2_flat_target(
    offerings: &[Value],
    deployments: &[Value],
    accesses: &[Value],
    requested_model: Option<&str>,
    preferred_provider: Option<&str>,
    capability: &str,
) -> Option<(String, String, String, String, String)> {
    let mut access_provider: HashMap<&str, (&str, bool)> = HashMap::new();
    for access in accesses.iter().filter_map(Value::as_object) {
        let access_id = str_field(access, "provider_access_id");
        if !access_id.is_empty() {
            access_provider.insert(
                access_id,
                (
                    str_field(access, "provider_id"),
                    access.get("enabled").and_then(Value::as_bool) != Some(false),
                ),
            );
        }
    }
    let mut deps_by_offering: HashMap<&str, Vec<&Map<String, Value>>> = HashMap::new();
    for dep in deployments.iter().filter_map(Value::as_object) {
        deps_by_offering
            .entry(str_field(dep, "offering_id"))
            .or_default()
            .push(dep);
    }
    for deps in deps_by_offering.values_mut() {
        deps.sort_by_key(|dep| dep.get("priority").and_then(Value::as_i64).unwrap_or(100));
    }
    let requested_bare = requested_model.map(|r| r.rsplit('/').next().unwrap_or(r));
    for offering in offerings.iter().filter_map(Value::as_object) {
        if offering.get("enabled").and_then(Value::as_bool) == Some(false) {
            continue;
        }
        let Some(model) = offering.get("model").and_then(Value::as_object) else {
            continue;
        };
        let model_id = str_field(model, "model_id");
        if model_id.is_empty() {
            continue;
        }
        let creator_id = str_field(model, "creator_id");
        let cap_matches = (capability == "chat" && is_chat_compatible_entry(offering))
            || offering
                .get("capabilities")
                .and_then(Value::as_array)
                .is_some_and(|arr| {
                    arr.iter().any(|c| {
                        c.as_str()
                            .is_some_and(|s| s.eq_ignore_ascii_case(capability))
                    })
                })
            || str_field(offering, "kind").eq_ignore_ascii_case(capability);
        if !cap_matches {
            continue;
        }
        let access_id = str_field(offering, "provider_access_id");
        let (provider_id, access_enabled) = access_provider
            .get(access_id)
            .copied()
            .unwrap_or(("", true));
        if access_id.is_empty() && provider_id.is_empty() {
            continue;
        }
        if !access_enabled {
            continue;
        }
        if let Some(pref) = preferred_provider {
            let pref_matches = pref.eq_ignore_ascii_case(provider_id)
                || pref.eq_ignore_ascii_case(creator_id)
                || pref.eq_ignore_ascii_case(access_id);
            if !pref_matches {
                continue;
            }
        }
        let offering_id = str_field(offering, "offering_id");
        let Some(deps) = deps_by_offering.get(offering_id) else {
            continue;
        };
        for dep in deps {
            if dep.get("enabled").and_then(Value::as_bool) == Some(false) {
                continue;
            }
            let wire_model = str_field(dep, "wire_model_id");
            if wire_model.is_empty() {
                continue;
            }
            if let Some(want) = requested_model {
                let bare = requested_bare.unwrap_or(want);
                let matches_model = want.eq_ignore_ascii_case(model_id)
                    || want.eq_ignore_ascii_case(wire_model)
                    || want.eq_ignore_ascii_case(offering_id)
                    || bare.eq_ignore_ascii_case(model_id)
                    || bare.eq_ignore_ascii_case(wire_model);
                if !matches_model {
                    continue;
                }
            }
            return Some((
                model_id.to_owned(),
                wire_model.to_owned(),
                provider_id.to_owned(),
                str_field(dep, "connection_id").to_owned(),
                access_id.to_owned(),
            ));
        }
    }
    None
}

#[cfg(test)]
mod v2_flat_target_tests {
    use super::*;
    use serde_json::json;

    fn v2_offering() -> Value {
        json!([{
            "offering_id": "off-kling-40",
            "provider_access_id": "access-klingai",
            "enabled": true,
            "capabilities": ["video_gen"],
            "model": {"creator_id": "kuaishou", "model_id": "kling-4.0"},
        }])
    }

    fn v2_deployments() -> Value {
        json!([{
            "deployment_id": "dep-kling-40",
            "offering_id": "off-kling-40",
            "connection_id": "conn-klingai",
            "wire_model_id": "kling-4.0",
            "priority": 100,
        }])
    }

    fn v2_accesses() -> Value {
        json!([{
            "provider_access_id": "access-klingai",
            "provider_id": "klingai",
            "enabled": true,
        }])
    }

    fn matched(
        requested: Option<&str>,
        preferred: Option<&str>,
    ) -> Option<(String, String, String, String, String)> {
        let offerings = v2_offering();
        let deployments = v2_deployments();
        let accesses = v2_accesses();
        match_v2_flat_target(
            offerings.as_array().unwrap(),
            deployments.as_array().unwrap(),
            accesses.as_array().unwrap(),
            requested,
            preferred,
            "video_gen",
        )
    }

    #[test]
    fn v2_join_matches_official_model_and_creator() {
        assert_eq!(
            matched(Some("kling-4.0"), Some("kuaishou")),
            Some((
                "kling-4.0".to_owned(),
                "kling-4.0".to_owned(),
                "klingai".to_owned(),
                "conn-klingai".to_owned(),
                "access-klingai".to_owned(),
            ))
        );
    }

    #[test]
    fn v2_join_matches_namespaced_wire_and_provider_key() {
        let got = matched(Some("klingai/kling-4.0"), Some("klingai")).unwrap();
        assert_eq!(got.1, "kling-4.0");
        assert_eq!(got.2, "klingai");
    }

    #[test]
    fn v2_join_rejects_wrong_creator_and_unknown_model() {
        assert_eq!(matched(Some("kling-4.0"), Some("bytedance")), None);
        assert_eq!(matched(Some("no-such-model"), None), None);
        assert_eq!(matched(None, Some("bytedance")), None);
    }

    #[test]
    fn v2_join_chat_capability_never_matches_image_or_video_gen() {
        let offerings = json!([
            {
                "offering_id": "off-img",
                "provider_access_id": "access-klingai",
                "enabled": true,
                "capabilities": ["image_gen"],
                "model": {"creator_id": "google", "model_id": "gemini-3.1-flash-lite-image"},
            },
            {
                "offering_id": "off-vid",
                "provider_access_id": "access-klingai",
                "enabled": true,
                "capabilities": ["video_gen"],
                "model": {"creator_id": "kuaishou", "model_id": "kling-4.0"},
            }
        ]);
        let deployments = json!([
            {
                "deployment_id": "dep-img",
                "offering_id": "off-img",
                "connection_id": "conn-klingai",
                "wire_model_id": "gemini-3.1-flash-lite-image",
                "priority": 1,
            },
            {
                "deployment_id": "dep-vid",
                "offering_id": "off-vid",
                "connection_id": "conn-klingai",
                "wire_model_id": "kling-4.0",
                "priority": 2,
            }
        ]);
        let accesses = v2_accesses();
        assert_eq!(
            match_v2_flat_target(
                offerings.as_array().unwrap(),
                deployments.as_array().unwrap(),
                accesses.as_array().unwrap(),
                None,
                None,
                "chat",
            ),
            None
        );
    }

    #[test]
    fn v2_join_skips_pending_identity_offerings() {
        let offerings = json!([{
            "offering_id": "off-pending",
            "provider_access_id": "access-klingai",
            "enabled": true,
            "capabilities": ["video_gen"],
            "pending_model_id": "kling-99",
        }]);
        let deployments = json!([{
            "deployment_id": "dep-pending",
            "offering_id": "off-pending",
            "connection_id": "conn-klingai",
            "wire_model_id": "kling-99",
        }]);
        let accesses = v2_accesses();
        assert_eq!(
            match_v2_flat_target(
                offerings.as_array().unwrap(),
                deployments.as_array().unwrap(),
                accesses.as_array().unwrap(),
                Some("kling-99"),
                None,
                "video_gen",
            ),
            None
        );
    }
}
