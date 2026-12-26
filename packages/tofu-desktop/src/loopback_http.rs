//! Bounded loopback HTTP/1.1 JSON client for talking directly to the local
//! `tofu-manager` supervisor and `/api/ready` without consulting ambient proxies.

use serde_json::{json, Value};
use std::fmt;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_HEADER_OVERHEAD: usize = 32 * 1024;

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

fn map_http1_err(err: io::Error) -> HttpError {
    if matches!(
        err.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
    ) {
        HttpError::Protocol(err.to_string())
    } else {
        HttpError::Io(err.to_string())
    }
}

fn connect_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<(TcpStream, SocketAddr), HttpError> {
    let addrs: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|err| HttpError::Connect(format!("resolve {host}:{port}: {err}")))?
        .collect();
    if addrs.is_empty() {
        return Err(HttpError::Connect(format!(
            "no addresses resolved for {host}:{port}"
        )));
    }
    let deadline = Instant::now() + timeout;
    let mut last_err = None;
    for addr in addrs {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&addr, remaining) {
            Ok(stream) => return Ok((stream, addr)),
            Err(err) => last_err = Some(err),
        }
    }
    Err(HttpError::Connect(match last_err {
        Some(err) => format!("{host}:{port}: {err}"),
        None => format!("{host}:{port}: timed out"),
    }))
}

fn request_json(
    method: &str,
    host: &str,
    port: u16,
    path: &str,
    body: Option<&Value>,
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    let timeout = Duration::from_secs_f64(timeout_secs.clamp(0.1, 300.0));
    let (mut stream, peer_addr) = connect_with_timeout(host, port, timeout)?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let payload = body.map(|value| value.to_string()).unwrap_or_default();
    let host_header = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    let req = if body.is_some() {
        format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Content-Type: application/json\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n{payload}",
            payload.len()
        )
    } else {
        format!(
            "{method} {path} HTTP/1.1\r\n\
             Host: {host_header}\r\n\
             Connection: close\r\n\r\n"
        )
    };
    stream
        .write_all(req.as_bytes())
        .and_then(|()| stream.flush())
        .map_err(|err| HttpError::Io(err.to_string()))?;

    let mut reader = io::BufReader::new(stream);
    let head = tofu_bytes_util::http1::read_http1_response_head(&mut reader, MAX_HEADER_OVERHEAD)
        .map_err(map_http1_err)?;
    let body_reader = tofu_bytes_util::http1::Http1BodyReader::from_head(reader, &head);
    let bytes = tofu_bytes_util::http1::read_http1_body_bounded(
        body_reader,
        Some(MAX_RESPONSE_BYTES),
        true,
    )
    .map_err(map_http1_err)?;
    let raw_body = String::from_utf8_lossy(&bytes).into_owned();
    let parsed = serde_json::from_str::<Value>(&raw_body).unwrap_or_else(|_| json!({}));
    Ok(HttpResponse {
        status: head.status,
        json: parsed,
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
    request_json("GET", host, port, path, None, timeout_secs)
}

pub fn post_json(
    host: &str,
    port: u16,
    path: &str,
    body: &Value,
    timeout_secs: f64,
) -> Result<HttpResponse, HttpError> {
    request_json("POST", host, port, path, Some(body), timeout_secs)
}
