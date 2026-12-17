use std::fmt;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{IpAddr, Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use flate2::read::{DeflateDecoder, GzDecoder, ZlibDecoder};
use tofu_core_utils::network_auth::sync_http::{
    merge_content_length_header, read_http_line_bounded, MAX_HEADER_BYTES,
};
use tofu_resource_fabric::network::public_page::{is_forbidden_hostname, is_forbidden_ip};
use tofu_resource_fabric::{
    network::public_page::PublicWebRead, workspace_execution::CommandServiceReview,
};

use crate::engine::cancel::CancelToken;
use crate::engine::provider_wire::{read_http1_head, Http1BodyReader, HttpScheme, ParsedHttpUrl};

use super::*;

pub(super) fn resolve_checked_addrs(
    parsed: &ParsedHttpUrl,
    allow_private_ips: bool,
) -> Result<Vec<SocketAddr>, HttpFetchError> {
    if !allow_private_ips && is_forbidden_hostname(&parsed.host) {
        return Err(HttpFetchError::Refused(format!(
            "URL host {:?} is blocked by SSRF policy",
            parsed.host
        )));
    }
    if let Ok(ip) = parsed.host.parse::<IpAddr>() {
        if !allow_private_ips && is_forbidden_ip(ip) {
            return Err(HttpFetchError::Refused(format!(
                "URL target IP {ip} is blocked by SSRF policy"
            )));
        }
        return Ok(vec![SocketAddr::new(ip, parsed.port)]);
    }
    let addrs: Vec<SocketAddr> = (parsed.host.as_str(), parsed.port)
        .to_socket_addrs()
        .map_err(|err| {
            HttpFetchError::Network(format!("DNS resolution failed for {}: {err}", parsed.host))
        })?
        .collect();
    if addrs.is_empty() {
        return Err(HttpFetchError::Network(format!(
            "DNS resolution returned no addresses for {}",
            parsed.host
        )));
    }
    if !allow_private_ips {
        for addr in &addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err(HttpFetchError::Refused(format!(
                    "resolved IP {} for {:?} is blocked by SSRF policy",
                    addr.ip(),
                    parsed.host
                )));
            }
        }
    }
    Ok(addrs)
}

// ── Pure-Rust HTTP/1.1 + HTTPS/TLS client ────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HttpFetchError {
    /// Refused before entering network I/O (bad scheme, malformed URL, SSRF block).
    Refused(String),
    FetchQuality {
        rule: String,
        redirected: bool,
    },
    Cancelled,
    Network(String),
    SharedRouteApproval {
        direct_failure: String,
        review: CommandServiceReview,
    },
}

impl fmt::Display for HttpFetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(msg) => write!(f, "refused: {msg}"),
            Self::FetchQuality { rule, .. } => {
                write!(f, "fetch_skip: the saved fetch-quality rule skips {rule}")
            }
            Self::Cancelled => write!(f, "cancelled"),
            Self::Network(msg) => write!(f, "network error: {msg}"),
            Self::SharedRouteApproval { direct_failure, .. } => {
                write!(f, "network error: {direct_failure}")
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct HttpResponse {
    pub final_url: String,
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub truncated: bool,
    pub etag: String,
    pub last_modified: String,
}

pub(super) struct ResponseHeaders {
    pub(super) status: u16,
    pub(super) chunked: bool,
    pub(super) content_length: Option<u64>,
    pub(super) location: Option<String>,
    pub(super) content_type: String,
    pub(super) content_encoding: String,
    pub(super) etag: String,
    pub(super) last_modified: String,
}

pub(super) fn read_response_headers<R: BufRead>(reader: &mut R) -> io::Result<ResponseHeaders> {
    let mut remaining = MAX_HEADER_BYTES;
    loop {
        let mut status_line = String::new();
        let n = read_http_line_bounded(reader, &mut status_line, remaining)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP status line",
            ));
        }
        remaining = remaining.checked_sub(n).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP response headers exceeded maximum length",
            )
        })?;
        let trimmed = status_line.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP status line: {trimmed}"),
            ));
        }
        let status: u16 = parts.next().and_then(|c| c.parse().ok()).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP status code: {trimmed}"),
            )
        })?;
        let mut chunked = false;
        let mut content_length: Option<u64> = None;
        let mut location: Option<String> = None;
        let mut content_type = String::new();
        let mut content_encoding = String::new();
        let mut etag = String::new();
        let mut last_modified = String::new();
        let mut header_count = 0usize;
        loop {
            header_count += 1;
            if header_count > 256 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many HTTP response headers",
                ));
            }
            let mut line = String::new();
            let read = read_http_line_bounded(reader, &mut line, remaining)?;
            if read == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before end of HTTP headers",
                ));
            }
            remaining = remaining.checked_sub(read).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response headers exceeded maximum length",
                )
            })?;
            let header = line.trim_end_matches(['\r', '\n']);
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':') {
                let name = name.trim();
                let value = value.trim();
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if value
                        .split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                    {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("content-length") {
                    merge_content_length_header(&mut content_length, value)?;
                } else if name.eq_ignore_ascii_case("location") {
                    location = Some(value.to_owned());
                } else if name.eq_ignore_ascii_case("content-type") {
                    content_type = value.to_owned();
                } else if name.eq_ignore_ascii_case("content-encoding") {
                    content_encoding = value.to_ascii_lowercase();
                } else if name.eq_ignore_ascii_case("etag") {
                    etag = value.to_owned();
                } else if name.eq_ignore_ascii_case("last-modified") {
                    last_modified = value.to_owned();
                }
            }
        }
        if status == 100 {
            continue;
        }
        return Ok(ResponseHeaders {
            status,
            chunked,
            content_length: if chunked { None } else { content_length },
            location,
            content_type,
            content_encoding,
            etag,
            last_modified,
        });
    }
}

pub(super) fn resolve_redirect_url(
    current: &ParsedHttpUrl,
    location: &str,
) -> Result<String, HttpFetchError> {
    let loc = location.trim();
    if loc.is_empty() {
        return Err(HttpFetchError::Refused(
            "empty redirect Location header".into(),
        ));
    }
    // Reject any explicit non-HTTP(S) RFC 3986 scheme (e.g., `file:`, `ftp:`, `gopher:`)
    // fail-closed instead of treating it as a relative path!
    if let Some(colon) = loc.find(':') {
        let prefix = &loc[..colon];
        let is_scheme = !prefix.is_empty()
            && !prefix.contains(['/', '?', '#'])
            && prefix.as_bytes()[0].is_ascii_alphabetic()
            && prefix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'));
        if is_scheme {
            let lower = prefix.to_ascii_lowercase();
            if (lower == "http" || lower == "https") && loc[colon..].starts_with("://") {
                return Ok(loc.to_owned());
            }
            return Err(HttpFetchError::Refused(format!(
                "unsupported URL scheme {lower:?} in redirect Location"
            )));
        }
    }
    let scheme = match current.scheme {
        HttpScheme::Http => "http",
        HttpScheme::Https => "https",
    };
    if let Some(rest) = loc.strip_prefix("//") {
        return Ok(format!("{scheme}://{rest}"));
    }
    let origin = format!("{scheme}://{}", current.host_header());
    if loc.starts_with('/') {
        return Ok(format!("{origin}{loc}"));
    }
    let base_dir = match current.path.rfind('/') {
        Some(idx) => &current.path[..=idx],
        None => "/",
    };
    Ok(format!("{origin}{base_dir}{loc}"))
}

pub(super) fn establish_connect_tunnel(
    stream: &mut TcpStream,
    authority: &str,
    authorization: Option<&str>,
    cancel: &CancelToken,
) -> Result<(), HttpFetchError> {
    if authority.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
        return Err(HttpFetchError::Refused(
            "invalid proxy CONNECT authority".into(),
        ));
    }
    let authorization = authorization
        .map(|value| format!("Proxy-Authorization: {value}\r\n"))
        .unwrap_or_default();
    let req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{authorization}\r\n");
    if let Err(err) = stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
    {
        return Err(if cancel.is_cancelled() {
            HttpFetchError::Cancelled
        } else {
            HttpFetchError::Network(format!("proxy CONNECT write failed: {err}"))
        });
    }
    let mut head_bytes = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    const MAX_HEAD: usize = 16 * 1024;
    loop {
        match stream.read(&mut byte) {
            Ok(0) => {
                return Err(if cancel.is_cancelled() {
                    HttpFetchError::Cancelled
                } else {
                    HttpFetchError::Network("proxy closed connection during CONNECT".into())
                });
            }
            Ok(_) => {
                head_bytes.push(byte[0]);
                if head_bytes.len() > MAX_HEAD {
                    return Err(HttpFetchError::Network(
                        "proxy CONNECT response header exceeded bound".into(),
                    ));
                }
                if head_bytes.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(err) => {
                return Err(if cancel.is_cancelled() {
                    HttpFetchError::Cancelled
                } else {
                    HttpFetchError::Network(format!("proxy CONNECT read failed: {err}"))
                });
            }
        }
    }
    let mut cursor = io::Cursor::new(head_bytes);
    let head = read_http1_head(&mut cursor)
        .map_err(|err| HttpFetchError::Network(format!("proxy CONNECT malformed: {err}")))?;
    if !(200..300).contains(&head.status) {
        return Err(HttpFetchError::Network(format!(
            "proxy CONNECT refused with HTTP {}",
            head.status
        )));
    }
    Ok(())
}

pub(super) fn read_bounded_body<R: Read>(
    mut reader: R,
    max_bytes: usize,
    cancel: &CancelToken,
) -> Result<(Vec<u8>, bool), HttpFetchError> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    let mut truncated = false;
    loop {
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let remaining = max_bytes.saturating_sub(out.len());
                if remaining == 0 {
                    truncated = true;
                    break;
                }
                if n > remaining {
                    out.extend_from_slice(&buf[..remaining]);
                    truncated = true;
                    break;
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err) => {
                if cancel.is_cancelled() {
                    return Err(HttpFetchError::Cancelled);
                }
                return Err(HttpFetchError::Network(format!(
                    "response body read failed: {err}"
                )));
            }
        }
    }
    Ok((out, truncated))
}

pub(super) fn decompress_body(
    raw: Vec<u8>,
    encoding: &str,
    max_decoded_bytes: usize,
) -> Result<(Vec<u8>, bool), HttpFetchError> {
    let enc = encoding.trim();
    if enc.is_empty() || enc == "identity" {
        return Ok((raw, false));
    }
    let read_capped = |mut decoder: Box<dyn Read>| -> io::Result<(Vec<u8>, bool)> {
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        let mut truncated = false;
        loop {
            let n = decoder.read(&mut buf)?;
            if n == 0 {
                break;
            }
            let remaining = max_decoded_bytes.saturating_sub(out.len());
            if remaining == 0 {
                truncated = true;
                break;
            }
            if n > remaining {
                out.extend_from_slice(&buf[..remaining]);
                truncated = true;
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        Ok((out, truncated))
    };
    if enc.contains("gzip") {
        let dec = GzDecoder::new(io::Cursor::new(&raw));
        return read_capped(Box::new(dec))
            .map_err(|err| HttpFetchError::Network(format!("gzip decode failed: {err}")));
    }
    if enc.contains("deflate") {
        let zlib = ZlibDecoder::new(io::Cursor::new(&raw));
        if let Ok(res) = read_capped(Box::new(zlib)) {
            return Ok(res);
        }
        let raw_deflate = DeflateDecoder::new(io::Cursor::new(&raw));
        return read_capped(Box::new(raw_deflate))
            .map_err(|err| HttpFetchError::Network(format!("deflate decode failed: {err}")));
    }
    Ok((raw, false))
}

pub(super) fn single_http_roundtrip<S: Read + Write, T>(
    mut stream: S,
    wire_request: &[u8],
    cancel: &CancelToken,
    receive: &mut impl FnMut(&ResponseHeaders, &mut dyn Read, bool) -> Result<T, HttpFetchError>,
) -> Result<(ResponseHeaders, Option<T>), HttpFetchError> {
    if let Err(err) = stream.write_all(wire_request).and_then(|()| stream.flush()) {
        return Err(if cancel.is_cancelled() {
            HttpFetchError::Cancelled
        } else {
            HttpFetchError::Network(format!("request write failed: {err}"))
        });
    }
    let mut reader = BufReader::new(stream);
    let headers = read_response_headers(&mut reader).map_err(|err| {
        if cancel.is_cancelled() {
            HttpFetchError::Cancelled
        } else {
            HttpFetchError::Network(format!("response header read failed: {err}"))
        }
    })?;
    if redirects(&headers) {
        return Ok((headers, None));
    }
    let head = crate::engine::provider_wire::Http1ResponseHead {
        status: headers.status,
        chunked: headers.chunked,
        content_length: headers.content_length,
        retry_after_secs: None,
        response_meta: Default::default(),
    };
    let mut body = Http1BodyReader::new(reader, &head);
    let result = receive(&headers, &mut body, false)?;
    Ok((headers, Some(result)))
}

pub(super) fn redirects(headers: &ResponseHeaders) -> bool {
    matches!(headers.status, 301 | 302 | 303 | 307 | 308) && headers.location.is_some()
}

pub(super) fn read_shared_public_page(
    config: &WebToolConfig,
    url: &str,
    cancel: &CancelToken,
) -> Result<PublicWebRead<(ResponseHeaders, Vec<u8>, bool)>, HttpFetchError> {
    #[cfg(target_os = "linux")]
    {
        use base64::Engine;
        use tofu_resource_fabric::network::public_page::PublicPage;
        use tofu_resource_fabric::network::relay_socket;

        let Some(egress) = &config.home_resources else {
            return Ok(PublicWebRead::Unavailable);
        };
        let Some(page) = PublicPage::parse(url) else {
            return Ok(PublicWebRead::Unavailable);
        };
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let Ok(stream) = relay_socket::connect(&egress.data_dir, config.timeout) else {
            return Ok(PublicWebRead::Unavailable);
        };
        let Ok(cancel_stream) = stream.try_clone() else {
            return Ok(PublicWebRead::Unavailable);
        };
        let _guard = cancel.on_cancel(move || {
            let _ = cancel_stream.shutdown(Shutdown::Both);
        });
        let reply = relay_socket::request_with_review(stream, egress.owner, &page);
        if cancel.is_cancelled() {
            return Err(HttpFetchError::Cancelled);
        }
        let reply = match reply {
            Ok(PublicWebRead::Response(reply)) if (200..600).contains(&reply.status) => reply,
            Ok(PublicWebRead::ApprovalRequired { review }) => {
                return Ok(PublicWebRead::ApprovalRequired { review })
            }
            _ => return Ok(PublicWebRead::Unavailable),
        };
        let mut body = match base64::engine::general_purpose::STANDARD.decode(reply.body_b64) {
            Ok(body) => body,
            Err(_) => return Ok(PublicWebRead::Unavailable),
        };
        let truncated = reply.truncated || body.len() > config.max_body_bytes;
        body.truncate(config.max_body_bytes);
        let headers = ResponseHeaders {
            status: reply.status,
            location: reply.location,
            content_type: reply.content_type,
            content_encoding: String::new(),
            chunked: false,
            content_length: Some(body.len() as u64),
            etag: String::new(),
            last_modified: String::new(),
        };
        Ok(PublicWebRead::Response((headers, body, truncated)))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (config, url, cancel);
        Ok(PublicWebRead::Unavailable)
    }
}

/// Execute a pure-Rust HTTP/HTTPS GET or POST request with SSRF protection,
/// redirect handling, gzip/deflate decoding, and immediate `CancelToken` abort.
pub(super) struct ProxyConfig {
    pub(super) parsed: ParsedHttpUrl,
    pub(super) authorization: Option<String>,
}

pub(super) fn parse_proxy(raw: &str) -> Result<ProxyConfig, HttpFetchError> {
    let url = url::Url::parse(raw)
        .map_err(|err| HttpFetchError::Refused(format!("invalid proxy URL: {err}")))?;
    if url.scheme() != "http" {
        return Err(HttpFetchError::Refused(
            "HTTP proxy URL must use the http:// scheme".into(),
        ));
    }
    let host = url
        .host_str()
        .ok_or_else(|| HttpFetchError::Refused("proxy URL has no host".into()))?;
    let port = url
        .port_or_known_default()
        .ok_or_else(|| HttpFetchError::Refused("proxy URL has no port".into()))?;
    let parsed = ParsedHttpUrl::parse(&format!("http://{host}:{port}"))
        .map_err(|err| HttpFetchError::Refused(format!("invalid proxy URL: {err:?}")))?;
    let authorization = if url.username().is_empty() && url.password().is_none() {
        None
    } else {
        let credentials = format!(
            "{}:{}",
            tofu_search_native::pyurl::unquote(url.username()),
            tofu_search_native::pyurl::unquote(url.password().unwrap_or_default())
        );
        Some(format!(
            "Basic {}",
            base64::engine::general_purpose::STANDARD.encode(credentials.as_bytes())
        ))
    };
    Ok(ProxyConfig {
        parsed,
        authorization,
    })
}

pub(super) fn connect_http_hop(
    parsed: &ParsedHttpUrl,
    proxy: Option<&ParsedHttpUrl>,
    allow_private: bool,
    timeout: Duration,
) -> Result<TcpStream, HttpFetchError> {
    // Validate SSRF policy on initial request AND every redirect target!
    let target_addrs = if proxy.is_some() {
        if !allow_private && is_forbidden_hostname(&parsed.host) {
            return Err(HttpFetchError::Refused(format!(
                "URL host {:?} is blocked by SSRF policy",
                parsed.host
            )));
        }
        if let Ok(ip) = parsed.host.parse::<IpAddr>() {
            if !allow_private && is_forbidden_ip(ip) {
                return Err(HttpFetchError::Refused(format!(
                    "URL target IP {ip} is blocked by SSRF policy"
                )));
            }
        }
        Vec::new()
    } else {
        resolve_checked_addrs(parsed, allow_private)?
    };

    if let Some(p) = proxy {
        let proxy_addrs: Vec<SocketAddr> = (p.host.as_str(), p.port)
            .to_socket_addrs()
            .map_err(|err| HttpFetchError::Network(format!("proxy DNS failed: {err}")))?
            .collect();
        connect_first(&proxy_addrs, timeout)
    } else {
        connect_first(&target_addrs, timeout)
    }
}

pub(super) fn connect_first(
    addrs: &[SocketAddr],
    timeout: Duration,
) -> Result<TcpStream, HttpFetchError> {
    let mut last_err = None;
    for addr in addrs {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = Some(err),
        }
    }
    Err(HttpFetchError::Network(format!(
        "TCP connect failed: {}",
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no addresses".into())
    )))
}

// ── Pure-Rust HTML extraction & search result helpers ───────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;

    struct InfiniteRepeatingStream {
        prefix: Vec<u8>,
        prefix_pos: usize,
        pattern: Vec<u8>,
        pattern_pos: usize,
        bytes_read: Arc<AtomicUsize>,
    }

    impl InfiniteRepeatingStream {
        fn new(prefix: &[u8], pattern: &[u8], bytes_read: Arc<AtomicUsize>) -> Self {
            Self {
                prefix: prefix.to_vec(),
                prefix_pos: 0,
                pattern: pattern.to_vec(),
                pattern_pos: 0,
                bytes_read,
            }
        }
    }

    impl Read for InfiniteRepeatingStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.prefix_pos < self.prefix.len() {
                let n = buf.len().min(self.prefix.len() - self.prefix_pos);
                buf[..n].copy_from_slice(&self.prefix[self.prefix_pos..self.prefix_pos + n]);
                self.prefix_pos += n;
                self.bytes_read.fetch_add(n, Ordering::Relaxed);
                return Ok(n);
            }
            for slot in buf.iter_mut() {
                *slot = self.pattern[self.pattern_pos];
                self.pattern_pos = (self.pattern_pos + 1) % self.pattern.len();
            }
            self.bytes_read.fetch_add(buf.len(), Ordering::Relaxed);
            Ok(buf.len())
        }
    }

    impl Write for InfiniteRepeatingStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FiniteStream {
        data: Vec<u8>,
        pos: usize,
    }

    impl Read for FiniteStream {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    impl Write for FiniteStream {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn http_wire_rejects_unbounded_headers_100_flood_and_chunked_streams() {
        for (prefix, pattern) in [
            (&b""[..], &b"a"[..]),
            (&b"HTTP/1.1 200 OK\r\nX-Big: "[..], &b"a"[..]),
            (&b""[..], &b"HTTP/1.1 100 Continue\r\n\r\n"[..]),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let mut reader = BufReader::new(InfiniteRepeatingStream::new(
                prefix,
                pattern,
                Arc::clone(&count),
            ));
            let err = read_response_headers(&mut reader)
                .err()
                .expect("unbounded response headers must fail");
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(
                count.load(Ordering::Relaxed) <= MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        let cancel = CancelToken::new();
        for (prefix, pattern) in [
            (
                &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;"[..],
                &b"a"[..],
            ),
            (
                &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n"[..],
                &b"X-Trailer: a\r\n"[..],
            ),
            (
                &b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n"[..],
                &b"\r\n"[..],
            ),
        ] {
            let count = Arc::new(AtomicUsize::new(0));
            let stream = InfiniteRepeatingStream::new(prefix, pattern, Arc::clone(&count));
            let res = single_http_roundtrip(
                stream,
                b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
                &cancel,
                &mut |_hdrs, body, _| {
                    let mut buf = [0u8; 16];
                    body.read(&mut buf)
                        .map_err(|err| HttpFetchError::Network(err.to_string()))
                },
            );
            assert!(res.is_err(), "unbounded chunked roundtrip must fail");
            assert!(
                count.load(Ordering::Relaxed) <= prefix.len() + MAX_HEADER_BYTES + 8192,
                "read too many bytes: {}",
                count.load(Ordering::Relaxed)
            );
        }

        // CONNECT response retains its 16 KiB MAX_HEAD ceiling.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local_addr");
        let server = thread::spawn(move || {
            let (mut sock, _) = listener.accept().expect("accept");
            let mut req = [0u8; 256];
            let _ = sock.read(&mut req);
            let chunk = [b'a'; 1024];
            for _ in 0..32 {
                if sock.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        let mut client = TcpStream::connect(addr).expect("connect");
        let err = establish_connect_tunnel(&mut client, "example.com:443", None, &cancel)
            .expect_err("oversized CONNECT reply must fail");
        assert!(
            matches!(&err, HttpFetchError::Network(msg) if msg.contains("exceeded bound")),
            "unexpected CONNECT error: {err:?}"
        );
        drop(client);
        server.join().expect("server thread");
    }

    #[test]
    fn http_wire_content_length_and_legitimate_framing() {
        for raw in [
            "HTTP/1.1 200 OK\r\nContent-Length: 10, 20\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n",
        ] {
            let Some(err) = read_response_headers(&mut io::Cursor::new(raw.as_bytes())).err()
            else {
                panic!("expected failure for {raw:?}");
            };
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }

        let headers = read_response_headers(&mut io::Cursor::new(
            &b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5, 5\r\nContent-Length: 5\r\n\r\n"[..],
        ))
        .expect("100 Continue + identical Content-Length succeeds");
        assert_eq!(headers.status, 200);
        assert_eq!(headers.content_length, Some(5));

        // Transfer-Encoding: chunked wins over valid Content-Length and streams trailers cleanly.
        let cancel = CancelToken::new();
        let stream = FiniteStream {
            data: b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Length: 2\r\n\r\n5\r\nhello\r\n0\r\nX-Trailer: ok\r\n\r\n".to_vec(),
            pos: 0,
        };
        let (hdrs, body) = single_http_roundtrip(
            stream,
            b"GET / HTTP/1.1\r\nHost: example.com\r\n\r\n",
            &cancel,
            &mut |_h, reader, _| {
                let mut text = String::new();
                reader
                    .read_to_string(&mut text)
                    .map_err(|err| HttpFetchError::Network(err.to_string()))?;
                Ok(text)
            },
        )
        .expect("legitimate chunked roundtrip succeeds");
        assert_eq!(hdrs.status, 200);
        assert!(hdrs.chunked);
        assert_eq!(hdrs.content_length, None);
        assert_eq!(body.as_deref(), Some("hello"));

        // Exact MAX_HEADER_BYTES succeeds; MAX_HEADER_BYTES + 1 fails.
        let head_prefix = b"HTTP/1.1 200 OK\r\nX-Pad: ";
        let head_suffix = b"\r\n\r\n";
        let mut exact = Vec::with_capacity(MAX_HEADER_BYTES + 1);
        exact.extend_from_slice(head_prefix);
        exact.resize(MAX_HEADER_BYTES - head_suffix.len(), b'x');
        exact.extend_from_slice(head_suffix);
        assert_eq!(
            read_response_headers(&mut io::Cursor::new(&exact))
                .expect("exact head")
                .status,
            200
        );
        exact.insert(head_prefix.len(), b'x');
        let err = read_response_headers(&mut io::Cursor::new(&exact))
            .err()
            .expect("head + 1 must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }
}
