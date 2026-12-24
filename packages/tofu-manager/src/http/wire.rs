use crate::fingerprint::SUPERVISOR_VERSION;
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;

pub(super) const MAX_REQUEST_BODY: usize = 1024 * 1024;

pub(super) struct Request {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: BTreeMap<String, String>,
    pub(super) body: Vec<u8>,
    pub(super) version: String,
    pub(super) raw_target: String,
}

pub(super) fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => out.push(b' '),
            b'%' if index + 2 < bytes.len() => {
                match <[u8; 1] as hex::FromHex>::from_hex(&bytes[index + 1..index + 3]) {
                    Ok([byte]) => {
                        out.push(byte);
                        index += 2;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            byte => out.push(byte),
        }
        index += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(super) fn read_request(stream: &TcpStream) -> Result<Request, String> {
    read_request_from(stream.try_clone().map_err(|e| e.to_string())?)
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    remaining: &mut usize,
    buf: &mut String,
) -> Result<usize, String> {
    buf.clear();
    let limit = (*remaining).saturating_add(1) as u64;
    let read = (&mut *reader)
        .take(limit)
        .read_line(buf)
        .map_err(|e| e.to_string())?;
    if read > *remaining {
        return Err("request header too large".into());
    }
    *remaining -= read;
    Ok(read)
}

fn read_request_from<R: Read>(stream: R) -> Result<Request, String> {
    let mut reader = BufReader::new(stream);
    let mut remaining = MAX_REQUEST_BODY;
    let mut line = String::new();
    read_bounded_line(&mut reader, &mut remaining, &mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().ok_or("empty request")?.to_owned();
    let target = parts.next().ok_or("no request target")?.to_owned();
    let version = parts.next().unwrap_or("HTTP/1.0").to_owned();
    let mut length = 0usize;
    let mut header = String::new();
    loop {
        if read_bounded_line(&mut reader, &mut remaining, &mut header)? == 0 {
            break;
        }
        let header = header.trim_end();
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; length.min(MAX_REQUEST_BODY)];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    let (path, query_text) = target.split_once('?').unwrap_or((&target, ""));
    let mut query = BTreeMap::new();
    for pair in query_text.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        query
            .entry(percent_decode(key))
            .or_insert_with(|| percent_decode(value));
    }
    let trimmed = path.trim_end_matches('/');
    Ok(Request {
        method,
        path: if trimmed.is_empty() {
            "/".into()
        } else {
            trimmed.to_owned()
        },
        query,
        body,
        version,
        raw_target: target,
    })
}

pub(super) fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        202 => "Accepted",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        409 => "Conflict",
        _ => "Error",
    }
}

pub(super) fn send_json(stream: &mut TcpStream, status: u16, payload: &Value) {
    let body = payload.to_string();
    let head = format!(
        "HTTP/1.0 {status} {}\r\nServer: TofuSupervisor/{SUPERVISOR_VERSION} tofu-manager\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        reason_phrase(status),
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body.as_bytes());
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct CountingReader {
        prefix: Vec<u8>,
        prefix_pos: usize,
        repeat: Vec<u8>,
        repeat_pos: usize,
        max_bytes: usize,
        bytes_read: Arc<AtomicUsize>,
    }

    impl CountingReader {
        fn new(
            prefix: impl Into<Vec<u8>>,
            repeat: impl Into<Vec<u8>>,
            max_bytes: usize,
        ) -> (Self, Arc<AtomicUsize>) {
            let bytes_read = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    prefix: prefix.into(),
                    prefix_pos: 0,
                    repeat: repeat.into(),
                    repeat_pos: 0,
                    max_bytes,
                    bytes_read: Arc::clone(&bytes_read),
                },
                bytes_read,
            )
        }
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let already = self.bytes_read.load(Ordering::Relaxed);
            if already >= self.max_bytes {
                return Ok(0);
            }
            let cap = buf.len().min(self.max_bytes - already);
            let mut written = 0;
            if self.prefix_pos < self.prefix.len() {
                let take = cap.min(self.prefix.len() - self.prefix_pos);
                buf[..take].copy_from_slice(&self.prefix[self.prefix_pos..self.prefix_pos + take]);
                self.prefix_pos += take;
                written += take;
            }
            if !self.repeat.is_empty() {
                while written < cap {
                    let take = (cap - written).min(self.repeat.len() - self.repeat_pos);
                    buf[written..written + take]
                        .copy_from_slice(&self.repeat[self.repeat_pos..self.repeat_pos + take]);
                    self.repeat_pos = (self.repeat_pos + take) % self.repeat.len();
                    written += take;
                }
            }
            self.bytes_read.fetch_add(written, Ordering::Relaxed);
            Ok(written)
        }
    }

    #[test]
    fn read_request_rejects_oversized_request_line_without_unbounded_read() {
        let total = MAX_REQUEST_BODY * 8;
        let (reader, bytes_read) = CountingReader::new(b"GET /".to_vec(), b"a".to_vec(), total);
        let err = match read_request_from(reader) {
            Ok(_) => panic!("oversized request line must be rejected"),
            Err(err) => err,
        };
        assert!(!err.is_empty());
        let buf_cap = BufReader::new(io::empty()).capacity();
        let read = bytes_read.load(Ordering::Relaxed);
        assert!(
            read <= MAX_REQUEST_BODY + 1 + buf_cap,
            "read too many bytes for oversized request line: {read} (limit {MAX_REQUEST_BODY})"
        );
    }

    #[test]
    fn read_request_rejects_oversized_cumulative_headers_without_unbounded_read() {
        let total = MAX_REQUEST_BODY * 8;
        let line = format!("X-Pad: {}\r\n", "b".repeat(1024));
        let (reader, bytes_read) = CountingReader::new(
            b"GET /health HTTP/1.1\r\n".to_vec(),
            line.into_bytes(),
            total,
        );
        let err = match read_request_from(reader) {
            Ok(_) => panic!("oversized cumulative headers must be rejected"),
            Err(err) => err,
        };
        assert!(!err.is_empty());
        let buf_cap = BufReader::new(io::empty()).capacity();
        let read = bytes_read.load(Ordering::Relaxed);
        assert!(
            read <= MAX_REQUEST_BODY + 1 + buf_cap,
            "read too many bytes for oversized headers: {read} (limit {MAX_REQUEST_BODY})"
        );
    }

    #[test]
    fn read_request_accepts_head_at_exact_limit_and_rejects_one_byte_over() {
        let body = b"hello";
        let req_line = "POST /status?ok=1 HTTP/1.1\r\n";
        let cl = format!("Content-Length: {}\r\n", body.len());
        let pad_prefix = "X-Pad: ";
        let pad_suffix = "\r\n";
        let terminator = "\r\n";
        let fixed =
            req_line.len() + cl.len() + pad_prefix.len() + pad_suffix.len() + terminator.len();
        let pad_len = MAX_REQUEST_BODY - fixed;

        let mut exact = Vec::with_capacity(MAX_REQUEST_BODY + body.len());
        exact.extend_from_slice(req_line.as_bytes());
        exact.extend_from_slice(cl.as_bytes());
        exact.extend_from_slice(pad_prefix.as_bytes());
        exact.resize(exact.len() + pad_len, b'z');
        exact.extend_from_slice(pad_suffix.as_bytes());
        exact.extend_from_slice(terminator.as_bytes());
        assert_eq!(exact.len(), MAX_REQUEST_BODY);
        exact.extend_from_slice(body);

        let parsed = match read_request_from(exact.as_slice()) {
            Ok(req) => req,
            Err(err) => panic!("exact-limit request head must succeed: {err}"),
        };
        assert_eq!(parsed.method, "POST");
        assert_eq!(parsed.path, "/status");
        assert_eq!(parsed.query.get("ok").map(String::as_str), Some("1"));
        assert_eq!(parsed.body, body);

        let mut over = Vec::with_capacity(MAX_REQUEST_BODY + 1 + body.len());
        over.extend_from_slice(req_line.as_bytes());
        over.extend_from_slice(cl.as_bytes());
        over.extend_from_slice(pad_prefix.as_bytes());
        over.resize(over.len() + pad_len + 1, b'z');
        over.extend_from_slice(pad_suffix.as_bytes());
        over.extend_from_slice(terminator.as_bytes());
        assert_eq!(over.len(), MAX_REQUEST_BODY + 1);
        over.extend_from_slice(body);

        assert!(
            read_request_from(over.as_slice()).is_err(),
            "request head one byte over MAX_REQUEST_BODY must be rejected"
        );
    }
}
