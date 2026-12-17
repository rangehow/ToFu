#![forbid(unsafe_code)]
//! Shared synchronous HTTP/1.1 + HTTPS transport under `tofu-core-utils::network_auth`.
//!
//! Built directly on the workspace-pinned `rustls` (`ring` crypto provider) +
//! `webpki-roots` (`1.x`) stack and `ProxyEnvironment` (`route_specs.rs`),
//! eliminating the duplicate `ureq` + `webpki-roots@0.26` stack for synchronous
//! callers (`tofu update` and future sync engine helpers) while honoring
//! loopback isolation, `NO_PROXY`, `PROXY_BYPASS_DOMAINS`, HTTP/HTTPS proxy
//! forwarding (`CONNECT` tunneling with Basic auth), redirects with cross-origin
//! credential stripping, `Transfer-Encoding: chunked` streaming, `Range`/`206`
//! resume, and `gzip` decompression.

use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64_STD, Engine};
use flate2::read::GzDecoder;
use percent_encoding::percent_decode_str;
use rustls::pki_types::ServerName;
use url::Url;

use super::route_specs::ProxyEnvironment;

/// RFC 9110 redirect loop liveness bound (prevents infinite 3xx cycles).
pub const DEFAULT_MAX_REDIRECTS: usize = 10;

/// Protocol header block ceiling for one HTTP/1.1 response or proxy CONNECT reply.
pub const MAX_HEADER_BYTES: usize = 64 * 1024;

/// Read one LF-terminated HTTP/1.1 line into `out` (appending, like
/// [`BufRead::read_line`]), returning the number of bytes appended or `Ok(0)`
/// on immediate EOF.
///
/// Retries on [`io::ErrorKind::Interrupted`], validates UTF-8 once after
/// collecting the complete line (so multi-byte UTF-8 sequences split across
/// buffer refills succeed), leaves `out` unmodified on error, and never buffers
/// or consumes more than `max_bytes` bytes. Returns [`io::ErrorKind::InvalidData`]
/// when the stream contains more than `max_bytes` bytes without `b'\n'` or
/// invalid UTF-8.
pub fn read_http_line_bounded<R: BufRead + ?Sized>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut raw = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            break;
        }
        let remaining = max_bytes.saturating_sub(raw.len());
        if remaining == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP line exceeds maximum length",
            ));
        }
        let scan_len = available.len().min(remaining);
        let (take, found_nl) = match available[..scan_len].iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None if available.len() > remaining => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP line exceeds maximum length",
                ));
            }
            None => (scan_len, false),
        };
        raw.extend_from_slice(&available[..take]);
        reader.consume(take);
        if found_nl {
            break;
        }
    }
    if raw.is_empty() {
        return Ok(0);
    }
    let text =
        String::from_utf8(raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let len = text.len();
    out.push_str(&text);
    Ok(len)
}

/// Validate and merge an HTTP/1.1 `Content-Length` header value per RFC 9112 §6.3.
///
/// Accepts a single ASCII decimal integer or comma-separated identical decimal
/// integers (e.g. `5, 5` from combined duplicate headers), and rejects empty,
/// non-digit (including signed `+5`), overflowing, or conflicting values with
/// [`io::ErrorKind::InvalidData`].
pub fn merge_content_length_header(current: &mut Option<u64>, raw: &str) -> io::Result<()> {
    for part in raw.split(',') {
        let trimmed = part.trim();
        let is_digits = !trimmed.is_empty() && trimmed.bytes().all(|b| b.is_ascii_digit());
        let parsed = if is_digits {
            trimmed.parse::<u64>().ok()
        } else {
            None
        }
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid Content-Length header: {raw}"),
            )
        })?;
        if let Some(prev) = *current {
            if prev != parsed {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "conflicting Content-Length headers",
                ));
            }
        }
        *current = Some(parsed);
    }
    Ok(())
}

/// Maximum error response body bytes captured into [`SyncHttpError::Status`].
pub const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

trait ReadWrite: Read + Write + Send {}
impl<T: Read + Write + Send> ReadWrite for T {}

/// Typed errors returned by [`SyncHttpClient`].
#[derive(Debug)]
pub enum SyncHttpError {
    InvalidUrl(String),
    InvalidHeader(String),
    UnsupportedProxy(String),
    Transport(String),
    Protocol(String),
    TooManyRedirects {
        max: usize,
        last_url: String,
    },
    PayloadTooLarge {
        url: String,
        limit: usize,
    },
    Status {
        status: u16,
        url: String,
        body: String,
    },
    Io(io::Error),
}

impl SyncHttpError {
    pub fn status_code(&self) -> Option<u16> {
        match self {
            Self::Status { status, .. } => Some(*status),
            _ => None,
        }
    }
}

impl fmt::Display for SyncHttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidUrl(msg) => write!(f, "invalid URL: {msg}"),
            Self::InvalidHeader(msg) => write!(f, "invalid HTTP header: {msg}"),
            Self::UnsupportedProxy(msg) => write!(f, "unsupported proxy: {msg}"),
            Self::Transport(msg) => write!(f, "transport error: {msg}"),
            Self::Protocol(msg) => write!(f, "HTTP protocol error: {msg}"),
            Self::TooManyRedirects { max, last_url } => {
                write!(f, "exceeded {max} redirects (last URL: {last_url})")
            }
            Self::PayloadTooLarge { url, limit } => {
                write!(f, "{url} exceeded {limit}-byte limit")
            }
            Self::Status { status, url, body } => {
                let snippet = body.trim();
                if snippet.is_empty() {
                    write!(f, "HTTP {status} from {url}")
                } else {
                    write!(f, "HTTP {status} from {url}: {snippet}")
                }
            }
            Self::Io(err) => write!(f, "I/O error: {err}"),
        }
    }
}

impl std::error::Error for SyncHttpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for SyncHttpError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Clone)]
enum ProxyPolicy {
    Env(ProxyEnvironment),
    Direct,
    Explicit(Url),
}

/// Reusable synchronous HTTP/1.1 + HTTPS client backed by workspace-pinned
/// `rustls` (`ring` + `webpki-roots` 1.x) and [`ProxyEnvironment`].
#[derive(Clone)]
pub struct SyncHttpClient {
    connect_timeout: Option<Duration>,
    read_timeout: Option<Duration>,
    write_timeout: Option<Duration>,
    user_agent: String,
    max_redirects: usize,
    proxy_policy: ProxyPolicy,
}

impl Default for SyncHttpClient {
    fn default() -> Self {
        Self::new()
    }
}

impl SyncHttpClient {
    pub fn new() -> Self {
        Self {
            connect_timeout: None,
            read_timeout: None,
            write_timeout: None,
            user_agent: format!("tofu/{}", crate::VERSION),
            max_redirects: DEFAULT_MAX_REDIRECTS,
            proxy_policy: ProxyPolicy::Env(ProxyEnvironment::capture()),
        }
    }

    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self
    }

    pub fn read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = Some(timeout);
        self
    }

    pub fn write_timeout(mut self, timeout: Duration) -> Self {
        self.write_timeout = Some(timeout);
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = Some(timeout);
        self.read_timeout = Some(timeout);
        self.write_timeout = Some(timeout);
        self
    }

    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.user_agent = user_agent.into();
        self
    }

    pub fn max_redirects(mut self, max_redirects: usize) -> Self {
        self.max_redirects = max_redirects;
        self
    }

    pub fn proxy_env(mut self, env: ProxyEnvironment) -> Self {
        self.proxy_policy = ProxyPolicy::Env(env);
        self
    }

    pub fn direct_only(mut self) -> Self {
        self.proxy_policy = ProxyPolicy::Direct;
        self
    }

    pub fn explicit_proxy(mut self, proxy_url: Url) -> Self {
        self.proxy_policy = ProxyPolicy::Explicit(proxy_url);
        self
    }

    pub fn get<'a>(&'a self, url: &'a str) -> SyncHttpRequest<'a> {
        self.request("GET", url)
    }

    pub fn post<'a>(&'a self, url: &'a str) -> SyncHttpRequest<'a> {
        self.request("POST", url)
    }

    pub fn request<'a>(&'a self, method: &'a str, url: &'a str) -> SyncHttpRequest<'a> {
        SyncHttpRequest {
            client: self,
            method: method.to_owned(),
            url: url.to_owned(),
            headers: Vec::new(),
        }
    }
}

/// Builder for a single synchronous HTTP request.
pub struct SyncHttpRequest<'a> {
    client: &'a SyncHttpClient,
    method: String,
    url: String,
    headers: Vec<(String, String)>,
}

impl<'a> SyncHttpRequest<'a> {
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Execute the request with no body, returning `Err(SyncHttpError::Status)`
    /// for HTTP status codes `>= 400`.
    pub fn call(self) -> Result<SyncHttpResponse, SyncHttpError> {
        self.send_checked(None)
    }

    /// Execute the request with no body, returning `Ok(response)` even on 4xx/5xx.
    pub fn call_raw(self) -> Result<SyncHttpResponse, SyncHttpError> {
        self.send_raw(None)
    }

    /// Execute the request with a UTF-8 body, returning `Err(SyncHttpError::Status)`
    /// for HTTP status codes `>= 400`.
    pub fn send_string(self, body: &str) -> Result<SyncHttpResponse, SyncHttpError> {
        self.send_checked(Some(body.as_bytes()))
    }

    /// Execute the request with raw body bytes, returning `Err(SyncHttpError::Status)`
    /// for HTTP status codes `>= 400`.
    pub fn send_bytes(self, body: &[u8]) -> Result<SyncHttpResponse, SyncHttpError> {
        self.send_checked(Some(body))
    }

    /// Execute the request with raw body bytes, returning `Ok(response)` even on 4xx/5xx.
    pub fn send_bytes_raw(self, body: &[u8]) -> Result<SyncHttpResponse, SyncHttpError> {
        self.send_raw(Some(body))
    }

    fn send_checked(self, body: Option<&[u8]>) -> Result<SyncHttpResponse, SyncHttpError> {
        let resp = self.send_raw(body)?;
        let status = resp.status();
        if status >= 400 {
            let url = resp.final_url().to_owned();
            let err_body = read_error_snippet(resp.into_reader());
            return Err(SyncHttpError::Status {
                status,
                url,
                body: err_body,
            });
        }
        Ok(resp)
    }

    fn send_raw(self, initial_body: Option<&[u8]>) -> Result<SyncHttpResponse, SyncHttpError> {
        for (name, value) in &self.headers {
            validate_header_pair(name, value)?;
        }
        if self.client.user_agent.contains(['\r', '\n']) {
            return Err(SyncHttpError::InvalidHeader(
                "User-Agent contains CR/LF".into(),
            ));
        }
        if self.method.is_empty()
            || !self
                .method
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'!'))
        {
            return Err(SyncHttpError::InvalidHeader(format!(
                "invalid HTTP method {:?}",
                self.method
            )));
        }

        let mut current_url = parse_http_url(&self.url)?;
        let mut current_method = self.method;
        let mut current_headers = self.headers;
        let mut current_body = initial_body;

        for hop in 0..=self.client.max_redirects {
            let response = execute_single_hop(
                self.client,
                &current_method,
                &current_url,
                &current_headers,
                current_body,
            )?;

            if is_redirect_status(response.status) {
                let Some(location) = response.header("location").map(str::to_owned) else {
                    return Ok(response);
                };
                if hop == self.client.max_redirects {
                    return Err(SyncHttpError::TooManyRedirects {
                        max: self.client.max_redirects,
                        last_url: current_url.to_string(),
                    });
                }
                let next_url = current_url.join(location.trim()).map_err(|err| {
                    SyncHttpError::Protocol(format!(
                        "invalid redirect Location {location:?}: {err}"
                    ))
                })?;
                if !matches!(next_url.scheme(), "http" | "https") {
                    return Err(SyncHttpError::Protocol(format!(
                        "refusing redirect to non-HTTP(S) scheme {:?}",
                        next_url.scheme()
                    )));
                }
                if !same_origin(&current_url, &next_url) {
                    current_headers.retain(|(name, _)| {
                        !name.eq_ignore_ascii_case("authorization")
                            && !name.eq_ignore_ascii_case("cookie")
                    });
                }
                match response.status {
                    303 if !current_method.eq_ignore_ascii_case("GET")
                        && !current_method.eq_ignore_ascii_case("HEAD") =>
                    {
                        current_method = "GET".to_owned();
                        current_body = None;
                        strip_body_headers(&mut current_headers);
                    }
                    301 | 302 if current_method.eq_ignore_ascii_case("POST") => {
                        current_method = "GET".to_owned();
                        current_body = None;
                        strip_body_headers(&mut current_headers);
                    }
                    _ => {}
                }
                drop(response);
                current_url = next_url;
                continue;
            }
            return Ok(response);
        }

        Err(SyncHttpError::TooManyRedirects {
            max: self.client.max_redirects,
            last_url: current_url.to_string(),
        })
    }
}

/// Streaming HTTP/1.1 response returned by [`SyncHttpRequest`].
pub struct SyncHttpResponse {
    status: u16,
    final_url: String,
    headers: HashMap<String, String>,
    reader: Box<dyn Read + Send>,
}

impl SyncHttpResponse {
    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn final_url(&self) -> &str {
        &self.final_url
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn content_type(&self) -> &str {
        self.header("content-type").unwrap_or("")
    }

    pub fn into_reader(self) -> Box<dyn Read + Send> {
        self.reader
    }

    pub fn into_bytes_bounded(self, max_bytes: usize) -> Result<Vec<u8>, SyncHttpError> {
        let url = self.final_url.clone();
        let mut reader = self.reader.take((max_bytes as u64).saturating_add(1));
        let mut out = Vec::new();
        reader.read_to_end(&mut out)?;
        if out.len() > max_bytes {
            return Err(SyncHttpError::PayloadTooLarge {
                url,
                limit: max_bytes,
            });
        }
        Ok(out)
    }

    pub fn into_string_bounded(self, max_bytes: usize) -> Result<String, SyncHttpError> {
        let bytes = self.into_bytes_bounded(max_bytes)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }
}

fn shared_tls_config() -> Result<Arc<rustls::ClientConfig>, SyncHttpError> {
    static CONFIG: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
    let result = CONFIG.get_or_init(|| {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| format!("rustls protocol configuration failed: {err}"))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Arc::new(config))
    });
    match result {
        Ok(cfg) => Ok(Arc::clone(cfg)),
        Err(msg) => Err(SyncHttpError::Transport(msg.clone())),
    }
}

fn parse_http_url(raw: &str) -> Result<Url, SyncHttpError> {
    let url = Url::parse(raw.trim()).map_err(|err| SyncHttpError::InvalidUrl(err.to_string()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(SyncHttpError::InvalidUrl(format!(
            "unsupported URL scheme {:?}",
            url.scheme()
        )));
    }
    if url.host_str().is_none() {
        return Err(SyncHttpError::InvalidUrl("URL missing host".into()));
    }
    Ok(url)
}

fn validate_header_pair(name: &str, value: &str) -> Result<(), SyncHttpError> {
    if name.is_empty()
        || name.contains(['\r', '\n', ':'])
        || !name.bytes().all(|b| {
            b.is_ascii_graphic()
                && !matches!(
                    b,
                    b'(' | b')'
                        | b'<'
                        | b'>'
                        | b'@'
                        | b','
                        | b';'
                        | b'\\'
                        | b'"'
                        | b'/'
                        | b'['
                        | b']'
                        | b'?'
                        | b'='
                        | b'{'
                        | b'}'
                )
        })
    {
        return Err(SyncHttpError::InvalidHeader(format!(
            "invalid header name {name:?}"
        )));
    }
    if value.contains(['\r', '\n']) {
        return Err(SyncHttpError::InvalidHeader(format!(
            "header {name:?} value contains CR/LF"
        )));
    }
    Ok(())
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

fn same_origin(a: &Url, b: &Url) -> bool {
    a.scheme() == b.scheme()
        && a.host_str().map(str::to_ascii_lowercase) == b.host_str().map(str::to_ascii_lowercase)
        && a.port_or_known_default() == b.port_or_known_default()
}

fn strip_body_headers(headers: &mut Vec<(String, String)>) {
    headers.retain(|(name, _)| {
        !name.eq_ignore_ascii_case("content-type")
            && !name.eq_ignore_ascii_case("content-length")
            && !name.eq_ignore_ascii_case("transfer-encoding")
    });
}

fn format_host_header(host: &str, port: u16, scheme: &str) -> String {
    let bare = host.trim_matches(['[', ']']);
    let authority = if bare.contains(':') {
        format!("[{bare}]")
    } else {
        bare.to_owned()
    };
    let default_port = if scheme == "https" { 443 } else { 80 };
    if port == default_port {
        authority
    } else {
        format!("{authority}:{port}")
    }
}

fn format_authority_with_port(host: &str, port: u16) -> String {
    let bare = host.trim_matches(['[', ']']);
    if bare.contains(':') {
        format!("[{bare}]:{port}")
    } else {
        format!("{bare}:{port}")
    }
}

fn proxy_basic_auth_header(proxy: &Url) -> Option<String> {
    let user = proxy.username();
    let pass = proxy.password();
    if user.is_empty() && pass.is_none() {
        return None;
    }
    let decoded_user = percent_decode_str(user).decode_utf8_lossy();
    let decoded_pass = pass
        .map(|p| percent_decode_str(p).decode_utf8_lossy())
        .unwrap_or_default();
    let token = BASE64_STD.encode(format!("{decoded_user}:{decoded_pass}").as_bytes());
    Some(format!("Basic {token}"))
}

fn connect_tcp(
    host: &str,
    port: u16,
    connect_timeout: Option<Duration>,
) -> Result<TcpStream, SyncHttpError> {
    let bare = host.trim_matches(['[', ']']);
    let addrs: Vec<SocketAddr> = (bare, port)
        .to_socket_addrs()
        .map_err(|err| SyncHttpError::Transport(format!("DNS resolve {bare}:{port}: {err}")))?
        .collect();
    if addrs.is_empty() {
        return Err(SyncHttpError::Transport(format!(
            "DNS resolve {bare}:{port}: no addresses"
        )));
    }
    let mut last_err = None;
    for addr in addrs {
        let attempt = match connect_timeout {
            Some(timeout) => TcpStream::connect_timeout(&addr, timeout),
            None => TcpStream::connect(addr),
        };
        match attempt {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => last_err = Some(format!("{addr}: {err}")),
        }
    }
    Err(SyncHttpError::Transport(last_err.unwrap_or_else(|| {
        format!("unable to connect to {bare}:{port}")
    })))
}

fn apply_timeouts(stream: &TcpStream, client: &SyncHttpClient) -> Result<(), SyncHttpError> {
    if let Some(read_timeout) = client.read_timeout {
        stream.set_read_timeout(Some(read_timeout))?;
    }
    if let Some(write_timeout) = client.write_timeout {
        stream.set_write_timeout(Some(write_timeout))?;
    }
    Ok(())
}

fn resolve_proxy_for_url(
    policy: &ProxyPolicy,
    destination: &Url,
) -> Result<Option<Url>, SyncHttpError> {
    match policy {
        ProxyPolicy::Direct => Ok(None),
        ProxyPolicy::Explicit(url) => Ok(Some(url.clone())),
        ProxyPolicy::Env(env) => env
            .resolve_proxy(destination)
            .map_err(|err| SyncHttpError::UnsupportedProxy(format!("{err:?}"))),
    }
}

fn establish_http_connect_tunnel(
    mut stream: TcpStream,
    proxy: &Url,
    target_host: &str,
    target_port: u16,
) -> Result<TcpStream, SyncHttpError> {
    let authority = format_authority_with_port(target_host, target_port);
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy_basic_auth_header(proxy) {
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes())?;
    stream.flush()?;

    // Read the CONNECT response headers one byte at a time so zero TLS handshake
    // bytes following `\r\n\r\n` are over-read into a buffer.
    let mut head = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte)?;
        if n == 0 {
            return Err(SyncHttpError::Transport(
                "proxy closed connection during CONNECT handshake".into(),
            ));
        }
        head.push(byte[0]);
        if head.len() > MAX_HEADER_BYTES {
            return Err(SyncHttpError::Protocol(
                "proxy CONNECT header exceeded limit".into(),
            ));
        }
    }
    let head_str = String::from_utf8_lossy(&head);
    let status: u16 = head_str
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| SyncHttpError::Protocol("malformed proxy CONNECT status line".into()))?;
    if !(200..300).contains(&status) {
        return Err(SyncHttpError::Transport(format!(
            "proxy CONNECT {authority} rejected with HTTP {status}"
        )));
    }
    Ok(stream)
}

fn wrap_tls(stream: TcpStream, host: &str) -> Result<Box<dyn ReadWrite>, SyncHttpError> {
    let bare = host.trim_matches(['[', ']']).to_owned();
    let server_name = ServerName::try_from(bare.clone())
        .map_err(|err| SyncHttpError::InvalidUrl(format!("invalid TLS host {bare:?}: {err}")))?;
    let conn = rustls::ClientConnection::new(shared_tls_config()?, server_name)
        .map_err(|err| SyncHttpError::Transport(format!("TLS init failed: {err}")))?;
    Ok(Box::new(rustls::StreamOwned::new(conn, stream)))
}

fn execute_single_hop(
    client: &SyncHttpClient,
    method: &str,
    url: &Url,
    headers: &[(String, String)],
    body: Option<&[u8]>,
) -> Result<SyncHttpResponse, SyncHttpError> {
    let scheme = url.scheme();
    let target_host = url
        .host_str()
        .ok_or_else(|| SyncHttpError::InvalidUrl("URL missing host".into()))?;
    let target_port = url
        .port_or_known_default()
        .ok_or_else(|| SyncHttpError::InvalidUrl("URL missing port".into()))?;

    let proxy = resolve_proxy_for_url(&client.proxy_policy, url)?;
    let mut use_absolute_request_uri = false;
    let mut proxy_auth_for_http: Option<String> = None;

    let mut io_stream: Box<dyn ReadWrite> = match proxy {
        Some(ref proxy_url) => {
            if !matches!(proxy_url.scheme(), "http" | "https") {
                return Err(SyncHttpError::UnsupportedProxy(format!(
                    "proxy scheme {:?} is not supported by sync_http (use http:// proxy)",
                    proxy_url.scheme()
                )));
            }
            let proxy_host = proxy_url
                .host_str()
                .ok_or_else(|| SyncHttpError::UnsupportedProxy("proxy missing host".into()))?;
            let proxy_port = proxy_url
                .port_or_known_default()
                .ok_or_else(|| SyncHttpError::UnsupportedProxy("proxy missing port".into()))?;
            let tcp = connect_tcp(proxy_host, proxy_port, client.connect_timeout)?;
            apply_timeouts(&tcp, client)?;
            if scheme == "https" {
                let tunneled =
                    establish_http_connect_tunnel(tcp, proxy_url, target_host, target_port)?;
                wrap_tls(tunneled, target_host)?
            } else {
                use_absolute_request_uri = true;
                proxy_auth_for_http = proxy_basic_auth_header(proxy_url);
                Box::new(tcp)
            }
        }
        None => {
            let tcp = connect_tcp(target_host, target_port, client.connect_timeout)?;
            apply_timeouts(&tcp, client)?;
            if scheme == "https" {
                wrap_tls(tcp, target_host)?
            } else {
                Box::new(tcp)
            }
        }
    };

    let request_target = if use_absolute_request_uri {
        let mut req_url = url.clone();
        req_url.set_fragment(None);
        req_url.to_string()
    } else {
        match url.query() {
            Some(q) => format!("{}?{q}", url.path()),
            None => url.path().to_owned(),
        }
    };

    let has_header = |needle: &str| {
        headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case(needle))
    };
    let has_range = has_header("range");

    let host_header = format_host_header(target_host, target_port, scheme);
    let mut request_head = format!("{method} {request_target} HTTP/1.1\r\nHost: {host_header}\r\n");
    if !has_header("user-agent") {
        request_head.push_str(&format!("User-Agent: {}\r\n", client.user_agent));
    }
    if !has_header("accept") {
        request_head.push_str("Accept: */*\r\n");
    }
    if !has_header("accept-encoding") {
        if has_range {
            request_head.push_str("Accept-Encoding: identity\r\n");
        } else {
            request_head.push_str("Accept-Encoding: gzip, identity\r\n");
        }
    }
    if !has_header("connection") {
        request_head.push_str("Connection: close\r\n");
    }
    if let Some(ref auth) = proxy_auth_for_http {
        request_head.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    if let Some(payload) = body {
        request_head.push_str(&format!("Content-Length: {}\r\n", payload.len()));
    }
    for (name, value) in headers {
        if name.eq_ignore_ascii_case("host") || name.eq_ignore_ascii_case("content-length") {
            continue;
        }
        request_head.push_str(&format!("{name}: {value}\r\n"));
    }
    request_head.push_str("\r\n");

    io_stream.write_all(request_head.as_bytes())?;
    if let Some(payload) = body {
        io_stream.write_all(payload)?;
    }
    io_stream.flush()?;

    let mut reader = BufReader::new(io_stream);
    let (status, resp_headers) = read_response_head(&mut reader)?;

    let body_reader = build_body_reader(
        reader,
        method,
        status,
        &resp_headers,
        scheme == "https",
        has_range,
    )?;

    Ok(SyncHttpResponse {
        status,
        final_url: url.to_string(),
        headers: resp_headers,
        reader: body_reader,
    })
}

fn read_header_line<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    remaining: &mut usize,
) -> Result<usize, SyncHttpError> {
    let n = read_http_line_bounded(reader, out, *remaining).map_err(|err| {
        if err.kind() == io::ErrorKind::InvalidData {
            SyncHttpError::Protocol(err.to_string())
        } else {
            SyncHttpError::Io(err)
        }
    })?;
    *remaining = remaining
        .checked_sub(n)
        .ok_or_else(|| SyncHttpError::Protocol("HTTP response headers exceeded 64 KiB".into()))?;
    Ok(n)
}

fn read_response_head<R: BufRead>(
    reader: &mut R,
) -> Result<(u16, HashMap<String, String>), SyncHttpError> {
    let mut remaining = MAX_HEADER_BYTES;
    let mut status_line = String::new();
    let mut line = String::new();
    loop {
        status_line.clear();
        let n = read_header_line(reader, &mut status_line, &mut remaining)?;
        if n == 0 {
            return Err(SyncHttpError::Protocol(
                "empty HTTP response (peer closed connection)".into(),
            ));
        }
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| {
                SyncHttpError::Protocol(format!(
                    "response missing HTTP status code: {:?}",
                    status_line.trim()
                ))
            })?;

        let mut headers: HashMap<String, String> = HashMap::new();
        let mut content_length: Option<u64> = None;
        loop {
            line.clear();
            let n = read_header_line(reader, &mut line, &mut remaining)?;
            if n == 0 || line == "\r\n" || line == "\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                let key = name.trim().to_ascii_lowercase();
                let val = value.trim().to_owned();
                if key == "content-length" {
                    merge_content_length_header(&mut content_length, &val)
                        .map_err(|err| SyncHttpError::Protocol(err.to_string()))?;
                }
                headers
                    .entry(key)
                    .and_modify(|existing| {
                        if !existing.is_empty() {
                            existing.push_str(", ");
                        }
                        existing.push_str(&val);
                    })
                    .or_insert(val);
            }
        }
        if status == 100 {
            continue;
        }
        return Ok((status, headers));
    }
}

fn build_body_reader(
    reader: BufReader<Box<dyn ReadWrite>>,
    method: &str,
    status: u16,
    headers: &HashMap<String, String>,
    is_tls: bool,
    requested_range: bool,
) -> Result<Box<dyn Read + Send>, SyncHttpError> {
    let mut content_length: Option<u64> = None;
    if let Some(val) = headers.get("content-length") {
        merge_content_length_header(&mut content_length, val)
            .map_err(|err| SyncHttpError::Protocol(err.to_string()))?;
    }
    if method.eq_ignore_ascii_case("HEAD") || matches!(status, 100..=199 | 204 | 304) {
        return Ok(Box::new(io::empty()));
    }

    let is_chunked = headers
        .get("transfer-encoding")
        .is_some_and(|val| val.to_ascii_lowercase().contains("chunked"));

    let framed: Box<dyn Read + Send> = if is_chunked {
        Box::new(ChunkedBodyReader::new(reader))
    } else if let Some(len) = content_length {
        Box::new(reader.take(len))
    } else if is_tls {
        Box::new(TlsEofTolerantReader::new(reader))
    } else {
        Box::new(reader)
    };

    let is_gzip = !requested_range
        && status != 206
        && headers
            .get("content-encoding")
            .is_some_and(|val| val.eq_ignore_ascii_case("gzip"));
    if is_gzip {
        Ok(Box::new(GzDecoder::new(framed)))
    } else {
        Ok(framed)
    }
}

fn read_error_snippet(reader: Box<dyn Read + Send>) -> String {
    let mut buf = Vec::new();
    let _ = reader
        .take(MAX_ERROR_BODY_BYTES as u64)
        .read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).into_owned()
}

/// Tolerates a TLS peer closing TCP after a close-delimited HTTP response
/// without sending a TLS `close_notify` alert (common on CDN/HTTP servers).
struct TlsEofTolerantReader<R> {
    inner: R,
    seen_bytes: bool,
}

impl<R> TlsEofTolerantReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            seen_bytes: false,
        }
    }
}

impl<R: Read> Read for TlsEofTolerantReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.read(buf) {
            Ok(n) => {
                if n > 0 {
                    self.seen_bytes = true;
                }
                Ok(n)
            }
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof && self.seen_bytes => Ok(0),
            Err(err) => Err(err),
        }
    }
}

/// Streaming RFC 9112 `Transfer-Encoding: chunked` body decoder with zero
/// whole-stream buffering.
struct ChunkedBodyReader<R: BufRead> {
    inner: R,
    remaining: usize,
    blank_bytes_remaining: usize,
    eof: bool,
}

impl<R: BufRead> ChunkedBodyReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            blank_bytes_remaining: MAX_HEADER_BYTES,
            eof: false,
        }
    }

    fn read_chunk_header(&mut self) -> io::Result<usize> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = read_http_line_bounded(&mut self.inner, &mut line, MAX_HEADER_BYTES)?;
            if n == 0 {
                self.eof = true;
                return Ok(0);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                self.blank_bytes_remaining =
                    self.blank_bytes_remaining.checked_sub(n).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "HTTP chunked body exceeded blank-line framing limit",
                        )
                    })?;
                continue;
            }
            let size_hex = trimmed.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid chunk size {size_hex:?}"),
                )
            })?;
            if size == 0 {
                // Consume optional trailers until the terminating empty line.
                let mut trailer_remaining = MAX_HEADER_BYTES;
                loop {
                    line.clear();
                    let t = read_http_line_bounded(&mut self.inner, &mut line, trailer_remaining)?;
                    if t == 0 {
                        break;
                    }
                    trailer_remaining = trailer_remaining.checked_sub(t).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "HTTP chunk trailers exceeded maximum length",
                        )
                    })?;
                    if line == "\r\n" || line == "\n" {
                        break;
                    }
                }
                self.eof = true;
            }
            return Ok(size);
        }
    }
}

impl<R: BufRead> Read for ChunkedBodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.eof {
            return Ok(0);
        }
        if self.remaining == 0 {
            let next = self.read_chunk_header()?;
            if next == 0 {
                return Ok(0);
            }
            self.remaining = next;
        }
        let to_read = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..to_read])?;
        if n == 0 {
            self.eof = true;
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated HTTP chunked body",
            ));
        }
        self.remaining -= n;
        if self.remaining == 0 {
            let mut crlf = [0u8; 2];
            let _ = self.inner.read_exact(&mut crlf);
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::net::TcpListener;
    use std::thread;

    fn spawn_once(reply: Vec<u8>) -> (u16, thread::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().expect("local_addr").port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req_buf = Vec::new();
            let mut chunk = [0u8; 1024];
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            while !req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                match stream.read(&mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req_buf.extend_from_slice(&chunk[..n]),
                }
            }
            // Read any declared Content-Length body too.
            let head_text = String::from_utf8_lossy(&req_buf).into_owned();
            if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let cl: usize = head_text
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.trim()
                            .eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let body_start = pos + 4;
                while req_buf.len() < body_start + cl {
                    match stream.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => req_buf.extend_from_slice(&chunk[..n]),
                    }
                }
            }
            stream.write_all(&reply).expect("write reply");
            stream.flush().expect("flush reply");
            String::from_utf8_lossy(&req_buf).into_owned()
        });
        (port, handle)
    }

    #[test]
    fn get_and_post_roundtrip_over_loopback() {
        let body = r#"{"ok":true,"n":7}"#;
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let (port, handle) = spawn_once(reply.into_bytes());
        let client = SyncHttpClient::new()
            .timeout(Duration::from_secs(5))
            .user_agent("tofu-test/1.0");
        let resp = client
            .post(&format!("http://127.0.0.1:{port}/v1/run"))
            .header("Authorization", "Bearer secret-token")
            .header("Content-Type", "application/json")
            .send_string(r#"{"prompt":"hi"}"#)
            .expect("POST succeeds");
        let raw_req = handle.join().expect("server thread");

        assert_eq!(resp.status(), 200);
        assert_eq!(resp.content_type(), "application/json");
        let text = resp.into_string_bounded(1024).expect("read body");
        assert_eq!(text, body);
        assert!(raw_req.starts_with("POST /v1/run HTTP/1.1\r\n"));
        assert!(raw_req.contains("Authorization: Bearer secret-token\r\n"));
        assert!(raw_req.contains("User-Agent: tofu-test/1.0\r\n"));
        assert!(raw_req.ends_with(r#"{"prompt":"hi"}"#));
    }

    #[test]
    fn chunked_streaming_and_payload_limit_are_enforced() {
        let reply = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Transfer-Encoding: chunked\r\n\r\n",
            "e\r\ndata: hello 1\n\r\n",
            "e\r\ndata: hello 2\n\r\n",
            "0\r\n\r\n"
        );
        let (port, handle) = spawn_once(reply.as_bytes().to_vec());
        let client = SyncHttpClient::new().direct_only();
        let resp = client
            .get(&format!("http://127.0.0.1:{port}/events"))
            .call()
            .expect("GET chunked");
        let mut lines = Vec::new();
        let mut br = BufReader::new(resp.into_reader());
        let mut line = String::new();
        while br.read_line(&mut line).expect("read_line") > 0 {
            lines.push(line.trim().to_owned());
            line.clear();
        }
        handle.join().expect("server");
        assert_eq!(lines, vec!["data: hello 1", "data: hello 2"]);

        let big_reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{}",
            "x".repeat(100)
        );
        let (port2, handle2) = spawn_once(big_reply.into_bytes());
        let err = client
            .get(&format!("http://127.0.0.1:{port2}/big"))
            .call()
            .expect("HTTP 200")
            .into_bytes_bounded(32)
            .expect_err("must reject > 32 bytes");
        handle2.join().expect("server2");
        assert!(matches!(
            err,
            SyncHttpError::PayloadTooLarge { limit: 32, .. }
        ));
    }

    #[test]
    fn redirects_track_final_url_and_strip_auth_cross_origin() {
        let final_reply = b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone".to_vec();
        let (port2, handle2) = spawn_once(final_reply);
        let redirect_reply = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port2}/final\r\nContent-Length: 0\r\n\r\n"
        );
        let (port1, handle1) = spawn_once(redirect_reply.into_bytes());

        let client = SyncHttpClient::new().direct_only();
        let resp = client
            .get(&format!("http://127.0.0.1:{port1}/start"))
            .header("Authorization", "Bearer top-secret")
            .call()
            .expect("redirect succeeds");
        let req1 = handle1.join().expect("hop1");
        let req2 = handle2.join().expect("hop2");

        assert!(req1.contains("Authorization: Bearer top-secret"));
        assert!(
            !req2.contains("Authorization:"),
            "auth leaked across origins: {req2}"
        );
        assert_eq!(resp.final_url(), format!("http://127.0.0.1:{port2}/final"));
        assert_eq!(resp.into_string_bounded(64).expect("body"), "done");
    }

    #[test]
    fn range_206_preserves_partial_bytes_without_gzip() {
        let reply = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 5\r\n\r\nworld".to_vec();
        let (port, handle) = spawn_once(reply);
        let client = SyncHttpClient::new().direct_only();
        let resp = client
            .get(&format!("http://127.0.0.1:{port}/artifact.tar.zst"))
            .header("Range", "bytes=6-")
            .call()
            .expect("206 response");
        let raw_req = handle.join().expect("server");
        assert!(raw_req.contains("Range: bytes=6-\r\n"));
        assert!(raw_req.contains("Accept-Encoding: identity\r\n"));
        assert_eq!(resp.status(), 206);
        assert_eq!(resp.into_bytes_bounded(64).expect("bytes"), b"world");
    }

    #[test]
    fn gzip_response_is_decompressed_transparently() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(b"compressed-payload").expect("write gz");
        let gz = enc.finish().expect("finish gz");
        let mut reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            gz.len()
        )
        .into_bytes();
        reply.extend_from_slice(&gz);

        let (port, handle) = spawn_once(reply);
        let client = SyncHttpClient::new().direct_only();
        let resp = client
            .get(&format!("http://127.0.0.1:{port}/manifest.json"))
            .call()
            .expect("GET gzip");
        handle.join().expect("server");
        assert_eq!(
            resp.into_string_bounded(1024).expect("decode gz"),
            "compressed-payload"
        );
    }

    #[test]
    fn status_errors_preserve_code_and_body_and_proxy_routes_external_http() {
        let err_reply = b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\nmissing".to_vec();
        let (port, handle) = spawn_once(err_reply);
        let client = SyncHttpClient::new().direct_only();
        let err = client
            .get(&format!("http://127.0.0.1:{port}/nope"))
            .call()
            .err()
            .expect("404 must fail checked call");
        handle.join().expect("server");
        assert_eq!(err.status_code(), Some(404));
        assert!(err.to_string().contains("missing"), "{err}");

        // Exercise HTTP proxy forwarding (absolute URI + Proxy-Authorization) via ProxyEnvironment.
        let proxy_reply = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok".to_vec();
        let (proxy_port, proxy_handle) = spawn_once(proxy_reply);
        let env = ProxyEnvironment::from_lookup(|k| match k {
            "HTTP_PROXY" => Some(format!("http://alice:pw@127.0.0.1:{proxy_port}")),
            "NO_PROXY" => Some("bypass.example".into()),
            _ => None,
        });
        let proxied_client = SyncHttpClient::new().proxy_env(env.clone());
        let resp = proxied_client
            .get("http://releases.example.com/latest/manifest.json")
            .call()
            .expect("proxied GET");
        let raw_proxy_req = proxy_handle.join().expect("proxy");
        assert!(
            raw_proxy_req
                .starts_with("GET http://releases.example.com/latest/manifest.json HTTP/1.1\r\n"),
            "{raw_proxy_req}"
        );
        assert!(
            raw_proxy_req.contains("Proxy-Authorization: Basic YWxpY2U6cHc=\r\n"),
            "{raw_proxy_req}"
        );
        assert_eq!(resp.into_string_bounded(16).expect("ok"), "ok");

        // Verify loopback and NO_PROXY bypass resolve directly to None.
        assert!(env
            .resolve_proxy(&Url::parse("http://127.0.0.1:15000/healthz").expect("url"))
            .expect("resolve")
            .is_none());
        assert!(env
            .resolve_proxy(&Url::parse("http://bypass.example/file").expect("url"))
            .expect("resolve")
            .is_none());
    }

    #[test]
    fn shared_tls_config_initializes_with_ring_and_webpki_roots() {
        let cfg = shared_tls_config().expect("rustls ClientConfig builds cleanly");
        assert!(Arc::strong_count(&cfg) >= 2);
    }

    struct InfiniteRepeatingReader {
        prefix: Vec<u8>,
        prefix_pos: usize,
        pattern: Vec<u8>,
        pattern_pos: usize,
        bytes_read: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl InfiniteRepeatingReader {
        fn new(
            prefix: &[u8],
            pattern: &[u8],
            bytes_read: Arc<std::sync::atomic::AtomicUsize>,
        ) -> Self {
            Self {
                prefix: prefix.to_vec(),
                prefix_pos: 0,
                pattern: pattern.to_vec(),
                pattern_pos: 0,
                bytes_read,
            }
        }
    }

    impl Read for InfiniteRepeatingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.prefix_pos < self.prefix.len() {
                let n = buf.len().min(self.prefix.len() - self.prefix_pos);
                buf[..n].copy_from_slice(&self.prefix[self.prefix_pos..self.prefix_pos + n]);
                self.prefix_pos += n;
                self.bytes_read
                    .fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                return Ok(n);
            }
            for slot in buf.iter_mut() {
                *slot = self.pattern[self.pattern_pos];
                self.pattern_pos = (self.pattern_pos + 1) % self.pattern.len();
            }
            self.bytes_read
                .fetch_add(buf.len(), std::sync::atomic::Ordering::Relaxed);
            Ok(buf.len())
        }
    }

    struct SliceReadWrite {
        data: Vec<u8>,
        pos: usize,
    }

    impl Read for SliceReadWrite {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Write for SliceReadWrite {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    enum ChunkStep {
        Bytes(&'static [u8]),
        Interrupted,
    }

    struct ChunkedBufReader {
        steps: Vec<ChunkStep>,
        index: usize,
        offset: usize,
        consumed: usize,
    }

    impl ChunkedBufReader {
        fn new(steps: Vec<ChunkStep>) -> Self {
            Self {
                steps,
                index: 0,
                offset: 0,
                consumed: 0,
            }
        }
    }

    impl Read for ChunkedBufReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = buf.len().min(avail.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl BufRead for ChunkedBufReader {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            while self.index < self.steps.len() {
                match self.steps[self.index] {
                    ChunkStep::Interrupted => {
                        self.index += 1;
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "retry"));
                    }
                    ChunkStep::Bytes(slice) if self.offset < slice.len() => {
                        return Ok(&slice[self.offset..]);
                    }
                    ChunkStep::Bytes(_) => {
                        self.index += 1;
                        self.offset = 0;
                    }
                }
            }
            Ok(&[])
        }

        fn consume(&mut self, amt: usize) {
            self.offset += amt;
            self.consumed += amt;
        }
    }

    #[test]
    fn read_http_line_bounded_enforces_limits_utf8_eof_and_interrupted() {
        // Exact max_bytes with '\n' succeeds and appends without touching trailing bytes.
        let mut out = String::from("pre:");
        let mut cursor = io::Cursor::new(&b"abcd\nrest"[..]);
        let n = read_http_line_bounded(&mut cursor, &mut out, 5).expect("exact limit");
        assert_eq!(n, 5);
        assert_eq!(out, "pre:abcd\n");
        assert_eq!(cursor.position(), 5);

        // Exact max_bytes without '\n' at EOF succeeds.
        out.clear();
        let mut eof_exact = io::Cursor::new(&b"abcde"[..]);
        assert_eq!(
            read_http_line_bounded(&mut eof_exact, &mut out, 5).expect("exact eof"),
            5
        );
        assert_eq!(out, "abcde");

        // Immediate EOF returns Ok(0), including when max_bytes == 0.
        out.clear();
        assert_eq!(
            read_http_line_bounded(&mut io::Cursor::new(&b""[..]), &mut out, 5).expect("eof"),
            0
        );
        assert_eq!(
            read_http_line_bounded(&mut io::Cursor::new(&b""[..]), &mut out, 0).expect("eof 0"),
            0
        );

        // max_bytes == 0 with non-empty stream fails immediately without consuming.
        let mut non_empty = io::Cursor::new(&b"a"[..]);
        let err = read_http_line_bounded(&mut non_empty, &mut out, 0).expect_err("limit 0");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(non_empty.position(), 0);

        // max_bytes + 1 (with or without '\n') fails without reading/consuming past max_bytes.
        for input in [&b"abcde\n"[..], &b"abcdef"[..]] {
            out = String::from("keep");
            let mut c = io::Cursor::new(input);
            let err = read_http_line_bounded(&mut c, &mut out, 5).expect_err("over limit");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(c.position() <= 5);
            assert_eq!(out, "keep");
        }
        let mut chunked_over = ChunkedBufReader::new(vec![
            ChunkStep::Bytes(b"abc"),
            ChunkStep::Bytes(b"de"),
            ChunkStep::Bytes(b"\n"),
        ]);
        let err = read_http_line_bounded(&mut chunked_over, &mut out, 5).expect_err("chunked over");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(chunked_over.consumed, 5);
        assert_eq!(out, "keep");

        // Interrupted reads retry transparently.
        out.clear();
        let mut interrupted = ChunkedBufReader::new(vec![
            ChunkStep::Interrupted,
            ChunkStep::Bytes(b"he"),
            ChunkStep::Interrupted,
            ChunkStep::Bytes(b"llo\n"),
        ]);
        assert_eq!(
            read_http_line_bounded(&mut interrupted, &mut out, 16).expect("retry"),
            6
        );
        assert_eq!(out, "hello\n");

        // Multi-byte UTF-8 split across BufRead chunks succeeds.
        out.clear();
        let mut utf8_split = ChunkedBufReader::new(vec![
            ChunkStep::Bytes(&[0xf0, 0x9f]),
            ChunkStep::Bytes(&[0x98]),
            ChunkStep::Bytes(&[0x80, b'\n']),
        ]);
        assert_eq!(
            read_http_line_bounded(&mut utf8_split, &mut out, 5).expect("split utf8"),
            5
        );
        assert_eq!(out, "\u{1f600}\n");

        // Invalid UTF-8 fails with InvalidData and leaves `out` untouched.
        out = String::from("stay");
        let err = read_http_line_bounded(&mut io::Cursor::new(&b"\xff\xfe\n"[..]), &mut out, 16)
            .expect_err("invalid utf8");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(out, "stay");
    }

    #[test]
    fn bounded_framing_rejects_unbounded_heads_100_flood_and_chunked_streams() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        // (a) Single newline-less oversized status line and header line.
        for prefix in [&b""[..], &b"HTTP/1.1 200 OK\r\nX-Big: "[..]] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = BufReader::new(InfiniteRepeatingReader::new(
                prefix,
                b"a",
                Arc::clone(&count),
            ));
            let err = read_response_head(&mut reader).expect_err("oversized line must fail");
            assert!(
                matches!(err, SyncHttpError::Protocol(_)),
                "expected Protocol error, got {err:?}"
            );
            assert!(
                count.load(Ordering::Relaxed) <= MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // (b) Infinite `100 Continue` flood exhausts cumulative MAX_HEADER_BYTES.
        let flood_count = Arc::new(AtomicUsize::new(0));
        let mut flood_reader = BufReader::new(InfiniteRepeatingReader::new(
            b"",
            b"HTTP/1.1 100 Continue\r\n\r\n",
            Arc::clone(&flood_count),
        ));
        let err = read_response_head(&mut flood_reader).expect_err("100 Continue flood must fail");
        assert!(
            matches!(err, SyncHttpError::Protocol(_)),
            "expected Protocol error, got {err:?}"
        );
        assert!(
            flood_count.load(Ordering::Relaxed) <= MAX_HEADER_BYTES + 8192,
            "read too many bytes: {}",
            flood_count.load(Ordering::Relaxed)
        );

        // (c) Oversized chunk-size line.
        let chunk_count = Arc::new(AtomicUsize::new(0));
        let mut chunk_reader = ChunkedBodyReader::new(BufReader::new(
            InfiniteRepeatingReader::new(b"5;", b"a", Arc::clone(&chunk_count)),
        ));
        let mut sink = [0u8; 16];
        let err = chunk_reader
            .read(&mut sink)
            .expect_err("oversized chunk size must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(chunk_count.load(Ordering::Relaxed) <= MAX_HEADER_BYTES + 8192);

        // (d) Infinite trailers, oversized single trailer, and infinite blank lines.
        for (prefix, pattern) in [
            (&b"0\r\n"[..], &b"X-Trailer: a\r\n"[..]),
            (&b"0\r\nX-Big: "[..], &b"a"[..]),
            (&b""[..], &b"\r\n"[..]),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = ChunkedBodyReader::new(BufReader::new(InfiniteRepeatingReader::new(
                prefix,
                pattern,
                Arc::clone(&count),
            )));
            let err = reader
                .read(&mut sink)
                .expect_err("unbounded trailer/blank stream must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                count.load(Ordering::Relaxed) <= prefix.len() + MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // Interleaved blank lines across multiple chunks share the cumulative budget.
        let mut interleaved = Vec::new();
        for _ in 0..2 {
            interleaved.extend_from_slice(b"1\r\na\r\n");
            for _ in 0..(MAX_HEADER_BYTES / 4) {
                interleaved.extend_from_slice(b"\r\n");
            }
        }
        interleaved.extend_from_slice(b"\r\n0\r\n\r\n");
        let mut interleaved_reader = ChunkedBodyReader::new(io::Cursor::new(interleaved));
        let mut out = Vec::new();
        let err = interleaved_reader
            .read_to_end(&mut out)
            .expect_err("cumulative blank lines must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(out, b"aa");
    }

    #[test]
    fn content_length_validation_and_legitimate_framing_in_sync_http() {
        // Conflicting / invalid Content-Length headers fail.
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: 10, 20\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 5, \r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\nContent-Length: 5\r\n\r\n",
        ] {
            let mut cursor = io::Cursor::new(raw.as_bytes());
            let res = read_response_head(&mut cursor);
            assert!(
                matches!(res, Err(SyncHttpError::Protocol(_))),
                "expected Protocol error for {raw:?}, got {res:?}"
            );
        }

        // build_body_reader itself also rejects invalid/conflicting Content-Length.
        for bad in ["10, 20", "abc", "", "+5"] {
            let mut hdrs = HashMap::new();
            hdrs.insert("content-length".into(), bad.into());
            let rw: Box<dyn ReadWrite> = Box::new(SliceReadWrite {
                data: Vec::new(),
                pos: 0,
            });
            let res = build_body_reader(BufReader::new(rw), "GET", 200, &hdrs, false, false);
            assert!(
                matches!(res, Err(SyncHttpError::Protocol(_))),
                "expected Protocol error from build_body_reader for {bad:?}"
            );
        }

        // build_body_reader accepts identical Content-Length: 5, 5 and reads exact 5 bytes.
        let mut ok_hdrs = HashMap::new();
        ok_hdrs.insert("content-length".into(), "5, 5".into());
        let rw: Box<dyn ReadWrite> = Box::new(SliceReadWrite {
            data: b"hello world".to_vec(),
            pos: 0,
        });
        let mut limited = build_body_reader(BufReader::new(rw), "GET", 200, &ok_hdrs, false, false)
            .expect("identical Content-Length succeeds");
        let mut text = String::new();
        limited.read_to_string(&mut text).expect("read body");
        assert_eq!(text, "hello");

        // Transfer-Encoding: chunked wins when paired with a valid Content-Length.
        let mut te_hdrs = HashMap::new();
        te_hdrs.insert("transfer-encoding".into(), "chunked".into());
        te_hdrs.insert("content-length".into(), "2".into());
        let rw: Box<dyn ReadWrite> = Box::new(SliceReadWrite {
            data: b"5\r\nhello\r\n0\r\n\r\n".to_vec(),
            pos: 0,
        });
        let mut te_reader =
            build_body_reader(BufReader::new(rw), "GET", 200, &te_hdrs, false, false)
                .expect("chunked + valid Content-Length");
        text.clear();
        te_reader
            .read_to_string(&mut text)
            .expect("read chunked body");
        assert_eq!(text, "hello");

        // Single 100 Continue + 200 OK with identical duplicate Content-Length succeeds.
        let ok_raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\nContent-Length: 5\r\n\r\n";
        let (status, headers) =
            read_response_head(&mut io::Cursor::new(&ok_raw[..])).expect("valid 100 + 200");
        assert_eq!(status, 200);
        assert_eq!(
            headers.get("content-length").map(String::as_str),
            Some("5, 5, 5")
        );

        // Exact MAX_HEADER_BYTES succeeds; MAX_HEADER_BYTES + 1 fails.
        let head_prefix = b"HTTP/1.1 200 OK\r\nX-Pad: ";
        let head_suffix = b"\r\n\r\n";
        let exact_pad = MAX_HEADER_BYTES - head_prefix.len() - head_suffix.len();
        let mut exact = Vec::with_capacity(MAX_HEADER_BYTES);
        exact.extend_from_slice(head_prefix);
        exact.resize(exact.len() + exact_pad, b'x');
        exact.extend_from_slice(head_suffix);
        assert_eq!(
            read_response_head(&mut io::Cursor::new(&exact))
                .expect("exact MAX_HEADER_BYTES succeeds")
                .0,
            200
        );
        exact.insert(head_prefix.len(), b'x');
        assert!(matches!(
            read_response_head(&mut io::Cursor::new(&exact)),
            Err(SyncHttpError::Protocol(_))
        ));

        // Chunked body with valid trailers succeeds.
        let mut chunked = ChunkedBodyReader::new(io::Cursor::new(
            &b"5;ext=1\r\nhello\r\n0\r\nX-Checksum: ok\r\n\r\n"[..],
        ));
        let mut body = String::new();
        chunked.read_to_string(&mut body).expect("chunked body");
        assert_eq!(body, "hello");
    }
}
