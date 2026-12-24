//! HTTP/1.1 framing, URL/proxy parsing, tunnels, ProviderNetworks, keep-alive pool, and CA roots.

use super::*;

// ── Incremental HTTP/1.1 streaming transport and provider ────────────────────

pub(in crate::engine) fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Deterministically classify an HTTP error as upstream quota exhaustion (monthly/daily
/// plan quota exhausted, billing hard limit, credit balance depleted) as opposed to a
/// short-lived burst rate limit.
///
/// Delegates to the single shared authority in `tofu_model_routing::health`.
pub fn is_quota_exhausted_http_error(status: u16, detail: &str) -> bool {
    tofu_model_routing::health::is_quota_exhausted_http_error(status, detail)
}

pub(in crate::engine) fn next_utc_midnight_ms(now_ms: u64) -> u64 {
    const DAY_MS: u64 = 86_400_000;
    ((now_ms / DAY_MS) + 1).saturating_mul(DAY_MS)
}

/// Parsed HTTP/1.1 response status and framing metadata.
#[derive(Debug, Clone, PartialEq)]
pub struct Http1ResponseHead {
    pub status: u16,
    pub chunked: bool,
    pub content_length: Option<u64>,
    pub retry_after_secs: Option<u64>,
    pub response_meta: UpstreamResponseMeta,
}

/// Read an HTTP/1.1 response status line and headers (skipping any `100 Continue`
/// interim header blocks) without buffering body bytes past the header boundary.
pub fn read_http1_head<R: BufRead>(reader: &mut R) -> io::Result<Http1ResponseHead> {
    read_http1_head_with_connection(reader).map(|(head, _)| head)
}

pub(in crate::engine) fn read_http1_head_with_connection<R: BufRead>(
    reader: &mut R,
) -> io::Result<(Http1ResponseHead, bool)> {
    let head = tofu_bytes_util::http1::read_http1_response_head(reader, MAX_HEADER_BYTES)?;
    let (retry_after_secs, response_meta) = parse_upstream_response_meta(
        head.headers
            .iter()
            .filter(|(name, _)| {
                name.eq_ignore_ascii_case("retry-after")
                    || name.as_bytes().get(..8).is_some_and(|prefix| {
                        prefix.eq_ignore_ascii_case(b"x-codex-")
                            || prefix.eq_ignore_ascii_case(b"x-rateli")
                            || prefix.eq_ignore_ascii_case(b"ratelimi")
                            || prefix.eq_ignore_ascii_case(b"anthropi")
                    })
            })
            .map(|(k, v)| (k.as_str(), v.as_str())),
        current_unix_ms(),
    );
    Ok((
        Http1ResponseHead {
            status: head.status,
            chunked: head.chunked,
            content_length: head.content_length,
            retry_after_secs,
            response_meta,
        },
        head.connection_close,
    ))
}

/// Incremental HTTP/1.1 body reader decoding `Transfer-Encoding: chunked`,
/// `Content-Length`, or close-delimited bodies without waiting for EOF.
pub struct Http1BodyReader<R: BufRead> {
    inner: tofu_bytes_util::http1::Http1BodyReader<R>,
}

impl<R: BufRead> Http1BodyReader<R> {
    pub fn new(reader: R, head: &Http1ResponseHead) -> Self {
        Self {
            inner: tofu_bytes_util::http1::Http1BodyReader::from_framing(
                reader,
                head.chunked,
                head.content_length,
            ),
        }
    }

    pub(in crate::engine) fn is_reusable_eof(&self) -> bool {
        self.inner.is_reusable_eof()
    }

    pub(in crate::engine) fn into_inner_reader(self) -> R {
        self.inner.into_inner()
    }
}

impl<R: BufRead> Read for Http1BodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// An opened streaming HTTP response body ready for incremental reads.
pub struct StreamingHttpBody {
    pub status: u16,
    pub retry_after_secs: Option<u64>,
    pub response_meta: UpstreamResponseMeta,
    pub reader: Box<dyn Read + Send>,
}

/// Streaming transport port: opens one live response body without buffering to
/// EOF. Production callers inject the shared network authority (`docs/NETWORK.md`);
/// only a provably `NotDelivered` failure is eligible for provider retry: a
/// request that finished writing and then lost the connection before any
/// response head is `DeliveryUnknown` and is never reissued, and response/read
/// failures after a head must never cause a blind resend.
pub trait StreamingTransportPort: Send + Sync {
    /// Whether provider policy may issue a new request after a transient HTTP response.
    fn allows_response_retry(&self) -> bool {
        true
    }

    /// Best-effort hook invoked when an upstream returns a proven geo-block
    /// HTTP rejection (zero emitted deltas, pre-execution). Returns `true`
    /// only when the transport actively switched to a different proxy route/node
    /// so the caller may issue one fresh attempt.
    fn heal_geo_blocked(&self, _url: &str) -> bool {
        false
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure>;
}

pub(in crate::engine) struct GuardedReader<R> {
    pub(in crate::engine) inner: R,
    pub(in crate::engine) _guard: CancelGuard,
}

impl<R: Read> Read for GuardedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

pub(in crate::engine) fn reject_header_injection(
    field: &str,
    value: &str,
) -> Result<(), TransportFailure> {
    if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(TransportFailure::Internal(format!(
            "invalid control character in HTTP {field}"
        )));
    }
    Ok(())
}

pub(in crate::engine) fn encode_http1_post_headers(
    target: &str,
    host_header: &str,
    request: &SealedRequest,
    trace_id: &str,
) -> Result<Vec<u8>, TransportFailure> {
    encode_http1_post_headers_mode(target, host_header, request, trace_id, false, None, false)
}

pub(in crate::engine) fn encode_http1_post_headers_mode(
    target: &str,
    host_header: &str,
    request: &SealedRequest,
    trace_id: &str,
    keep_alive: bool,
    proxy_authorization: Option<&str>,
    proxy_connection_keep_alive: bool,
) -> Result<Vec<u8>, TransportFailure> {
    reject_header_injection("request target", target)?;
    reject_header_injection("Host header", host_header)?;
    reject_header_injection("trace_id", trace_id)?;
    if let Some(auth) = proxy_authorization {
        reject_header_injection("Proxy-Authorization header", auth)?;
    }
    let conn_hdr = if keep_alive { "keep-alive" } else { "close" };
    let mut headers = Vec::with_capacity(256);
    let _ = write!(
        headers,
        "POST {target} HTTP/1.1\r\nHost: {host_header}\r\nConnection: {conn_hdr}\r\nContent-Length: {}\r\n",
        request.payload.len()
    );
    if proxy_connection_keep_alive {
        let _ = write!(headers, "Proxy-Connection: {conn_hdr}\r\n");
    }
    if let Some(auth) = proxy_authorization {
        let _ = write!(headers, "Proxy-Authorization: {auth}\r\n");
    }
    let mut has_trace = false;
    for (name, value) in &request.headers {
        reject_header_injection("header name", name)?;
        reject_header_injection("header value", value)?;
        if name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection")
            || name.eq_ignore_ascii_case("proxy-authorization")
            || name.eq_ignore_ascii_case("proxy-connection")
        {
            continue;
        }
        if name.eq_ignore_ascii_case("x-request-id") {
            has_trace = true;
        }
        let _ = write!(headers, "{name}: {value}\r\n");
    }
    if !has_trace && !trace_id.is_empty() {
        let _ = write!(headers, "X-Request-Id: {trace_id}\r\n");
    }
    headers.extend_from_slice(b"\r\n");
    Ok(headers)
}

pub(in crate::engine) fn write_all_vectored_pair<W: Write>(
    stream: &mut W,
    mut head: &[u8],
    mut body: &[u8],
) -> io::Result<()> {
    while !head.is_empty() || !body.is_empty() {
        let written = if !head.is_empty() && !body.is_empty() {
            let bufs = [io::IoSlice::new(head), io::IoSlice::new(body)];
            stream.write_vectored(&bufs)
        } else if !head.is_empty() {
            stream.write(head)
        } else {
            stream.write(body)
        };
        match written {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write whole HTTP request",
                ));
            }
            Ok(n) => {
                if n <= head.len() {
                    head = &head[n..];
                } else {
                    let rem = n - head.len();
                    head = &[];
                    body = &body[rem..];
                }
            }
            Err(ref err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    stream.flush()
}

pub(in crate::engine) fn write_and_open_http1_stream<S: Read + Write + Send + 'static>(
    mut stream: S,
    headers: &[u8],
    body: &[u8],
    guard: CancelGuard,
    cancel: &CancelToken,
) -> Result<StreamingHttpBody, TransportFailure> {
    if let Err(err) = write_all_vectored_pair(&mut stream, headers, body) {
        return Err(if cancel.is_cancelled() {
            TransportFailure::Cancelled
        } else {
            TransportFailure::response_head_lost(format!("request write failed: {err}"))
        });
    }
    let mut reader = BufReader::new(stream);
    let head = match read_http1_head(&mut reader) {
        Ok(head) => head,
        Err(err) => {
            return Err(if cancel.is_cancelled() {
                TransportFailure::Cancelled
            } else {
                TransportFailure::response_head_lost(format!("response head failed: {err}"))
            });
        }
    };
    let body_reader = Http1BodyReader::new(reader, &head);
    Ok(StreamingHttpBody {
        status: head.status,
        retry_after_secs: head.retry_after_secs,
        response_meta: head.response_meta,
        reader: Box::new(GuardedReader {
            inner: body_reader,
            _guard: guard,
        }),
    })
}

/// Supported wire schemes for [`HttpStreamingTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpScheme {
    Http,
    Https,
}

/// Parsed HTTP or HTTPS endpoint URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpUrl {
    pub scheme: HttpScheme,
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl ParsedHttpUrl {
    pub fn parse(url: &str) -> Result<Self, TransportFailure> {
        let (scheme, rest) = if let Some(rest) = url
            .strip_prefix("https://")
            .or_else(|| url.strip_prefix("HTTPS://"))
        {
            (HttpScheme::Https, rest)
        } else if let Some(rest) = url
            .strip_prefix("http://")
            .or_else(|| url.strip_prefix("HTTP://"))
        {
            (HttpScheme::Http, rest)
        } else {
            return Err(TransportFailure::Internal(format!(
                "unsupported provider URL scheme: {url}"
            )));
        };
        if rest.bytes().any(|b| b <= 0x20 || b == 0x7f) {
            return Err(TransportFailure::Internal(
                "provider URL contains control characters or whitespace".into(),
            ));
        }
        let (authority, path) = match rest.find(['/', '?']) {
            Some(idx) => {
                let tail = &rest[idx..];
                let path = if tail.starts_with('/') {
                    tail.to_owned()
                } else {
                    format!("/{tail}")
                };
                (&rest[..idx], path)
            }
            None => (rest, "/".to_owned()),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(TransportFailure::Internal(format!(
                "invalid provider URL authority: {url}"
            )));
        }
        let default_port = match scheme {
            HttpScheme::Http => 80,
            HttpScheme::Https => 443,
        };
        let (host, port) = if let Some(stripped) = authority.strip_prefix('[') {
            let Some((ipv6, tail)) = stripped.split_once(']') else {
                return Err(TransportFailure::Internal(format!(
                    "unterminated IPv6 host in URL: {url}"
                )));
            };
            if ipv6.is_empty() {
                return Err(TransportFailure::Internal(format!(
                    "empty IPv6 host in URL: {url}"
                )));
            }
            let port = if tail.is_empty() {
                default_port
            } else if let Some(port_str) = tail.strip_prefix(':') {
                port_str
                    .parse::<u16>()
                    .ok()
                    .filter(|&p| p > 0)
                    .ok_or_else(|| {
                        TransportFailure::Internal(format!("invalid port in URL: {url}"))
                    })?
            } else {
                return Err(TransportFailure::Internal(format!(
                    "invalid IPv6 authority in URL: {url}"
                )));
            };
            (ipv6.to_owned(), port)
        } else if let Some((h, port_str)) = authority.rsplit_once(':') {
            let port = port_str
                .parse::<u16>()
                .ok()
                .filter(|&p| p > 0)
                .ok_or_else(|| TransportFailure::Internal(format!("invalid port in URL: {url}")))?;
            if h.is_empty() || h.contains(':') {
                return Err(TransportFailure::Internal(format!(
                    "invalid host in URL: {url}"
                )));
            }
            (h.to_owned(), port)
        } else {
            (authority.to_owned(), default_port)
        };
        Ok(Self {
            scheme,
            host,
            port,
            path,
        })
    }

    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    pub fn host_header(&self) -> String {
        let is_default = matches!(
            (self.scheme, self.port),
            (HttpScheme::Http, 80) | (HttpScheme::Https, 443)
        );
        if is_default {
            if self.host.contains(':') {
                format!("[{}]", self.host)
            } else {
                self.host.clone()
            }
        } else {
            self.authority()
        }
    }
}

#[derive(Clone)]
pub(in crate::engine) enum ProxyProtocol {
    Http {
        authorization: Option<String>,
    },
    Socks5 {
        username: Option<String>,
        password: Option<String>,
    },
}

/// Parsed outbound proxy endpoint. Credentials are intentionally omitted from `Debug`.
#[derive(Clone)]
pub(in crate::engine) struct ParsedProxy {
    pub(in crate::engine) host: String,
    pub(in crate::engine) port: u16,
    pub(in crate::engine) protocol: ProxyProtocol,
    // Include proxy scheme and credentials without retaining a URL in either pool.
    pub(in crate::engine) pool_identity: [u8; 32],
}

impl std::fmt::Debug for ParsedProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedProxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "scheme",
                &match self.protocol {
                    ProxyProtocol::Http { .. } => "http",
                    ProxyProtocol::Socks5 { .. } => "socks5h",
                },
            )
            .finish()
    }
}

pub(in crate::engine) fn percent_decode_userinfo(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(h), Some(l)) = (hi, lo) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl ParsedProxy {
    pub(in crate::engine) fn parse_http(raw: &str) -> Result<Self, TransportFailure> {
        let parsed = Self::parse(raw)?;
        if !matches!(parsed.protocol, ProxyProtocol::Http { .. }) {
            return Err(TransportFailure::Internal(
                "HTTP proxy URL must use the http:// scheme".into(),
            ));
        }
        Ok(parsed)
    }

    pub(in crate::engine) fn parse(raw: &str) -> Result<Self, TransportFailure> {
        use sha2::{Digest, Sha256};
        let trimmed = raw.trim();
        let url = url::Url::parse(trimmed)
            .map_err(|err| TransportFailure::Internal(format!("invalid proxy URL: {err}")))?;
        let host = url
            .host_str()
            .ok_or_else(|| TransportFailure::Internal("proxy URL missing host".into()))?
            .trim_matches(&['[', ']'][..])
            .to_owned();
        if host.is_empty() {
            return Err(TransportFailure::Internal(
                "proxy URL has empty host".into(),
            ));
        }
        let port = match url.port() {
            Some(p) if p > 0 => p,
            Some(_) => {
                return Err(TransportFailure::Internal(
                    "proxy URL port must be non-zero".into(),
                ))
            }
            None => match url.scheme() {
                "http" => 80,
                "socks5" | "socks5h" => 1080,
                other => {
                    return Err(TransportFailure::Internal(format!(
                        "unsupported proxy URL scheme: {other}"
                    )))
                }
            },
        };
        let protocol = match url.scheme() {
            "http" => {
                let authorization = if url.username().is_empty() && url.password().is_none() {
                    None
                } else {
                    let user = percent_decode_userinfo(url.username());
                    let pass = percent_decode_userinfo(url.password().unwrap_or_default());
                    Some(format!(
                        "Basic {}",
                        BASE64_STANDARD.encode(format!("{user}:{pass}").as_bytes())
                    ))
                };
                ProxyProtocol::Http { authorization }
            }
            "socks5" | "socks5h" => {
                let (username, password) = if url.username().is_empty() && url.password().is_none()
                {
                    (None, None)
                } else {
                    (
                        Some(percent_decode_userinfo(url.username())),
                        Some(percent_decode_userinfo(url.password().unwrap_or_default())),
                    )
                };
                ProxyProtocol::Socks5 { username, password }
            }
            other => {
                return Err(TransportFailure::Internal(format!(
                    "unsupported proxy URL scheme: {other}"
                )));
            }
        };
        Ok(Self {
            host,
            port,
            protocol,
            pool_identity: Sha256::digest(url.as_str().as_bytes()).into(),
        })
    }

    pub(in crate::engine) fn http_authorization(&self) -> Option<&str> {
        match &self.protocol {
            ProxyProtocol::Http { authorization } => authorization.as_deref(),
            ProxyProtocol::Socks5 { .. } => None,
        }
    }

    pub(in crate::engine) fn is_http(&self) -> bool {
        matches!(self.protocol, ProxyProtocol::Http { .. })
    }
}

pub(in crate::engine) enum DialFailure {
    Cancelled,
    ProxyAuth(TransportFailure),
    Network(TransportFailure),
    Internal(TransportFailure),
}

impl From<DialFailure> for TransportFailure {
    fn from(value: DialFailure) -> Self {
        match value {
            DialFailure::Cancelled => TransportFailure::Cancelled,
            DialFailure::ProxyAuth(e) | DialFailure::Network(e) | DialFailure::Internal(e) => e,
        }
    }
}

pub(in crate::engine) fn establish_http_connect_tunnel(
    stream: &mut TcpStream,
    authority: &str,
    proxy_authorization: Option<&str>,
    cancel: &CancelToken,
) -> Result<(), DialFailure> {
    reject_header_injection("CONNECT authority", authority).map_err(DialFailure::Internal)?;
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = proxy_authorization {
        reject_header_injection("Proxy-Authorization header", auth)
            .map_err(DialFailure::Internal)?;
        req.push_str(&format!("Proxy-Authorization: {auth}\r\n"));
    }
    req.push_str("\r\n");
    if let Err(err) = stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
    {
        return Err(if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(format!(
                "proxy CONNECT write failed: {err}"
            )))
        });
    }
    // Read response header byte-by-byte until `\r\n\r\n` so zero post-CONNECT
    // TLS ServerHello bytes are ever buffered ahead of rustls.
    let mut head_bytes = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    const MAX_CONNECT_HEAD_BYTES: usize = 16 * 1024;
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(if cancel.is_cancelled() {
                    DialFailure::Cancelled
                } else {
                    DialFailure::Network(TransportFailure::not_delivered(
                        "proxy closed connection during CONNECT".into(),
                    ))
                });
            }
            Ok(_) => {
                head_bytes.push(byte[0]);
                if head_bytes.len() > MAX_CONNECT_HEAD_BYTES {
                    return Err(DialFailure::Network(TransportFailure::not_delivered(
                        "proxy CONNECT response header exceeded bound".into(),
                    )));
                }
                if head_bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(err) => {
                return Err(if cancel.is_cancelled() {
                    DialFailure::Cancelled
                } else {
                    DialFailure::Network(TransportFailure::not_delivered(format!(
                        "proxy CONNECT read failed: {err}"
                    )))
                });
            }
        }
    }
    let mut cursor = io::Cursor::new(head_bytes);
    let head = read_http1_head(&mut cursor).map_err(|err| {
        DialFailure::Network(TransportFailure::not_delivered(format!(
            "proxy CONNECT response malformed: {err}"
        )))
    })?;
    if head.status == 407 {
        return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
            "proxy CONNECT refused with HTTP 407".into(),
        )));
    }
    if !(200..300).contains(&head.status) {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            format!("proxy CONNECT refused with HTTP {}", head.status),
        )));
    }
    Ok(())
}

pub(in crate::engine) fn establish_socks5_tunnel(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    username: Option<&str>,
    password: Option<&str>,
    cancel: &CancelToken,
) -> Result<(), DialFailure> {
    let map_io = |phase: &str, err: io::Error| {
        if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(format!(
                "SOCKS5 {phase} failed: {err}"
            )))
        }
    };
    let has_auth = username.is_some() || password.is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .and_then(|()| stream.flush())
        .map_err(|err| map_io("greeting write", err))?;
    let mut resp = [0u8; 2];
    stream
        .read_exact(&mut resp)
        .map_err(|err| map_io("greeting read", err))?;
    if resp[0] != 0x05 {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            "SOCKS5 proxy returned unsupported protocol version".into(),
        )));
    }
    match resp[1] {
        0x00 => {}
        0x02 => {
            if !has_auth {
                return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                    "SOCKS5 proxy requested username/password auth when none was offered".into(),
                )));
            }
            let user = username.unwrap_or_default().as_bytes();
            let pass = password.unwrap_or_default().as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                    "SOCKS5 credentials exceed RFC 1929 255-byte bound".into(),
                )));
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream
                .write_all(&auth)
                .and_then(|()| stream.flush())
                .map_err(|err| map_io("auth write", err))?;
            let mut auth_resp = [0u8; 2];
            stream
                .read_exact(&mut auth_resp)
                .map_err(|err| map_io("auth read", err))?;
            if auth_resp[0] != 0x01 || auth_resp[1] != 0x00 {
                return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                    "SOCKS5 proxy authentication rejected".into(),
                )));
            }
        }
        0xff => {
            return Err(DialFailure::ProxyAuth(TransportFailure::not_delivered(
                "SOCKS5 proxy rejected offered auth methods".into(),
            )));
        }
        other => {
            return Err(DialFailure::Network(TransportFailure::not_delivered(
                format!("SOCKS5 proxy selected unsupported auth method 0x{other:02x}"),
            )));
        }
    }
    let host_bytes = target_host.as_bytes();
    if host_bytes.is_empty() || host_bytes.len() > 255 {
        return Err(DialFailure::Internal(TransportFailure::Internal(
            "SOCKS5 target hostname length out of range".into(),
        )));
    }
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&target_port.to_be_bytes());
    stream
        .write_all(&req)
        .and_then(|()| stream.flush())
        .map_err(|err| map_io("connect write", err))?;
    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .map_err(|err| map_io("connect read", err))?;
    if head[0] != 0x05 || head[1] != 0x00 {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            format!("SOCKS5 CONNECT rejected with reply code 0x{:02x}", head[1]),
        )));
    }
    let tail_len = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .map_err(|err| map_io("bind domain len read", err))?;
            usize::from(len[0]) + 2
        }
        other => {
            return Err(DialFailure::Network(TransportFailure::not_delivered(
                format!("SOCKS5 CONNECT returned invalid address type 0x{other:02x}"),
            )));
        }
    };
    let mut discard = vec![0u8; tail_len];
    stream
        .read_exact(&mut discard)
        .map_err(|err| map_io("connect tail read", err))?;
    Ok(())
}

pub(in crate::engine) fn connect_tcp_bounded(
    host: &str,
    port: u16,
    timeout: Duration,
    cancelled: impl Fn() -> bool,
) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::AddrNotAvailable,
            "destination resolved to no socket addresses",
        ));
    }
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    for (idx, addr) in addrs.iter().enumerate() {
        if cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let remaining_addrs = (addrs.len() - idx) as u32;
        let step_budget = remaining
            .checked_div(remaining_addrs)
            .filter(|d| !d.is_zero())
            .unwrap_or(remaining);
        match TcpStream::connect_timeout(addr, step_budget) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "connect timed out")))
}

pub(in crate::engine) fn connect_tcp_with_cancel(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<TcpStream, DialFailure> {
    connect_tcp_with_cancel_using(host, port, timeout, cancel, |h, p, t, c| {
        connect_tcp_bounded(&h, p, t, || c.is_cancelled())
    })
}

pub(in crate::engine) fn connect_tcp_with_cancel_using(
    host: &str,
    port: u16,
    timeout: Duration,
    cancel: &CancelToken,
    dial: impl FnOnce(String, u16, Duration, CancelToken) -> io::Result<TcpStream> + Send + 'static,
) -> Result<TcpStream, DialFailure> {
    if cancel.is_cancelled() {
        return Err(DialFailure::Cancelled);
    }
    if timeout.is_zero() {
        return Err(DialFailure::Network(TransportFailure::not_delivered(
            "connect failed: timed out".into(),
        )));
    }
    let deadline = Instant::now() + timeout;
    let host_owned = host.to_owned();
    let cancel_bg = cancel.clone();
    let task = crate::engine::tools::command_background::JoinableTask::spawn(move || {
        dial(host_owned, port, timeout, cancel_bg)
    });
    let Some(result) = task.join_with_cancel_or_deadline(
        Some(deadline),
        Duration::ZERO,
        cancel,
        "provider_wire",
        "tcp_connect",
    ) else {
        return Err(if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(
                "connect failed: timed out".into(),
            ))
        });
    };
    match result {
        Ok(stream) => {
            if cancel.is_cancelled() {
                let _ = stream.shutdown(Shutdown::Both);
                Err(DialFailure::Cancelled)
            } else {
                Ok(stream)
            }
        }
        Err(err) => Err(if cancel.is_cancelled() {
            DialFailure::Cancelled
        } else {
            DialFailure::Network(TransportFailure::not_delivered(format!(
                "connect failed: {err}"
            )))
        }),
    }
}

pub(in crate::engine) fn target_is_loopback(host: &str) -> bool {
    let normalized = host
        .trim()
        .trim_matches(&['[', ']'][..])
        .to_ascii_lowercase();
    normalized == "localhost"
        || normalized
            .parse::<IpAddr>()
            .is_ok_and(tofu_contracts::net::is_loopback_or_mapped)
}

pub(in crate::engine) struct EngineProxyVault(CredentialFiles);

impl ProxyVault for EngineProxyVault {
    fn resolve(&self, name: &str) -> Option<String> {
        let name = name.trim().to_ascii_lowercase();
        if name.starts_with("channel.") || name.starts_with("skill.") {
            return None;
        }
        self.0.read_vault_entry(&name).ok().flatten()
    }
}

pub(in crate::engine) struct EngineRouteProbe {
    pub(in crate::engine) tls: Arc<rustls::ClientConfig>,
}

impl RouteProbe for EngineRouteProbe {
    fn probe(&self, request: ProbeRequest) -> Option<u16> {
        if request.cancelled() {
            return None;
        }
        let target = ParsedHttpUrl::parse(request.url.as_str()).ok()?;
        let proxy = match &request.proxy_url {
            Some(url) => Some(ParsedProxy::parse(url.as_str()).ok()?),
            None => None,
        };
        let (connect_host, connect_port) = match &proxy {
            Some(p) => (p.host.as_str(), p.port),
            None => (target.host.as_str(), target.port),
        };
        let mut stream =
            connect_tcp_bounded(connect_host, connect_port, request.connect_timeout, || {
                request.cancelled()
            })
            .ok()?;
        let _ = stream.set_nodelay(true);
        let _ = stream.set_read_timeout(Some(request.read_timeout));
        let _ = stream.set_write_timeout(Some(request.read_timeout));
        if request.cancelled() {
            return None;
        }
        let cancel = CancelToken::new();
        if let Some(ref p) = proxy {
            match &p.protocol {
                ProxyProtocol::Http { authorization } => {
                    if target.scheme == HttpScheme::Https
                        && establish_http_connect_tunnel(
                            &mut stream,
                            &target.authority(),
                            authorization.as_deref(),
                            &cancel,
                        )
                        .is_err()
                    {
                        return None;
                    }
                }
                ProxyProtocol::Socks5 { username, password } => {
                    if establish_socks5_tunnel(
                        &mut stream,
                        &target.host,
                        target.port,
                        username.as_deref(),
                        password.as_deref(),
                        &cancel,
                    )
                    .is_err()
                    {
                        return None;
                    }
                }
            }
        }
        if request.cancelled() {
            return None;
        }
        let mut pooled = match target.scheme {
            HttpScheme::Http => PooledTransportStream::Plain(stream),
            HttpScheme::Https => {
                let server_name = ServerName::try_from(target.host.clone()).ok()?;
                let conn =
                    rustls::ClientConnection::new(Arc::clone(&self.tls), server_name).ok()?;
                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                while tls_stream.conn.is_handshaking() {
                    if request.cancelled() {
                        return None;
                    }
                    tls_stream.conn.complete_io(&mut tls_stream.sock).ok()?;
                }
                PooledTransportStream::Tls(Box::new(tls_stream))
            }
        };
        let request_target = if target.scheme == HttpScheme::Http
            && proxy.as_ref().is_some_and(ParsedProxy::is_http)
        {
            request.url.as_str()
        } else {
            target.path.as_str()
        };
        let proxy_auth_hdr = if target.scheme == HttpScheme::Http {
            proxy
                .as_ref()
                .and_then(ParsedProxy::http_authorization)
                .map(|a| format!("Proxy-Authorization: {a}\r\n"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        let host_header = target.host_header();
        let wire = match request.method {
            ProbeMethod::Head => format!(
                "HEAD {request_target} HTTP/1.1\r\nHost: {host_header}\r\n{proxy_auth_hdr}Connection: close\r\n\r\n"
            ),
            ProbeMethod::SubscriptionPost => format!(
                "POST {request_target} HTTP/1.1\r\nHost: {host_header}\r\n{proxy_auth_hdr}Content-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            ),
        };
        pooled.write_all(wire.as_bytes()).ok()?;
        pooled.flush().ok()?;
        let mut reader = BufReader::new(pooled);
        let head = read_http1_head(&mut reader).ok()?;
        if request.cancelled() {
            return None;
        }
        Some(head.status)
    }
}

pub(in crate::engine) fn engine_backoff_jitter(delay: Duration) -> Duration {
    let mut buf = [0u8; 8];
    #[cfg(unix)]
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .is_ok();
    #[cfg(not(unix))]
    let ok = false;
    let factor = if ok {
        let value = u64::from_le_bytes(buf);
        0.8 + 0.4 * (value as f64 / u64::MAX as f64)
    } else {
        1.0
    };
    delay.mul_f64(factor)
}

pub(in crate::engine) fn generate_route_report_key() -> [u8; 32] {
    let mut key = [0u8; 32];
    #[cfg(unix)]
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut key).is_ok() {
            return key;
        }
    }
    use sha2::{Digest, Sha256};
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let digest = Sha256::digest(format!("tofu-engine-route:{}:{nanos}", std::process::id()));
    key.copy_from_slice(&digest[..32]);
    key
}

/// The streaming client and OAuth refresher must consult the same owner policy.
/// Keep connections and route feedback with the host that owns this binding.
#[derive(Clone)]
pub struct OwnerProviderNetwork {
    pub transport: Arc<HttpStreamingTransport>,
    pub routes: Arc<OutboundRouteService>,
}

impl OwnerProviderNetwork {
    pub fn new(owner_id: u64, config_dir: PathBuf) -> Result<Self, TransportFailure> {
        if owner_id == 0 {
            return Err(TransportFailure::Internal(
                "provider network requires an owner".into(),
            ));
        }
        let routes = build_engine_route_service(owner_id, config_dir)?;
        let transport = HttpStreamingTransport::new()?.with_route_service_scope(
            owner_id,
            Arc::clone(&routes),
            "subscription",
        );
        Ok(Self {
            transport: Arc::new(transport),
            routes,
        })
    }
}

/// One connection pool per owner and network policy directory, shared by
/// normal model calls and lazy compaction for the lifetime of this factory.
#[derive(Default)]
pub struct ProviderNetworks(Mutex<HashMap<(u64, PathBuf), OwnerProviderNetwork>>);

impl ProviderNetworks {
    pub fn get(
        &self,
        owner: u64,
        config_dir: PathBuf,
    ) -> Result<OwnerProviderNetwork, TransportFailure> {
        let mut networks = self.0.lock().unwrap_or_else(|err| err.into_inner());
        match networks.entry((owner, config_dir)) {
            std::collections::hash_map::Entry::Occupied(entry) => Ok(entry.get().clone()),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let network = OwnerProviderNetwork::new(owner, entry.key().1.clone())?;
                Ok(entry.insert(network).clone())
            }
        }
    }
}

/// The standalone runner, memory tools, and paper panel tools receive the data
/// root instead of the server's policy directory. Keep the owner in the cache key.
pub(crate) fn model_transport_for_data_root(
    owner: u64,
    root: &std::path::Path,
) -> Result<Arc<HttpStreamingTransport>, TransportFailure> {
    static NETWORKS: OnceLock<ProviderNetworks> = OnceLock::new();
    let subdir = root.join("config");
    let dir = if subdir.is_dir() {
        subdir
    } else {
        root.to_path_buf()
    };
    NETWORKS
        .get_or_init(ProviderNetworks::default)
        .get(owner, dir)
        .map(|network| network.transport)
}

/// Build the shared `OutboundRouteService` for `tofu-engine` using the owner's
/// `server_config.json`, captured proxy environment, vault credentials, and
/// Mihomo exhaustion healer (`docs/NETWORK.md`).
pub fn build_engine_route_service(
    owner_id: u64,
    config_dir: PathBuf,
) -> Result<Arc<OutboundRouteService>, TransportFailure> {
    build_engine_route_service_with_env(owner_id, config_dir, ProxyEnvironment::capture())
}

/// Testable variant accepting an explicit `ProxyEnvironment`.
pub fn build_engine_route_service_with_env(
    owner_id: u64,
    config_dir: PathBuf,
    environment: ProxyEnvironment,
) -> Result<Arc<OutboundRouteService>, TransportFailure> {
    let default_tls = HttpStreamingTransport::default_tls_config()?;
    // `EngineRouteProbe` writes raw HTTP/1.1 HEAD/POST probes over `rustls::StreamOwned`,
    // so pin its ALPN strictly to `http/1.1` while keeping `h2` enabled for streaming transport.
    let mut probe_tls = (*default_tls).clone();
    probe_tls.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tls = Arc::new(probe_tls);
    let vault = EngineProxyVault(CredentialFiles::in_config_dir(&config_dir));
    let service = OutboundRouteService::new(
        owner_id,
        config_dir,
        environment,
        Vec::new(),
        Arc::new(vault),
        Arc::new(EngineRouteProbe { tls }),
        generate_route_report_key(),
        engine_backoff_jitter,
    );
    service.set_exhaustion_hook(Arc::new(|url| {
        let outcome =
            tofu_core_utils::network_auth::mihomo_healer::heal_discovered_controller_for_url(url);
        if !matches!(
            outcome,
            tofu_core_utils::network_auth::mihomo_healer::HealOutcome::NoAction { .. }
        ) {
            eprintln!("tofu-engine network auto-heal ({url}): {outcome:?}");
        }
    }));
    Ok(service)
}

#[derive(Clone)]
pub(in crate::engine) struct EngineRouteBinding {
    pub(in crate::engine) owner_id: u64,
    pub(in crate::engine) service: Arc<OutboundRouteService>,
    pub(in crate::engine) scope: Option<&'static str>,
}

pub(in crate::engine) const KEEP_ALIVE_IDLE_TTL: Duration = Duration::from_secs(45);
pub(in crate::engine) const KEEP_ALIVE_MAX_IDLE_TOTAL: usize = 16;
pub(in crate::engine) const KEEP_ALIVE_MAX_PER_ORIGIN: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(in crate::engine) struct KeepAliveKey {
    pub(in crate::engine) scheme: HttpScheme,
    pub(in crate::engine) host: String,
    pub(in crate::engine) port: u16,
    pub(in crate::engine) proxy: Option<[u8; 32]>,
}

pub(in crate::engine) enum PooledTransportStream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, TcpStream>>),
}

impl PooledTransportStream {
    pub(in crate::engine) fn socket(&self) -> &TcpStream {
        match self {
            Self::Plain(tcp) => tcp,
            Self::Tls(tls) => tls.get_ref(),
        }
    }
}

impl Read for PooledTransportStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.read(buf),
            Self::Tls(tls) => tls.read(buf),
        }
    }
}

impl Write for PooledTransportStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write(buf),
            Self::Tls(tls) => tls.write(buf),
        }
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Plain(tcp) => tcp.write_vectored(bufs),
            Self::Tls(tls) => tls.write_vectored(bufs),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Plain(tcp) => tcp.flush(),
            Self::Tls(tls) => tls.flush(),
        }
    }
}

#[derive(Default)]
pub(in crate::engine) struct KeepAlivePool {
    pub(in crate::engine) idle: HashMap<KeepAliveKey, Vec<(PooledTransportStream, Instant)>>,
}

impl KeepAlivePool {
    pub(in crate::engine) fn pop(&mut self, key: &KeepAliveKey) -> Option<PooledTransportStream> {
        let now = Instant::now();
        let list = self.idle.get_mut(key)?;
        while let Some((stream, stored_at)) = list.pop() {
            if now.saturating_duration_since(stored_at) <= KEEP_ALIVE_IDLE_TTL {
                return Some(stream);
            }
        }
        None
    }

    pub(in crate::engine) fn put(&mut self, key: KeepAliveKey, stream: PooledTransportStream) {
        let now = Instant::now();
        self.idle.retain(|_, entries| {
            entries.retain(|(_, ts)| now.saturating_duration_since(*ts) <= KEEP_ALIVE_IDLE_TTL);
            !entries.is_empty()
        });
        let total: usize = self.idle.values().map(Vec::len).sum();
        if total >= KEEP_ALIVE_MAX_IDLE_TOTAL {
            return;
        }
        let entries = self.idle.entry(key).or_default();
        if entries.len() < KEEP_ALIVE_MAX_PER_ORIGIN {
            entries.push((stream, now));
        }
    }
}

pub(in crate::engine) struct PooledBodyReader {
    pub(in crate::engine) inner: Option<Http1BodyReader<BufReader<PooledTransportStream>>>,
    pub(in crate::engine) _guard: CancelGuard,
    pub(in crate::engine) reusable: bool,
    pub(in crate::engine) cancel: CancelToken,
    pub(in crate::engine) pool_key: KeepAliveKey,
    pub(in crate::engine) pool: Arc<Mutex<KeepAlivePool>>,
}

impl Read for PooledBodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self.inner.as_mut() {
            Some(reader) => reader.read(buf),
            None => Ok(0),
        }
    }
}

impl Drop for PooledBodyReader {
    fn drop(&mut self) {
        if !self.reusable || self.cancel.is_cancelled() {
            return;
        }
        let Some(body) = self.inner.take() else {
            return;
        };
        if !body.is_reusable_eof() {
            return;
        }
        let buf_reader = body.into_inner_reader();
        if !buf_reader.buffer().is_empty() {
            return;
        }
        let stream = buf_reader.into_inner();
        if let Ok(mut pool) = self.pool.lock() {
            pool.put(self.pool_key.clone(), stream);
        }
    }
}

/// Pure-Rust PEM `CERTIFICATE` block loader for enterprise `SSL_CERT_FILE`,
/// `SSL_CERT_DIR`, and standard OS CA bundles alongside `webpki-roots`.
pub fn append_pem_certificates_to_store(pem: &str, roots: &mut rustls::RootCertStore) -> usize {
    const BEGIN: &str = "-----BEGIN CERTIFICATE-----";
    const END: &str = "-----END CERTIFICATE-----";
    let mut added = 0usize;
    let mut rest = pem;
    while let Some(start_idx) = rest.find(BEGIN) {
        let after_begin = &rest[start_idx + BEGIN.len()..];
        let Some(end_idx) = after_begin.find(END) else {
            break;
        };
        let b64_block: String = after_begin[..end_idx]
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        if let Ok(der) = BASE64_STANDARD.decode(b64_block.as_bytes()) {
            if roots.add(CertificateDer::from(der)).is_ok() {
                added += 1;
            }
        }
        rest = &after_begin[end_idx + END.len()..];
    }
    added
}

pub(in crate::engine) fn load_extra_ca_roots(roots: &mut rustls::RootCertStore) {
    if let Ok(path) = std::env::var("SSL_CERT_FILE") {
        if !path.trim().is_empty() {
            if let Ok(pem) = std::fs::read_to_string(path.trim()) {
                append_pem_certificates_to_store(&pem, roots);
            }
        }
    }
    if let Ok(dir) = std::env::var("SSL_CERT_DIR") {
        if let Ok(entries) = std::fs::read_dir(dir.trim()) {
            for entry in entries.flatten().take(256) {
                let p = entry.path();
                if p.is_file() {
                    if let Ok(pem) = std::fs::read_to_string(&p) {
                        append_pem_certificates_to_store(&pem, roots);
                    }
                }
            }
        }
    }
    // Load standard system CA bundles so corporate/enterprise roots installed
    // into the OS trust store work seamlessly without overriding `webpki-roots`.
    for bundle in [
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/ssl/cert.pem",
    ] {
        if let Ok(pem) = std::fs::read_to_string(bundle) {
            if append_pem_certificates_to_store(&pem, roots) > 0 {
                break;
            }
        }
    }
}
