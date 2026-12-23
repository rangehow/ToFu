//! Pure-std, zero-unsafe RFC 9112 HTTP/1.1 response head and body framing.
//!
//! Single canonical framing owner shared across `tofu-core-rs`, `tofu-core-utils`,
//! `tofu-cli`, `tofu-manager`, `tofu-node`, and `tofu-xtask` so every HTTP/1.1
//! client enforces identical framing invariants:
//! - Bounded line and header-block reading (no unbounded memory growth, tolerates
//!   obs-text bytes in header values without panicking).
//! - Skips all `1xx` interim responses except `101 Switching Protocols`.
//! - Rejects malformed, signed (`+`), or conflicting duplicate `Content-Length` headers.
//! - Gives `Transfer-Encoding: chunked` precedence over `Content-Length` per RFC 9112 §6.3.
//! - Strict streaming `Http1BodyReader` rejecting signed chunk sizes, arithmetic overflow,
//!   malformed chunk terminators, unbounded trailers, and premature EOF (`UnexpectedEof`).

use std::io::{self, BufRead, Read};

/// Maximum total bytes admitted across an HTTP/1.1 response header or trailer block.
pub const MAX_HTTP1_HEADER_BYTES: usize = 64 * 1024;
/// Maximum number of header fields admitted in a single HTTP/1.1 response head.
pub const MAX_HTTP1_HEADERS: usize = 256;
/// Exact byte length of an RFC 9112 CRLF line terminator (`\r\n`).
const HTTP1_CRLF_BYTES: usize = 2;

fn read_http_line_raw_bounded<R: BufRead + ?Sized>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Vec<u8>> {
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
                "HTTP header line exceeded maximum length",
            ));
        }
        let scan_len = available.len().min(remaining);
        let (take, found_nl) = match available[..scan_len].iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None if available.len() > remaining => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP header line exceeded maximum length",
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
    Ok(raw)
}

/// Read a single LF-terminated UTF-8 HTTP/1.1 line from `reader` into `out`
/// (appending, like [`BufRead::read_line`]), returning the number of bytes
/// appended or `Ok(0)` on immediate EOF.
///
/// Retries on [`io::ErrorKind::Interrupted`], validates UTF-8 once after
/// collecting the complete line, leaves `out` unmodified on error, and never
/// buffers or consumes more than `max_bytes` bytes.
pub fn read_http_line_bounded<R: BufRead + ?Sized>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let raw = read_http_line_raw_bounded(reader, max_bytes)?;
    if raw.is_empty() {
        return Ok(0);
    }
    let text =
        String::from_utf8(raw).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    let len = text.len();
    out.push_str(&text);
    Ok(len)
}

/// Like [`read_http_line_bounded`], but decodes non-UTF-8 RFC 9110 `obs-text`
/// header bytes lossily instead of rejecting the header block.
pub fn read_http_line_bounded_lossy<R: BufRead + ?Sized>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> io::Result<usize> {
    let raw = read_http_line_raw_bounded(reader, max_bytes)?;
    if raw.is_empty() {
        return Ok(0);
    }
    let len = raw.len();
    out.push_str(&String::from_utf8_lossy(&raw));
    Ok(len)
}

/// Validate and merge an RFC 9110 §8.6 `Content-Length` header value into `slot`.
///
/// Supports comma-separated identical values (e.g. `Content-Length: 42, 42`),
/// rejects empty values, signed tokens (`+5`), non-ASCII digits, overflow, and
/// conflicting values across multiple `Content-Length` headers.
pub fn merge_content_length_header(slot: &mut Option<u64>, raw: &str) -> io::Result<()> {
    let mut saw_part = false;
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() || !token.bytes().all(|b| b.is_ascii_digit()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP Content-Length header: {raw:?}"),
            ));
        }
        let parsed = token.parse::<u64>().map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("HTTP Content-Length overflow: {raw:?}"),
            )
        })?;
        saw_part = true;
        match *slot {
            Some(existing) if existing != parsed => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("conflicting HTTP Content-Length headers: {existing} vs {parsed}"),
                ));
            }
            None => *slot = Some(parsed),
            Some(_) => {}
        }
    }
    if !saw_part {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "empty HTTP Content-Length header",
        ));
    }
    Ok(())
}

/// Return `true` when an RFC 9112 `Transfer-Encoding` header value lists the
/// `chunked` transfer coding as a comma-separated token (ASCII case-insensitive).
pub fn header_has_chunked_transfer_encoding(value: &str) -> bool {
    value
        .split(',')
        .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
}

/// Parse an RFC 9112 chunk-size line (`1*HEXDIG [chunk-ext]`) strictly,
/// rejecting empty strings, leading `+` signs, non-hex characters, and `usize` overflow.
pub fn parse_chunk_size_hex(line: &str) -> io::Result<usize> {
    let hex_token = line
        .trim_end_matches(['\r', '\n'])
        .split(';')
        .next()
        .unwrap_or("")
        .trim();
    if hex_token.is_empty() || !hex_token.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid HTTP chunk size: {hex_token:?}"),
        ));
    }
    usize::from_str_radix(hex_token, 16).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("HTTP chunk size overflow: {hex_token:?}"),
        )
    })
}

/// Parsed HTTP/1.x response status line, framing flags, connection semantics,
/// and raw header pairs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Http1ResponseHead {
    pub status: u16,
    pub is_http10: bool,
    pub chunked: bool,
    pub content_length: Option<u64>,
    pub connection_close: bool,
    pub headers: Vec<(String, String)>,
}

impl Http1ResponseHead {
    /// Return the first header value whose name matches `target` ASCII case-insensitively.
    pub fn header(&self, target: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(target))
            .map(|(_, value)| value.as_str())
    }
}

/// Read an HTTP/1.x response status line and header block from `reader`,
/// skipping any `1xx` interim responses other than `101 Switching Protocols`,
/// without consuming any body bytes past the `\r\n\r\n` boundary.
pub fn read_http1_response_head<R: BufRead>(
    reader: &mut R,
    max_header_bytes: usize,
) -> io::Result<Http1ResponseHead> {
    let mut remaining = max_header_bytes;
    loop {
        let mut status_line = String::new();
        let read = read_http_line_bounded_lossy(reader, &mut status_line, remaining)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP response status line",
            ));
        }
        remaining = remaining.checked_sub(read).ok_or_else(|| {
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
        let is_http10 = version == "HTTP/1.0";
        let status: u16 = parts
            .next()
            .filter(|code| code.len() == 3 && code.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid HTTP status code: {trimmed}"),
                )
            })?;

        let mut chunked = false;
        let mut content_length: Option<u64> = None;
        let mut saw_close = false;
        let mut saw_keep_alive = false;
        let mut headers = Vec::new();
        let mut header_count = 0usize;

        loop {
            let mut line = String::new();
            let n = read_http_line_bounded_lossy(reader, &mut line, remaining)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before end of HTTP response headers",
                ));
            }
            remaining = remaining.checked_sub(n).ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "HTTP response headers exceeded maximum length",
                )
            })?;
            let header = line.trim_end_matches(['\r', '\n']);
            if header.is_empty() {
                break;
            }
            header_count += 1;
            if header_count > MAX_HTTP1_HEADERS {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "too many HTTP response headers",
                ));
            }
            if let Some((name, value)) = header.split_once(':') {
                let name = name.trim();
                let value = value.trim();
                if name.eq_ignore_ascii_case("transfer-encoding") {
                    if header_has_chunked_transfer_encoding(value) {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("content-length") {
                    merge_content_length_header(&mut content_length, value)?;
                } else if name.eq_ignore_ascii_case("connection")
                    || name.eq_ignore_ascii_case("proxy-connection")
                {
                    for token in value.split(',') {
                        let t = token.trim();
                        if t.eq_ignore_ascii_case("close") {
                            saw_close = true;
                        } else if t.eq_ignore_ascii_case("keep-alive") {
                            saw_keep_alive = true;
                        }
                    }
                }
                headers.push((name.to_owned(), value.to_owned()));
            }
        }

        if (100..200).contains(&status) && status != 101 {
            continue;
        }

        let connection_close = saw_close || (is_http10 && !saw_keep_alive);
        return Ok(Http1ResponseHead {
            status,
            is_http10,
            chunked,
            // RFC 9112 §6.3: Transfer-Encoding overrides Content-Length.
            content_length: if chunked { None } else { content_length },
            connection_close,
            headers,
        });
    }
}

enum BodyFraming {
    Chunked {
        remaining_in_chunk: usize,
        need_crlf: bool,
        eof: bool,
    },
    ContentLength(u64),
    CloseDelimited,
}

/// Incremental RFC 9112 HTTP/1.1 body reader decoding `Transfer-Encoding: chunked`,
/// `Content-Length`, or close-delimited bodies without waiting for EOF.
pub struct Http1BodyReader<R: BufRead> {
    reader: R,
    framing: BodyFraming,
    line_buf: String,
    max_trailer_bytes: usize,
}

/// Consume one RFC 9112 chunk terminator (`\r\n` or bare `\n`) without reading
/// more than 2 bytes.
pub fn consume_crlf_into<R: BufRead>(reader: &mut R, line_buf: &mut String) -> io::Result<()> {
    line_buf.clear();
    let n = read_http_line_bounded(reader, line_buf, HTTP1_CRLF_BYTES)?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "chunked HTTP body truncated before chunk terminator",
        ));
    }
    if line_buf != "\r\n" && line_buf != "\n" {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "malformed HTTP chunk terminator",
        ));
    }
    Ok(())
}

fn consume_trailers_into<R: BufRead>(
    reader: &mut R,
    line_buf: &mut String,
    max_trailer_bytes: usize,
) -> io::Result<()> {
    let mut remaining = max_trailer_bytes;
    loop {
        line_buf.clear();
        let n = read_http_line_bounded(reader, line_buf, remaining)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "chunked HTTP body truncated before trailer terminator",
            ));
        }
        remaining = remaining.checked_sub(n).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "HTTP chunk trailers exceeded maximum length",
            )
        })?;
        if line_buf == "\r\n" || line_buf == "\n" {
            return Ok(());
        }
    }
}

impl<R: BufRead> Http1BodyReader<R> {
    /// Construct a body reader from framing metadata (`chunked` takes precedence
    /// over `content_length` per RFC 9112 §6.3).
    pub fn from_framing(reader: R, chunked: bool, content_length: Option<u64>) -> Self {
        let framing = if chunked {
            BodyFraming::Chunked {
                remaining_in_chunk: 0,
                need_crlf: false,
                eof: false,
            }
        } else if let Some(len) = content_length {
            BodyFraming::ContentLength(len)
        } else {
            BodyFraming::CloseDelimited
        };
        Self {
            reader,
            framing,
            line_buf: String::new(),
            max_trailer_bytes: MAX_HTTP1_HEADER_BYTES,
        }
    }

    /// Construct a body reader from a parsed [`Http1ResponseHead`].
    pub fn from_head(reader: R, head: &Http1ResponseHead) -> Self {
        Self::from_framing(reader, head.chunked, head.content_length)
    }

    /// Construct a body reader specifically for `Transfer-Encoding: chunked`.
    pub fn chunked(reader: R) -> Self {
        Self::from_framing(reader, true, None)
    }

    /// Override the maximum chunk-size / trailer header byte budget for callers
    /// with a narrower protocol header bound.
    pub fn with_max_header_bytes(mut self, max_bytes: usize) -> Self {
        self.max_trailer_bytes = max_bytes;
        self
    }

    /// Return `true` when the framed body has cleanly reached EOF and the
    /// underlying keep-alive connection can be reused.
    pub fn is_reusable_eof(&self) -> bool {
        matches!(
            self.framing,
            BodyFraming::ContentLength(0) | BodyFraming::Chunked { eof: true, .. }
        )
    }

    /// Recover the underlying `BufRead` stream (for example, to return a
    /// keep-alive connection to a pool).
    pub fn into_inner(self) -> R {
        self.reader
    }
}

impl<R: BufRead> Read for Http1BodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let reader = &mut self.reader;
        let line_buf = &mut self.line_buf;
        let max_trailer_bytes = self.max_trailer_bytes;
        match &mut self.framing {
            BodyFraming::CloseDelimited => reader.read(buf),
            BodyFraming::ContentLength(remaining) => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let limit = usize::try_from(*remaining)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                let n = reader.read(&mut buf[..limit])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Content-Length body truncated",
                    ));
                }
                *remaining -= n as u64;
                Ok(n)
            }
            BodyFraming::Chunked {
                remaining_in_chunk,
                need_crlf,
                eof,
            } => {
                if *eof {
                    return Ok(0);
                }
                if *remaining_in_chunk == 0 {
                    if *need_crlf {
                        *need_crlf = false;
                        consume_crlf_into(reader, line_buf)?;
                    }
                    line_buf.clear();
                    let n = read_http_line_bounded(reader, line_buf, max_trailer_bytes)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "chunked HTTP body truncated before next chunk size",
                        ));
                    }
                    let size = parse_chunk_size_hex(line_buf)?;
                    if size == 0 {
                        consume_trailers_into(reader, line_buf, max_trailer_bytes)?;
                        *eof = true;
                        return Ok(0);
                    }
                    *remaining_in_chunk = size;
                    *need_crlf = true;
                }
                let limit = (*remaining_in_chunk).min(buf.len());
                let n = reader.read(&mut buf[..limit])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "chunked HTTP body truncated mid-chunk",
                    ));
                }
                *remaining_in_chunk -= n;
                Ok(n)
            }
        }
    }
}

/// Read an entire HTTP/1.1 body from `body_reader`, optionally enforcing an
/// upper byte bound (`max_bytes`) and tolerating TLS EOF without `close_notify`
/// on close-delimited streams when `tolerate_close_delimited_tls_eof` is `true`.
pub fn read_http1_body_bounded<R: BufRead>(
    mut body_reader: Http1BodyReader<R>,
    max_bytes: Option<usize>,
    tolerate_close_delimited_tls_eof: bool,
) -> io::Result<Vec<u8>> {
    let is_close_delimited = matches!(body_reader.framing, BodyFraming::CloseDelimited);
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        match body_reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(limit) = max_bytes {
                    if out.len().saturating_add(n) > limit {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("HTTP response body exceeds maximum size of {limit} bytes"),
                        ));
                    }
                }
                out.extend_from_slice(&buf[..n]);
            }
            Err(err)
                if tolerate_close_delimited_tls_eof
                    && is_close_delimited
                    && err.kind() == io::ErrorKind::UnexpectedEof =>
            {
                break;
            }
            Err(err) => return Err(err),
        }
    }
    Ok(out)
}

/// Decode an in-memory `Transfer-Encoding: chunked` payload using [`Http1BodyReader`],
/// optionally enforcing `max_bytes`.
pub fn decode_chunked_bounded(raw: &[u8], max_bytes: Option<usize>) -> io::Result<Vec<u8>> {
    let reader = Http1BodyReader::chunked(io::Cursor::new(raw));
    read_http1_body_bounded(reader, max_bytes, false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_head_skips_1xx_enforces_te_over_cl_and_rejects_conflicts() {
        let wire = concat!(
            "HTTP/1.1 100 Continue\r\n\r\n",
            "HTTP/1.1 103 Early Hints\r\nLink: </a.css>; rel=preload\r\n\r\n",
            "HTTP/1.1 200 OK\r\n",
            "Content-Length: 5, 5\r\n",
            "Transfer-Encoding: gzip, chunked\r\n",
            "X-Test: hello\r\n\r\n",
            "body"
        );
        let mut cursor = io::Cursor::new(wire.as_bytes());
        let head = read_http1_response_head(&mut cursor, MAX_HTTP1_HEADER_BYTES).expect("head");
        assert_eq!(head.status, 200);
        assert!(head.chunked);
        assert_eq!(head.content_length, None);
        assert_eq!(head.header("x-test"), Some("hello"));
        let mut rest = String::new();
        cursor.read_to_string(&mut rest).expect("rest");
        assert_eq!(rest, "body");

        // Conflicting and malformed Content-Length headers fail closed.
        for bad in [
            "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 20\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: +5\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: abc\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: \r\n\r\n",
        ] {
            let mut c = io::Cursor::new(bad.as_bytes());
            let err = read_http1_response_head(&mut c, MAX_HTTP1_HEADER_BYTES).expect_err(bad);
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        }
    }

    #[test]
    fn chunked_decoder_handles_split_utf8_extensions_trailers_and_rejects_smuggling() {
        // Multi-byte UTF-8 "中文" split mid-codepoint across two chunks + extension + trailer.
        let zh = "中文".as_bytes();
        let mut wire = Vec::new();
        wire.extend_from_slice(b"2;ext=1\r\n");
        wire.extend_from_slice(&zh[..2]);
        wire.extend_from_slice(b"\r\n4\r\n");
        wire.extend_from_slice(&zh[2..]);
        wire.extend_from_slice(b"\r\n0\r\nX-Trailer: ok\r\n\r\n");

        let decoded = decode_chunked_bounded(&wire, Some(16)).expect("decode");
        assert_eq!(String::from_utf8(decoded).expect("utf8"), "中文");

        // Exceeds cap fails cleanly.
        let err = decode_chunked_bounded(&wire, Some(5)).expect_err("cap");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        // Signed hex chunk size (+5), overflow (FFFFFFFFFFFFFFFF), garbage terminator,
        // and missing 0-terminator all fail closed instead of panicking or truncating.
        for bad in [
            &b"+5\r\nhello\r\n0\r\n\r\n"[..],
            &b"FFFFFFFFFFFFFFFF\r\nabc\r\n0\r\n\r\n"[..],
            &b"5\r\nhelloXX0\r\n\r\n"[..],
            &b"5\r\nhello\r\n"[..],
            &b"5\r\nhel"[..],
            &b"0\r\n"[..],
            &b"garbage"[..],
        ] {
            assert!(
                decode_chunked_bounded(bad, Some(1024)).is_err(),
                "must reject malformed chunked payload: {bad:?}"
            );
        }
    }

    #[test]
    fn content_length_body_reader_rejects_truncation_and_tracks_reusable_eof() {
        let mut reader =
            Http1BodyReader::from_framing(io::Cursor::new(&b"abc"[..]), false, Some(5));
        let mut buf = Vec::new();
        let err = reader.read_to_end(&mut buf).expect_err("truncated CL");
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        assert!(!reader.is_reusable_eof());

        let mut ok_reader =
            Http1BodyReader::from_framing(io::Cursor::new(&b"abcdeEXTRA"[..]), false, Some(5));
        let mut out = Vec::new();
        ok_reader.read_to_end(&mut out).expect("exact CL");
        assert_eq!(out, b"abcde");
        assert!(ok_reader.is_reusable_eof());
    }
}
