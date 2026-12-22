//! Bounded loopback HTTP/1.1 client for supervisor and health probes.
//!
//! Talks directly over TCP without consulting ambient HTTP proxy variables,
//! matching the loopback-isolation invariant of `tofu_db._loopback` and
//! `tofu_manager::probe`.

use serde_json::{json, Value};
use std::fmt;
use std::io::{self, BufRead, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const MAX_HEADER_OVERHEAD: usize = 32 * 1024;

#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: u16,
    pub json: Value,
    pub raw_body: String,
    pub peer_addr: SocketAddr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    Connect(String),
    Io(String),
    Protocol(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::Connect(msg) => write!(f, "connection failed: {msg}"),
            HttpError::Io(msg) => write!(f, "I/O error: {msg}"),
            HttpError::Protocol(msg) => write!(f, "HTTP protocol error: {msg}"),
        }
    }
}

impl std::error::Error for HttpError {}

/// Read a single `\n`-terminated line (or until EOF) of at most `max_bytes`
/// bytes into `out`, appending to `out` to match [`BufRead::read_line`].
///
/// Consumes at most `max_bytes + 1` bytes from `reader`. If more than
/// `max_bytes` bytes are read before `\n` or EOF, returns
/// [`io::ErrorKind::InvalidData`] (`"line exceeds maximum length"`) before
/// UTF-8 decoding so a multi-byte UTF-8 sequence split at the boundary is
/// reported as oversize rather than invalid UTF-8. Returns `Ok(0)` at EOF
/// without modifying `out`.
pub(crate) fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let mut buf = Vec::new();
    reader
        .by_ref()
        .take((max_bytes as u64).saturating_add(1))
        .read_until(b'\n', &mut buf)?;
    if buf.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "line exceeds maximum length",
        ));
    }
    if buf.is_empty() {
        return Ok(0);
    }
    let text = String::from_utf8(buf).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("stream did not contain valid UTF-8: {err}"),
        )
    })?;
    let len = text.len();
    out.push_str(&text);
    Ok(len)
}

/// RFC 3986 percent-encoding for URL query values.
pub fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let unreserved = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if unreserved {
            out.push(byte as char);
        } else {
            out.push('%');
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

fn decode_chunked(
    mut body: &[u8],
    max_response_bytes: Option<usize>,
) -> Result<Vec<u8>, HttpError> {
    let mut out = Vec::new();
    loop {
        let line_end = body
            .windows(2)
            .position(|window| window == b"\r\n")
            .ok_or_else(|| HttpError::Protocol("malformed chunked body".into()))?;
        let size_text = String::from_utf8_lossy(&body[..line_end]);
        let size = usize::from_str_radix(size_text.split(';').next().unwrap_or("").trim(), 16)
            .map_err(|_| HttpError::Protocol("malformed chunk size".into()))?;
        body = &body[line_end + 2..];
        if size == 0 {
            return Ok(out);
        }
        if body.len() < size {
            return Err(HttpError::Protocol("truncated chunked body".into()));
        }
        if let Some(limit) = max_response_bytes {
            if out.len().saturating_add(size) > limit {
                return Err(HttpError::Protocol(format!(
                    "response exceeds {limit} bytes"
                )));
            }
        }
        out.extend_from_slice(&body[..size]);
        body = body.get(size + 2..).unwrap_or(&[]);
    }
}

#[derive(Clone, Copy)]
enum RequestTimeout {
    PerOperation(Duration),
    Deadline(Instant),
}

impl RequestTimeout {
    fn from_seconds(seconds: f64) -> Self {
        Self::PerOperation(Duration::from_secs_f64(seconds.clamp(0.05, 3600.0)))
    }

    fn remaining(self) -> io::Result<Duration> {
        match self {
            Self::PerOperation(duration) => Ok(duration),
            Self::Deadline(deadline) => deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "HTTP request deadline expired")
                }),
        }
    }
}

/// Each individual socket operation spends only the time remaining in an
/// absolute deadline. Requests with per-operation timeouts keep those fixed.
struct RequestStream {
    socket: TcpStream,
    timeout: RequestTimeout,
}

impl Read for RequestStream {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if let RequestTimeout::Deadline(_) = self.timeout {
            self.socket
                .set_read_timeout(Some(self.timeout.remaining()?))?;
        }
        self.socket.read(buffer)
    }
}

impl Write for RequestStream {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        if let RequestTimeout::Deadline(_) = self.timeout {
            self.socket
                .set_write_timeout(Some(self.timeout.remaining()?))?;
        }
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

fn connect_host(host: &str, port: u16, timeout: RequestTimeout) -> Result<TcpStream, HttpError> {
    let addrs: Vec<_> = (host, port)
        .to_socket_addrs()
        .map_err(|err| HttpError::Connect(format!("{host}:{port}: {err}")))?
        .collect();
    if addrs.is_empty() {
        return Err(HttpError::Connect(format!(
            "{host}:{port}: resolved to no addresses"
        )));
    }
    let mut last_err = String::new();
    for addr in addrs {
        let remaining = timeout
            .remaining()
            .map_err(|err| HttpError::Connect(err.to_string()))?;
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok(stream),
            Err(err) => last_err = format!("{addr}: {err}"),
        }
    }
    Err(HttpError::Connect(last_err))
}

/// Perform one bounded HTTP/1.1 request and parse a JSON payload.
pub fn request_json(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    request_json_with_headers(host, port, method, path, body, &[], timeout_secs)
}

/// As [`request_json`], with extra request headers (for example a bearer
/// token). `Host`, `Accept`, `Content-Type`, `Content-Length` and `Connection`
/// stay owned by this client and are never overridden.
#[allow(clippy::too_many_arguments)]
pub fn request_json_with_headers(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, String)],
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    request_json_with_headers_and_limit(
        host,
        port,
        method,
        path,
        body,
        headers,
        RequestTimeout::from_seconds(timeout_secs),
        Some(MAX_RESPONSE_BYTES),
    )
}

/// Unbounded variant of [`request_json_with_headers`] for operator inspection
/// endpoints (such as `tofu inspect-conversation`) whose legitimate loopback
/// transcript responses may exceed the 4 MiB health/control probe cap.
#[allow(clippy::too_many_arguments)]
pub fn request_json_with_headers_unbounded(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, String)],
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    request_json_with_headers_and_limit(
        host,
        port,
        method,
        path,
        body,
        headers,
        RequestTimeout::from_seconds(timeout_secs),
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn request_json_with_headers_and_limit(
    host: &str,
    port: u16,
    method: &str,
    path: &str,
    body: Option<&Value>,
    headers: &[(&str, String)],
    timeout: RequestTimeout,
    max_response_bytes: Option<usize>,
) -> Result<HttpResponse, HttpError> {
    let socket = connect_host(host, port, timeout)?;
    let peer_addr = socket
        .peer_addr()
        .map_err(|err| HttpError::Io(err.to_string()))?;
    let _ = socket.set_nodelay(true);
    if let RequestTimeout::PerOperation(duration) = timeout {
        socket
            .set_read_timeout(Some(duration))
            .map_err(|err| HttpError::Io(err.to_string()))?;
        socket
            .set_write_timeout(Some(duration))
            .map_err(|err| HttpError::Io(err.to_string()))?;
    }
    let mut stream = RequestStream { socket, timeout };

    let host_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };

    let encoded_body = body.map(|value| value.to_string().into_bytes());
    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(bytes) = &encoded_body {
        request.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        ));
    }
    for (name, value) in headers {
        let reserved = name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("accept")
            || name.eq_ignore_ascii_case("content-type")
            || name.eq_ignore_ascii_case("content-length")
            || name.eq_ignore_ascii_case("connection");
        if reserved || value.contains(['\r', '\n']) {
            continue;
        }
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .map_err(|err| HttpError::Io(err.to_string()))?;
    if let Some(bytes) = &encoded_body {
        stream
            .write_all(bytes)
            .map_err(|err| HttpError::Io(err.to_string()))?;
    }
    stream
        .flush()
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    let mut parsed_header: Option<(usize, bool, Option<usize>)> = None;
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&buf[..read]);
                if let Some(limit) = max_response_bytes {
                    if raw.len() > limit + MAX_HEADER_OVERHEAD {
                        return Err(HttpError::Protocol(format!(
                            "response exceeds {limit} bytes"
                        )));
                    }
                }
                if parsed_header.is_none() {
                    if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&raw[..end]);
                        let mut is_chunked = false;
                        let mut content_len = None;
                        for line in head.lines().skip(1) {
                            if let Some((name, value)) = line.split_once(':') {
                                if name.trim().eq_ignore_ascii_case("transfer-encoding")
                                    && value.to_ascii_lowercase().contains("chunked")
                                {
                                    is_chunked = true;
                                } else if name.trim().eq_ignore_ascii_case("content-length") {
                                    content_len = value.trim().parse::<usize>().ok();
                                }
                            }
                        }
                        parsed_header = Some((end, is_chunked, content_len));
                    }
                }
                if let Some((end, is_chunked, content_len)) = parsed_header {
                    let body_slice = &raw[end + 4..];
                    if let Some(expected) = content_len {
                        if !is_chunked && body_slice.len() >= expected {
                            break;
                        }
                    } else if is_chunked && decode_chunked(body_slice, max_response_bytes).is_ok() {
                        break;
                    }
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {
                break;
            }
            Err(err) => return Err(HttpError::Io(err.to_string())),
        }
    }

    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| HttpError::Protocol("response missing header terminator".into()))?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| HttpError::Protocol("response missing HTTP status code".into()))?;

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }

    let mut body_bytes = raw[header_end + 4..].to_vec();
    if chunked {
        body_bytes = decode_chunked(&body_bytes, max_response_bytes)?;
    } else if let Some(expected_len) = content_length {
        if body_bytes.len() > expected_len {
            body_bytes.truncate(expected_len);
        }
    }
    if let Some(limit) = max_response_bytes {
        if body_bytes.len() > limit {
            return Err(HttpError::Protocol(format!(
                "response body exceeds {limit} bytes"
            )));
        }
    }

    let raw_body = String::from_utf8_lossy(&body_bytes).into_owned();
    let trimmed = raw_body.trim();
    let json = if trimmed.is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Object(mut map)) => {
                if !(200..300).contains(&status) {
                    map.entry("httpStatus".to_owned())
                        .or_insert_with(|| json!(status));
                }
                Value::Object(map)
            }
            Ok(other) => json!({
                "ok": (200..300).contains(&status),
                "httpStatus": status,
                "value": other,
            }),
            Err(err) => json!({
                "ok": false,
                "httpStatus": status,
                "message": format!("HTTP {status} returned non-JSON body: {err}"),
            }),
        }
    };

    Ok(HttpResponse {
        status,
        json,
        raw_body,
        peer_addr,
    })
}

pub fn get_json(
    host: &str,
    port: u16,
    path: &str,
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    request_json(host, port, "GET", path, None, timeout_secs)
}

pub(crate) fn get_json_before(
    host: &str,
    port: u16,
    path: &str,
    deadline: Instant,
) -> Result<HttpResponse, HttpError> {
    request_json_with_headers_and_limit(
        host,
        port,
        "GET",
        path,
        None,
        &[],
        RequestTimeout::Deadline(deadline),
        Some(MAX_RESPONSE_BYTES),
    )
}

pub fn post_json(
    host: &str,
    port: u16,
    path: &str,
    body: &Value,
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    request_json(host, port, "POST", path, Some(body), timeout_secs)
}

/// Perform one bounded HTTP/1.1 GET and return `(status, raw_body_bytes)` without JSON parsing.
pub fn get_raw(
    host: &str,
    port: u16,
    path: &str,
    timeout_secs: f64,
) -> Result<(u16, Vec<u8>), HttpError> {
    let duration = Duration::from_secs_f64(timeout_secs.clamp(0.05, 3600.0));
    let mut stream = connect_host(host, port, RequestTimeout::PerOperation(duration))?;
    let _ = stream.set_nodelay(true);
    stream
        .set_read_timeout(Some(duration))
        .map_err(|err| HttpError::Io(err.to_string()))?;
    stream
        .set_write_timeout(Some(duration))
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let host_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: */*\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|err| HttpError::Io(err.to_string()))?;
    stream
        .flush()
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(read) => {
                raw.extend_from_slice(&buf[..read]);
                if raw.len() > MAX_RESPONSE_BYTES + MAX_HEADER_OVERHEAD {
                    return Err(HttpError::Protocol(format!(
                        "response exceeds {MAX_RESPONSE_BYTES} bytes"
                    )));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !raw.is_empty() => {
                break;
            }
            Err(err) => return Err(HttpError::Io(err.to_string())),
        }
    }

    let header_end = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| HttpError::Protocol("response missing header terminator".into()))?;
    let head = String::from_utf8_lossy(&raw[..header_end]);
    let status: u16 = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| HttpError::Protocol("response missing HTTP status code".into()))?;

    let mut chunked = false;
    let mut content_length: Option<usize> = None;
    for line in head.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && value.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            } else if name.trim().eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().ok();
            }
        }
    }

    let mut body_bytes = raw[header_end + 4..].to_vec();
    if chunked {
        body_bytes = decode_chunked(&body_bytes, Some(MAX_RESPONSE_BYTES))?;
    } else if let Some(expected_len) = content_length {
        if body_bytes.len() > expected_len {
            body_bytes.truncate(expected_len);
        }
    }
    Ok((status, body_bytes))
}

struct ChunkedBodyReader<R: std::io::BufRead> {
    inner: R,
    remaining: usize,
    eof: bool,
}

impl<R: std::io::BufRead> ChunkedBodyReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            remaining: 0,
            eof: false,
        }
    }

    fn read_chunk_header(&mut self) -> std::io::Result<usize> {
        let mut line = String::new();
        loop {
            line.clear();
            let n = read_line_bounded(&mut self.inner, &mut line, MAX_HEADER_OVERHEAD)?;
            if n == 0 {
                self.eof = true;
                return Ok(0);
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let size_hex = trimmed.split(';').next().unwrap_or("").trim();
            let size = usize::from_str_radix(size_hex, 16).map_err(|_| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "invalid chunk size")
            })?;
            if size == 0 {
                self.eof = true;
            }
            return Ok(size);
        }
    }
}

impl<R: std::io::BufRead> Read for ChunkedBodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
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
            return Ok(0);
        }
        self.remaining -= n;
        if self.remaining == 0 {
            // Consume trailing CRLF after each chunk payload.
            let mut crlf = [0u8; 2];
            let _ = self.inner.read_exact(&mut crlf);
        }
        Ok(n)
    }
}

fn set_remaining_read_timeout(
    reader: &mut std::io::BufReader<TcpStream>,
    deadline: Instant,
    phase: &str,
) -> Result<(), HttpError> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(HttpError::Io(format!("SSE {phase} timed out")));
    }
    reader
        .get_mut()
        .set_read_timeout(Some(remaining))
        .map_err(|err| HttpError::Io(err.to_string()))
}

fn read_line_before_deadline(
    reader: &mut std::io::BufReader<TcpStream>,
    deadline: Instant,
    phase: &str,
    out: &mut String,
    remaining_bytes: &mut usize,
) -> Result<usize, HttpError> {
    let mut raw = Vec::new();
    loop {
        if reader.buffer().is_empty() {
            set_remaining_read_timeout(reader, deadline, phase)?;
        }
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(HttpError::Io(err.to_string())),
        };
        if available.is_empty() {
            break;
        }
        let newline = available.iter().position(|&b| b == b'\n');
        let take = newline.map_or(available.len(), |idx| idx + 1);
        if take > *remaining_bytes {
            return Err(HttpError::Protocol(format!(
                "SSE response headers exceed {MAX_HEADER_OVERHEAD} bytes"
            )));
        }
        raw.extend_from_slice(&available[..take]);
        *remaining_bytes -= take;
        reader.consume(take);
        if newline.is_some() {
            break;
        }
    }
    let len = raw.len();
    let text = String::from_utf8(raw)
        .map_err(|_| HttpError::Protocol("SSE response header is not valid UTF-8".into()))?;
    out.push_str(&text);
    Ok(len)
}

/// Stream Server-Sent Events (`text/event-stream`) line-by-line over loopback HTTP/1.1
/// with transparent `Transfer-Encoding: chunked` support and zero whole-stream buffering.
///
/// Calls `on_event(event_type, data)` for every complete SSE frame; returning `false`
/// closes the stream cleanly.
pub fn stream_sse(
    host: &str,
    port: u16,
    path: &str,
    headers: &[(&str, String)],
    connect_timeout_secs: f64,
    mut on_event: impl FnMut(&str, &str) -> bool,
) -> Result<(), HttpError> {
    use std::io::BufReader;

    let clamped_secs = if connect_timeout_secs.is_finite() {
        connect_timeout_secs.clamp(0.1, 300.0)
    } else {
        0.1
    };
    let connect_dur = Duration::from_secs_f64(clamped_secs);
    let mut stream = connect_host(host, port, RequestTimeout::PerOperation(connect_dur))?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_write_timeout(Some(connect_dur));
    let handshake_deadline = Instant::now() + connect_dur;
    stream
        .set_read_timeout(Some(connect_dur))
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let host_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let mut request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAccept: text/event-stream\r\nConnection: close\r\n"
    );
    for (name, value) in headers {
        let reserved = name.eq_ignore_ascii_case("host")
            || name.eq_ignore_ascii_case("accept")
            || name.eq_ignore_ascii_case("connection");
        if reserved || value.contains(['\r', '\n']) {
            continue;
        }
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");

    stream
        .write_all(request.as_bytes())
        .map_err(|err| HttpError::Io(err.to_string()))?;
    stream
        .flush()
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let mut reader = BufReader::new(stream);
    let mut header_budget = MAX_HEADER_OVERHEAD;
    let mut status_line = String::new();
    read_line_before_deadline(
        &mut reader,
        handshake_deadline,
        "handshake",
        &mut status_line,
        &mut header_budget,
    )?;
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|c| c.parse().ok())
        .ok_or_else(|| HttpError::Protocol("SSE response missing HTTP status code".into()))?;

    let mut chunked = false;
    let mut saw_terminator = false;
    loop {
        let mut line = String::new();
        let n = read_line_before_deadline(
            &mut reader,
            handshake_deadline,
            "handshake",
            &mut line,
            &mut header_budget,
        )?;
        if n == 0 {
            break;
        }
        if line == "\r\n" || line == "\n" {
            saw_terminator = true;
            break;
        }
        if let Some((name, val)) = line.split_once(':') {
            if name.trim().eq_ignore_ascii_case("transfer-encoding")
                && val.to_ascii_lowercase().contains("chunked")
            {
                chunked = true;
            }
        }
    }
    if !saw_terminator {
        return Err(HttpError::Protocol(
            "SSE response ended before header terminator".into(),
        ));
    }

    if !(200..300).contains(&status) {
        let mut raw_body = Vec::new();
        while raw_body.len() < MAX_RESPONSE_BYTES {
            if reader.buffer().is_empty()
                && set_remaining_read_timeout(&mut reader, handshake_deadline, "error body")
                    .is_err()
            {
                break;
            }
            match reader.fill_buf() {
                Ok([]) => break,
                Ok(buf) => {
                    let take = buf.len().min(MAX_RESPONSE_BYTES - raw_body.len());
                    raw_body.extend_from_slice(&buf[..take]);
                    reader.consume(take);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let err_body = String::from_utf8_lossy(&raw_body);
        return Err(HttpError::Protocol(format!(
            "HTTP {status}: {}",
            err_body.trim()
        )));
    }

    // Streaming SSE stays open indefinitely between heartbeats once the
    // HTTP handshake completes with a 2xx status.
    reader
        .get_mut()
        .set_read_timeout(None)
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let mut line_reader: Box<dyn BufRead> = if chunked {
        Box::new(BufReader::new(ChunkedBodyReader::new(reader)))
    } else {
        Box::new(reader)
    };

    let mut event_name = String::new();
    let mut data_lines: Vec<String> = Vec::new();
    let mut data_bytes: usize = 0;
    let mut line = String::new();
    loop {
        line.clear();
        let n =
            read_line_bounded(&mut line_reader, &mut line, MAX_RESPONSE_BYTES).map_err(|err| {
                if err.kind() == io::ErrorKind::InvalidData {
                    HttpError::Protocol(err.to_string())
                } else {
                    HttpError::Io(err.to_string())
                }
            })?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if !data_lines.is_empty() {
                let ev = if event_name.is_empty() {
                    "message"
                } else {
                    event_name.as_str()
                };
                let joined = data_lines.join("\n");
                let keep_going = on_event(ev, &joined);
                event_name.clear();
                data_lines.clear();
                data_bytes = 0;
                if !keep_going {
                    break;
                }
            } else {
                event_name.clear();
            }
            continue;
        }
        if trimmed.starts_with(':') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("event:") {
            event_name = rest.trim().to_owned();
        } else if let Some(rest) = trimmed.strip_prefix("data:") {
            let payload = rest.strip_prefix(' ').unwrap_or(rest);
            let sep = usize::from(!data_lines.is_empty());
            data_bytes = data_bytes.saturating_add(sep).saturating_add(payload.len());
            if data_bytes > MAX_RESPONSE_BYTES {
                return Err(HttpError::Protocol(format!(
                    "SSE event data exceeds {MAX_RESPONSE_BYTES} bytes"
                )));
            }
            data_lines.push(payload.to_owned());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn percent_encode_preserves_unreserved_and_escapes_paths() {
        assert_eq!(
            percent_encode("/mnt/a b/ToFu+1"),
            "%2Fmnt%2Fa%20b%2FToFu%2B1"
        );
        assert_eq!(percent_encode("abc-123_4.5~"), "abc-123_4.5~");
    }

    #[test]
    fn decodes_chunked_json_response() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let reply = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                         b\r\n{\"ok\":true,\r\n\
                         b\r\n\"count\":42}\r\n\
                         0\r\n\r\n";
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let resp = get_json("127.0.0.1", port, "/status", 2.0).unwrap();
        handle.join().unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.json["ok"], json!(true));
        assert_eq!(resp.json["count"], json!(42));
    }

    #[test]
    fn json_request_deadline_covers_a_response_split_across_reads() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 512];
            assert!(stream.read(&mut request).unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\n{\"")
                .unwrap();
            for part in [b"ok".as_slice(), b"\":", b"true}"] {
                std::thread::sleep(Duration::from_millis(100));
                if stream.write_all(part).is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_millis(250);
        let result = get_json_before("127.0.0.1", port, "/status", deadline);
        handle.join().unwrap();
        assert!(matches!(result, Err(HttpError::Io(_))), "{result:?}");
    }

    #[test]
    fn preserves_http_status_on_error_json() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let body = r#"{"ok":false,"error":"projectPath not in allow-list"}"#;
            let reply = format!(
                "HTTP/1.0 403 Forbidden\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let resp = get_json("127.0.0.1", port, "/status", 2.0).unwrap();
        handle.join().unwrap();
        assert_eq!(resp.status, 403);
        assert_eq!(resp.json["ok"], json!(false));
        assert_eq!(resp.json["httpStatus"], json!(403));
        assert_eq!(resp.json["error"], json!("projectPath not in allow-list"));
    }

    #[test]
    fn unbounded_request_accepts_payloads_larger_than_probe_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let big = "a".repeat(MAX_RESPONSE_BYTES + 65_536);
        let body = format!(r#"{{"ok":true,"payload":"{big}"}}"#);
        let reply = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            stream.write_all(reply.as_bytes()).unwrap();
        });
        let resp = request_json_with_headers_unbounded(
            "127.0.0.1",
            port,
            "GET",
            "/inspect",
            None,
            &[],
            5.0,
        )
        .unwrap();
        handle.join().unwrap();
        assert_eq!(resp.status, 200);
        assert_eq!(resp.json["ok"], json!(true));
        assert_eq!(
            resp.json["payload"].as_str().unwrap().len(),
            MAX_RESPONSE_BYTES + 65_536
        );
    }

    #[test]
    fn stream_sse_times_out_when_handshake_stalls_or_trickles() {
        use std::sync::mpsc;

        // 1. Silent server never sends headers.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        let started = Instant::now();
        let err = stream_sse("127.0.0.1", port, "/events", &[], 0.2, |_, _| true)
            .expect_err("stalled SSE handshake must fail");
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        handle.join().unwrap();
        assert!(matches!(err, HttpError::Io(_)), "unexpected error: {err:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "handshake timeout took too long: {elapsed:?}"
        );

        // 2. Trickle server sends one header byte at a time without terminating.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n");
            let _ = stream.flush();
            while stop_rx.recv_timeout(Duration::from_millis(40)).is_err() {
                if stream.write_all(b"X").is_err() {
                    break;
                }
                let _ = stream.flush();
            }
        });
        let started = Instant::now();
        let err = stream_sse("127.0.0.1", port, "/events", &[], 0.2, |_, _| true)
            .expect_err("trickling SSE handshake must hit overall deadline");
        let elapsed = started.elapsed();
        let _ = stop_tx.send(());
        handle.join().unwrap();
        assert!(matches!(err, HttpError::Io(_)), "unexpected error: {err:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "trickle handshake took too long: {elapsed:?}"
        );
    }

    #[test]
    fn stream_sse_bounds_non_2xx_error_body_and_streams_after_200_headers() {
        use std::sync::mpsc;

        // 1. Non-2xx response with stalled body returns promptly with status.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let _ = stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\n\r\noverloaded");
            let _ = stream.flush();
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        let started = Instant::now();
        let err = stream_sse("127.0.0.1", port, "/events", &[], 0.2, |_, _| true)
            .expect_err("503 must return protocol error");
        let elapsed = started.elapsed();
        let _ = done_tx.send(());
        handle.join().unwrap();
        assert!(
            elapsed < Duration::from_secs(2),
            "non-2xx error body took too long: {elapsed:?}"
        );
        assert!(
            matches!(&err, HttpError::Protocol(msg) if msg.contains("HTTP 503") && msg.contains("overloaded")),
            "unexpected error: {err:?}"
        );

        // 2. Once 200 headers arrive, the read timeout is cleared so a delayed event succeeds.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n")
                .unwrap();
            stream.flush().unwrap();
            std::thread::sleep(Duration::from_millis(300));
            stream
                .write_all(b"event: ready\ndata: {\"ok\":true}\n\n")
                .unwrap();
            stream.flush().unwrap();
        });
        let mut received = Vec::new();
        stream_sse("127.0.0.1", port, "/events", &[], 0.15, |ev, data| {
            received.push((ev.to_owned(), data.to_owned()));
            false
        })
        .expect("SSE event after delayed heartbeat must succeed");
        handle.join().unwrap();
        assert_eq!(
            received,
            vec![("ready".to_owned(), "{\"ok\":true}".to_owned())]
        );
    }

    struct CountingReader {
        prefix: Vec<u8>,
        fill_byte: u8,
        fill_len: usize,
        suffix: Vec<u8>,
        pos: usize,
        consumed: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        scratch: [u8; 1024],
    }

    impl CountingReader {
        fn repeating(
            prefix: &[u8],
            fill_byte: u8,
            fill_len: usize,
            suffix: &[u8],
        ) -> (Self, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
            let consumed = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
            (
                Self {
                    prefix: prefix.to_vec(),
                    fill_byte,
                    fill_len,
                    suffix: suffix.to_vec(),
                    pos: 0,
                    consumed: std::sync::Arc::clone(&consumed),
                    scratch: [fill_byte; 1024],
                },
                consumed,
            )
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let avail = self.fill_buf()?;
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.consume(n);
            Ok(n)
        }
    }

    impl std::io::BufRead for CountingReader {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            let fill_end = self.prefix.len().saturating_add(self.fill_len);
            if self.pos < self.prefix.len() {
                Ok(&self.prefix[self.pos..])
            } else if self.pos < fill_end {
                let rem = (fill_end - self.pos).min(self.scratch.len());
                self.scratch[..rem].fill(self.fill_byte);
                Ok(&self.scratch[..rem])
            } else {
                let soff = self.pos - fill_end;
                if soff < self.suffix.len() {
                    Ok(&self.suffix[soff..])
                } else {
                    Ok(&[])
                }
            }
        }

        fn consume(&mut self, amt: usize) {
            self.pos = self.pos.saturating_add(amt);
            self.consumed
                .fetch_add(amt, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn w28_chunked_header_over_limit_is_rejected_without_overread() {
        let (reader, consumed) =
            CountingReader::repeating(b"", b'a', MAX_HEADER_OVERHEAD + 512, b"\r\n");
        let mut chunked = ChunkedBodyReader::new(reader);
        let mut buf = [0u8; 8];
        let err = chunked
            .read(&mut buf)
            .expect_err("oversized chunk header must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(
            consumed.load(std::sync::atomic::Ordering::Relaxed) <= MAX_HEADER_OVERHEAD + 1,
            "reader consumed {} bytes",
            consumed.load(std::sync::atomic::Ordering::Relaxed)
        );
    }

    #[test]
    fn w28_stream_sse_rejects_oversize_line_and_cumulative_data() {
        // 1. Single SSE line longer than MAX_RESPONSE_BYTES.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
            let _ = stream.write_all(b"data: ");
            let chunk = [b'a'; 8192];
            let mut rem = MAX_RESPONSE_BYTES;
            while rem > 0 {
                let n = rem.min(chunk.len());
                if stream.write_all(&chunk[..n]).is_err() {
                    return;
                }
                rem -= n;
            }
            let _ = stream.write_all(b"\n\n");
        });
        let mut called = false;
        let err = stream_sse("127.0.0.1", port, "/events", &[], 2.0, |_, _| {
            called = true;
            false
        })
        .expect_err("oversized single SSE line must fail");
        assert!(!called, "callback must not fire for oversized SSE line");
        assert!(
            matches!(err, HttpError::Protocol(_)),
            "expected protocol error, got {err:?}"
        );
        handle.join().unwrap();

        // 2. Cumulative multi-line `data:` event exceeding MAX_RESPONSE_BYTES.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
            let line = format!("data: {}\n", "b".repeat(1024));
            for _ in 0..4097 {
                if stream.write_all(line.as_bytes()).is_err() {
                    return;
                }
            }
            let _ = stream.write_all(b"\n");
        });
        let mut called = false;
        let err = stream_sse("127.0.0.1", port, "/events", &[], 2.0, |_, _| {
            called = true;
            false
        })
        .expect_err("cumulative oversized SSE data event must fail");
        assert!(!called, "callback must not fire for oversized SSE event");
        assert!(
            matches!(&err, HttpError::Protocol(msg) if msg.contains("exceeds")),
            "expected protocol size error, got {err:?}"
        );
        handle.join().unwrap();

        // 3. Separate events reset cumulative byte accounting after dispatch.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let payload_len = (MAX_RESPONSE_BYTES / 2) + 1024;
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut req = [0u8; 512];
            let _ = stream.read(&mut req);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n");
            let ev = format!("data: {}\n\n", "c".repeat(payload_len));
            stream.write_all(ev.as_bytes()).unwrap();
            stream.write_all(ev.as_bytes()).unwrap();
        });
        let mut sizes = Vec::new();
        stream_sse("127.0.0.1", port, "/events", &[], 2.0, |_, data| {
            sizes.push(data.len());
            true
        })
        .expect("consecutive events under MAX_RESPONSE_BYTES each must succeed");
        handle.join().unwrap();
        assert_eq!(sizes, vec![payload_len, payload_len]);
    }

    #[test]
    fn w28_read_line_bounded_enforces_limit_and_utf8_boundary() {
        use std::sync::atomic::Ordering;

        // Exact max_bytes (including newline) succeeds and appends to `out`.
        let (mut reader, consumed) = CountingReader::repeating(b"hell\nrest", 0, 0, b"");
        let mut out = "pre:".to_owned();
        assert_eq!(read_line_bounded(&mut reader, &mut out, 5).unwrap(), 5);
        assert_eq!(out, "pre:hell\n");
        assert_eq!(consumed.load(Ordering::Relaxed), 5);

        // Next line at EOF returns exact bytes, then 0 without modifying `out`.
        out.clear();
        assert_eq!(read_line_bounded(&mut reader, &mut out, 5).unwrap(), 4);
        assert_eq!(out, "rest");
        assert_eq!(read_line_bounded(&mut reader, &mut out, 5).unwrap(), 0);
        assert_eq!(out, "rest");

        // `max_bytes + 1` rejects without consuming past `max_bytes + 1`.
        let (mut reader, consumed) = CountingReader::repeating(b"", b'x', 4096, b"\n");
        out.clear();
        let err = read_line_bounded(&mut reader, &mut out, 16).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum length"), "{err}");
        assert_eq!(consumed.load(Ordering::Relaxed), 17);
        assert!(out.is_empty());

        // Multi-byte UTF-8 char split at the `max_bytes + 1` boundary reports
        // oversize rather than invalid UTF-8.
        let utf8_line = "abcde界\n"; // 5 ASCII + 3-byte '界' + 1-byte '\n'
        let (mut reader, consumed) = CountingReader::repeating(utf8_line.as_bytes(), 0, 0, b"");
        let err = read_line_bounded(&mut reader, &mut out, 5).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("exceeds maximum length"), "{err}");
        assert_eq!(consumed.load(Ordering::Relaxed), 6);

        // Invalid UTF-8 strictly within `max_bytes` still reports InvalidData.
        let (mut reader, _) = CountingReader::repeating(&[0xff, 0xfe, b'\n'], 0, 0, b"");
        let err = read_line_bounded(&mut reader, &mut out, 8).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("UTF-8"), "{err}");

        // `max_bytes == 0` returns Ok(0) at EOF and rejects any non-empty byte.
        let (mut empty, _) = CountingReader::repeating(b"", 0, 0, b"");
        assert_eq!(read_line_bounded(&mut empty, &mut out, 0).unwrap(), 0);
        let (mut one, consumed) = CountingReader::repeating(b"\n", 0, 0, b"");
        assert_eq!(
            read_line_bounded(&mut one, &mut out, 0).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(consumed.load(Ordering::Relaxed), 1);
    }
}
