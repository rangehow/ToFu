//! Buffered and incremental streaming engine bindings for canonical requests,
//! sealed wire and the P4 parser.
//!
//! Entry points:
//! - Buffered: `prepare`, `decode`, and `WireProvider` (`ProviderPort`).
//! - Incremental streaming: `read_http1_head`, `Http1BodyReader`,
//!   `StreamingTransportPort`, `Http1LoopbackTransport`, `stream_decode`, and
//!   `StreamingWireProvider` (`ProviderPort`).
//!
//! Transport is explicitly injected: production bindings must use the shared
//! network authority in `docs/NETWORK.md`; this module never connects to
//! remote hosts or retries. `Http1LoopbackTransport` enforces loopback-only
//! socket addresses for local harnesses and tests.
//! Supports the text/tool history expressible by engine `Message` and the three
//! API-key wire protocols within canonical/wire's declared scope. No OAuth,
//! images or native reasoning-history replay is synthesized.
//!
//! `ProviderReport` preserves parser evidence and received bytes because engine
//! outcomes cannot represent every usage/refusal/error attribute. In particular
//! Raised has no partial text in the parser API; its bytes, not an invented
//! partial projection, are retained.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};

use serde_json::{json, Value};

use crate::canonical::{self, BodySpec};
use crate::route::RouteSpec;
use crate::stream::{self, FeedResult, IncrementalDelta, StreamOutcome, StreamParser};
use crate::wire::{self, Protocol, SealedRequest};

use super::cancel::{CancelGuard, CancelToken};
use super::ports::{ProviderPort, ProviderRequest, StreamItem};
use super::types::{ProviderOutcome, ToolCall};

pub struct RequestOptions<'a> {
    pub protocol: Protocol,
    pub route: RouteSpec<'a>,
    pub max_tokens: u64,
    pub temperature: Option<f64>,
    pub tools: Option<&'a [Value]>,
    pub reasoning: Option<&'a Value>,
}

pub struct PreparedRequest {
    pub sealed: SealedRequest,
    pub protocol: Protocol,
    pub model: String,
    pub max_tokens: i64,
}

pub fn prepare(
    request: &ProviderRequest,
    options: &RequestOptions<'_>,
) -> canonical::Result<PreparedRequest> {
    let max_tokens = i64::try_from(options.max_tokens).map_err(|_| {
        canonical::Error::Unsupported("max_tokens exceeds stream parser i64 range".into())
    })?;
    let messages: Vec<Value> = request
        .messages
        .iter()
        .map(|message| {
            let mut row = json!({"role": message.role.as_str(), "content": message.content});
            if !message.tool_calls.is_empty() {
                row["tool_calls"] = Value::Array(
                    message
                        .tool_calls
                        .iter()
                        .map(|call| {
                            json!({
                                "id": call.id, "type": "function",
                                "function": {"name": call.name, "arguments": call.arguments}
                            })
                        })
                        .collect(),
                );
            }
            if let Some(id) = &message.tool_call_id {
                row["tool_call_id"] = json!(id);
            }
            row
        })
        .collect();
    let body = canonical::build_body(
        &messages,
        &BodySpec {
            model: &request.model,
            max_tokens: options.max_tokens,
            temperature: options.temperature,
            tools: options.tools,
            inference_profile: options.route.inference_profile,
            reasoning: options.reasoning,
        },
    )?;
    let sealed = wire::prepare(body, options.protocol, &options.route)?;
    Ok(PreparedRequest {
        sealed,
        protocol: options.protocol,
        model: request.model.clone(),
        max_tokens,
    })
}

/// The transport must retain bytes received before a failure and must observe
/// cancellation while blocked. It owns policy, deadlines and response framing;
/// ambiguous delivery/read failures must never cause a blind resend.
pub trait TransportPort: Send + Sync {
    fn exchange(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> TransportResponse;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportFailure {
    Dropped(String),
    Cancelled,
    Internal(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct TransportResponse {
    /// None means no response headers arrived.
    pub status: Option<u16>,
    pub body: Vec<u8>,
    pub failure: Option<TransportFailure>,
}

/// Full evidence for hosts needing usage on failed/refused responses or exact
/// raised attributes (including learned limits). Not a credential-bearing request.
#[derive(Debug, Clone, PartialEq)]
pub struct ProviderReport {
    pub outcome: ProviderOutcome,
    pub parsed: Option<canonical::Result<StreamOutcome>>,
    pub response: TransportResponse,
}

fn map_parsed_outcome(
    parsed: &canonical::Result<StreamOutcome>,
    partial_text: String,
) -> ProviderOutcome {
    match parsed {
        Err(error) => ProviderOutcome::Internal {
            detail: error.to_string(),
        },
        Ok(StreamOutcome::Raised(raised)) => {
            let detail = raised.to_json().to_string();
            if raised.class == "ContentFilterError" {
                return ProviderOutcome::HttpError {
                    status: 450,
                    partial_text,
                    detail,
                };
            }
            if raised.class == "ModelRefusalError" {
                return ProviderOutcome::ContentFilter {
                    partial_text,
                    detail,
                };
            }
            match raised
                .status_code
                .and_then(|status| u16::try_from(status).ok())
            {
                Some(status) => ProviderOutcome::HttpError {
                    status,
                    detail,
                    partial_text,
                },
                None => ProviderOutcome::Internal { detail },
            }
        }
        Ok(StreamOutcome::Finished(done)) if done.state != "provider_finished" => {
            ProviderOutcome::Dropped {
                partial_text,
                detail: format!(
                    "{} (malformed frames: {})",
                    done.state, done.malformed_frame_count
                ),
            }
        }
        Ok(StreamOutcome::Finished(done)) if done.is_model_refusal() => {
            ProviderOutcome::ContentFilter {
                partial_text,
                detail: done
                    .model_refusal
                    .as_ref()
                    .map(Value::to_string)
                    .unwrap_or_else(|| "content_filter".into()),
            }
        }
        Ok(StreamOutcome::Finished(done)) => {
            let calls = done.message.get("tool_calls").and_then(Value::as_array);
            let tool_calls = calls
                .into_iter()
                .flatten()
                .map(|call| ToolCall {
                    id: call["id"].as_str().unwrap_or("").to_owned(),
                    name: call["function"]["name"].as_str().unwrap_or("").to_owned(),
                    arguments: call["function"]["arguments"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned(),
                })
                .collect();
            // Engine Message cannot replay provider-private reasoning or tool metadata.
            if !matches!(done.finish_reason(), "stop" | "tool_calls" | "length")
                || done
                    .message
                    .keys()
                    .any(|key| !["role", "content", "tool_calls"].contains(&key.as_str()))
                || calls.into_iter().flatten().any(|call| {
                    call.as_object().is_some_and(|map| {
                        map.keys()
                            .any(|key| !["id", "type", "function"].contains(&key.as_str()))
                    })
                })
            {
                ProviderOutcome::Internal {
                    detail: "unsupported engine replay metadata; inspect ProviderReport.parsed"
                        .into(),
                }
            } else {
                ProviderOutcome::Completed {
                    text: partial_text,
                    tool_calls,
                    finish_reason: done.finish_reason().to_owned(),
                    usage: Value::Object(done.usage.clone()),
                }
            }
        }
    }
}

pub fn decode(
    request: &PreparedRequest,
    response: TransportResponse,
    trace_id: &str,
) -> ProviderReport {
    let parsed = (response.status == Some(200)).then(|| {
        stream::parse_request(
            request.protocol,
            &request.model,
            Some(request.max_tokens),
            trace_id,
            &response.body,
        )
    });
    let partial_text = match &parsed {
        Some(Ok(StreamOutcome::Finished(done))) => done
            .message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    let outcome = match &response.failure {
        Some(TransportFailure::Cancelled) => ProviderOutcome::Cancelled { partial_text },
        Some(TransportFailure::Dropped(detail)) => ProviderOutcome::Dropped {
            partial_text,
            detail: detail.clone(),
        },
        Some(TransportFailure::Internal(detail)) => ProviderOutcome::Internal {
            detail: detail.clone(),
        },
        None => match response.status {
            Some(status) if status != 200 => ProviderOutcome::HttpError {
                status,
                partial_text: String::new(),
                detail: String::from_utf8_lossy(&response.body).into_owned(),
            },
            None => ProviderOutcome::Internal {
                detail: "transport returned neither status nor failure".into(),
            },
            Some(_) => {
                map_parsed_outcome(parsed.as_ref().expect("200 response parsed"), partial_text)
            }
        },
    };
    ProviderReport {
        outcome,
        parsed,
        response,
    }
}

/// Buffered adapter; the host supplies a request-scoped trace identity.
/// Use `exchange` when the full parser report is needed, not just engine policy.
pub struct WireProvider<'a, T> {
    /// The exact model admitted for this fixed route; no cross-provider fallback.
    pub model: &'a str,
    pub transport: T,
    pub options: RequestOptions<'a>,
    pub trace_id: String,
}

impl<T: TransportPort> WireProvider<'_, T> {
    pub fn exchange(
        &self,
        request: &ProviderRequest,
        cancel: &CancelToken,
    ) -> canonical::Result<ProviderReport> {
        if request.model != self.model {
            return Err(canonical::Error::Unsupported(
                "fixed-route provider cannot dispatch another model".into(),
            ));
        }
        let prepared = prepare(request, &self.options)?;
        let response = if cancel.is_cancelled() {
            TransportResponse {
                status: None,
                body: Vec::new(),
                failure: Some(TransportFailure::Cancelled),
            }
        } else {
            self.transport
                .exchange(&prepared.sealed, &self.trace_id, cancel)
        };
        let mut report = decode(&prepared, response, &self.trace_id);
        if cancel.is_cancelled() {
            let partial_text = match &report.parsed {
                Some(Ok(StreamOutcome::Finished(done))) => done
                    .message
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                _ => String::new(),
            };
            report.outcome = ProviderOutcome::Cancelled { partial_text };
        }
        Ok(report)
    }
}

impl<T: TransportPort> ProviderPort for WireProvider<'_, T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        let report = match self.exchange(request, cancel) {
            Ok(report) => report,
            Err(error) => {
                return ProviderOutcome::Internal {
                    detail: error.to_string(),
                }
            }
        };
        if let ProviderOutcome::Completed {
            text, tool_calls, ..
        } = &report.outcome
        {
            if !text.is_empty() {
                on_item(StreamItem::Text(text.clone()));
            }
            for call in tool_calls {
                if cancel.is_cancelled() {
                    return ProviderOutcome::Cancelled {
                        partial_text: text.clone(),
                    };
                }
                on_item(StreamItem::ToolCall(call.clone()));
            }
            if cancel.is_cancelled() {
                return ProviderOutcome::Cancelled {
                    partial_text: text.clone(),
                };
            }
        }
        report.outcome
    }
}

// ── Incremental HTTP/1.1 streaming transport and provider ────────────────────

/// Parsed HTTP/1.1 response status and framing metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Http1ResponseHead {
    pub status: u16,
    pub chunked: bool,
    pub content_length: Option<u64>,
}

/// Read an HTTP/1.1 response status line and headers (skipping any `100 Continue`
/// interim header blocks) without buffering body bytes past the header boundary.
pub fn read_http1_head<R: BufRead>(reader: &mut R) -> io::Result<Http1ResponseHead> {
    loop {
        let mut status_line = String::new();
        let read = reader.read_line(&mut status_line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed before HTTP response status line",
            ));
        }
        let trimmed = status_line.trim_end_matches(['\r', '\n']);
        let mut parts = trimmed.split_whitespace();
        let version = parts.next().unwrap_or("");
        if !version.starts_with("HTTP/1.") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid HTTP status line: {trimmed}"),
            ));
        }
        let status: u16 = parts
            .next()
            .and_then(|code| code.parse().ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid HTTP status code: {trimmed}"),
                )
            })?;
        let mut chunked = false;
        let mut content_length: Option<u64> = None;
        loop {
            let mut line = String::new();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "connection closed before end of HTTP response headers",
                ));
            }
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
                        .any(|token| token.trim().eq_ignore_ascii_case("chunked"))
                    {
                        chunked = true;
                    }
                } else if name.eq_ignore_ascii_case("content-length") {
                    let parsed = value.parse::<u64>().map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid Content-Length header: {value}"),
                        )
                    })?;
                    if let Some(prev) = content_length {
                        if prev != parsed {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "conflicting Content-Length headers",
                            ));
                        }
                    }
                    content_length = Some(parsed);
                }
            }
        }
        if status == 100 {
            continue;
        }
        return Ok(Http1ResponseHead {
            status,
            chunked,
            content_length: if chunked { None } else { content_length },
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

/// Incremental HTTP/1.1 body reader decoding `Transfer-Encoding: chunked`,
/// `Content-Length`, or close-delimited bodies without waiting for EOF.
pub struct Http1BodyReader<R: BufRead> {
    reader: R,
    framing: BodyFraming,
}

impl<R: BufRead> Http1BodyReader<R> {
    pub fn new(reader: R, head: &Http1ResponseHead) -> Self {
        let framing = if head.chunked {
            BodyFraming::Chunked {
                remaining_in_chunk: 0,
                need_crlf: false,
                eof: false,
            }
        } else if let Some(len) = head.content_length {
            BodyFraming::ContentLength(len)
        } else {
            BodyFraming::CloseDelimited
        };
        Self { reader, framing }
    }

    fn consume_crlf(&mut self) -> io::Result<()> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "chunked HTTP body truncated before chunk terminator",
            ));
        }
        if line != "\r\n" && line != "\n" {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "malformed HTTP chunk terminator",
            ));
        }
        Ok(())
    }

    fn consume_trailers(&mut self) -> io::Result<()> {
        loop {
            let mut line = String::new();
            let n = self.reader.read_line(&mut line)?;
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "chunked HTTP body truncated before trailer terminator",
                ));
            }
            if line == "\r\n" || line == "\n" {
                return Ok(());
            }
        }
    }
}

impl<R: BufRead> Read for Http1BodyReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        match &mut self.framing {
            BodyFraming::CloseDelimited => self.reader.read(buf),
            BodyFraming::ContentLength(remaining) => {
                if *remaining == 0 {
                    return Ok(0);
                }
                let limit = usize::try_from(*remaining)
                    .unwrap_or(usize::MAX)
                    .min(buf.len());
                let n = self.reader.read(&mut buf[..limit])?;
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
                        self.consume_crlf()?;
                    }
                    let mut size_line = String::new();
                    let n = self.reader.read_line(&mut size_line)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "chunked HTTP body truncated before next chunk size",
                        ));
                    }
                    let hex_token = size_line
                        .trim_end_matches(['\r', '\n'])
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .trim();
                    let size = usize::from_str_radix(hex_token, 16).map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("invalid HTTP chunk size: {hex_token:?}"),
                        )
                    })?;
                    if size == 0 {
                        self.consume_trailers()?;
                        if let BodyFraming::Chunked { eof, .. } = &mut self.framing {
                            *eof = true;
                        }
                        return Ok(0);
                    }
                    if let BodyFraming::Chunked {
                        remaining_in_chunk,
                        need_crlf,
                        ..
                    } = &mut self.framing
                    {
                        *remaining_in_chunk = size;
                        *need_crlf = true;
                    }
                }
                let remaining = match &mut self.framing {
                    BodyFraming::Chunked {
                        remaining_in_chunk, ..
                    } => remaining_in_chunk,
                    _ => unreachable!(),
                };
                let limit = (*remaining).min(buf.len());
                let n = self.reader.read(&mut buf[..limit])?;
                if n == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "chunked HTTP body truncated mid-chunk",
                    ));
                }
                *remaining -= n;
                Ok(n)
            }
        }
    }
}

/// An opened streaming HTTP response body ready for incremental reads.
pub struct StreamingHttpBody {
    pub status: u16,
    pub reader: Box<dyn Read + Send>,
}

/// Streaming transport port: opens one live response body without buffering to
/// EOF. Production callers inject the shared network authority (`docs/NETWORK.md`);
/// ambiguous delivery/read failures must never cause a blind resend.
pub trait StreamingTransportPort: Send + Sync {
    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure>;
}

struct GuardedReader<R> {
    inner: R,
    _guard: CancelGuard,
}

impl<R: Read> Read for GuardedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// Loopback-only HTTP/1.1 streaming transport for local harnesses and tests.
/// Refuses non-loopback targets so it can never bypass `docs/NETWORK.md`.
pub struct Http1LoopbackTransport {
    addr: SocketAddr,
}

impl Http1LoopbackTransport {
    pub fn new(addr: SocketAddr) -> Result<Self, TransportFailure> {
        if !addr.ip().is_loopback() {
            return Err(TransportFailure::Internal(
                "Http1LoopbackTransport accepts loopback addresses only".into(),
            ));
        }
        Ok(Self { addr })
    }
}

fn request_path_and_host(url: &str, fallback_addr: SocketAddr) -> (String, String) {
    let without_scheme = url
        .strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .unwrap_or(url);
    match without_scheme.find('/') {
        Some(idx) => {
            let host = &without_scheme[..idx];
            let path = &without_scheme[idx..];
            (
                path.to_owned(),
                if host.is_empty() {
                    fallback_addr.to_string()
                } else {
                    host.to_owned()
                },
            )
        }
        None => ("/".to_owned(), fallback_addr.to_string()),
    }
}

impl StreamingTransportPort for Http1LoopbackTransport {
    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let mut stream = TcpStream::connect(self.addr)
            .map_err(|err| TransportFailure::Dropped(format!("connect failed: {err}")))?;
        let _ = stream.set_nodelay(true);
        let cancel_socket = stream
            .try_clone()
            .map_err(|err| TransportFailure::Internal(format!("socket clone failed: {err}")))?;
        let guard = cancel.on_cancel(move || {
            let _ = cancel_socket.shutdown(Shutdown::Both);
        });
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let (path, host) = request_path_and_host(&request.url, self.addr);
        let mut wire = Vec::with_capacity(256 + request.payload.len());
        let _ = write!(
            wire,
            "POST {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
            request.payload.len()
        );
        let mut has_trace = false;
        for (name, value) in &request.headers {
            if name.eq_ignore_ascii_case("host")
                || name.eq_ignore_ascii_case("content-length")
                || name.eq_ignore_ascii_case("connection")
            {
                continue;
            }
            if name.eq_ignore_ascii_case("x-request-id") {
                has_trace = true;
            }
            let _ = write!(wire, "{name}: {value}\r\n");
        }
        if !has_trace && !trace_id.is_empty() {
            let _ = write!(wire, "X-Request-Id: {trace_id}\r\n");
        }
        wire.extend_from_slice(b"\r\n");
        wire.extend_from_slice(&request.payload);
        if let Err(err) = stream.write_all(&wire).and_then(|()| stream.flush()) {
            return Err(if cancel.is_cancelled() {
                TransportFailure::Cancelled
            } else {
                TransportFailure::Dropped(format!("request write failed: {err}"))
            });
        }
        let mut reader = BufReader::new(stream);
        let head = match read_http1_head(&mut reader) {
            Ok(head) => head,
            Err(err) => {
                return Err(if cancel.is_cancelled() {
                    TransportFailure::Cancelled
                } else {
                    TransportFailure::Dropped(format!("response head failed: {err}"))
                });
            }
        };
        let body_reader = Http1BodyReader::new(reader, &head);
        Ok(StreamingHttpBody {
            status: head.status,
            reader: Box::new(GuardedReader {
                inner: body_reader,
                _guard: guard,
            }),
        })
    }
}

fn dispatch_delta(
    delta: IncrementalDelta,
    on_item: &mut dyn FnMut(StreamItem),
    cancel: &CancelToken,
) {
    if cancel.is_cancelled() {
        return;
    }
    match delta {
        IncrementalDelta::Text(text) => {
            if !text.is_empty() {
                on_item(StreamItem::Text(text));
            }
        }
        IncrementalDelta::ToolCall {
            id,
            name,
            arguments,
        } => {
            on_item(StreamItem::ToolCall(ToolCall {
                id,
                name,
                arguments,
            }));
        }
    }
}

/// Incrementally read a streaming HTTP body, feeding arrived bytes directly into
/// the P4 [`StreamParser`] and emitting `StreamItem` deltas before upstream EOF.
pub fn stream_decode(
    request: &PreparedRequest,
    mut stream: StreamingHttpBody,
    trace_id: &str,
    on_item: &mut dyn FnMut(StreamItem),
    cancel: &CancelToken,
) -> ProviderReport {
    let status = stream.status;
    let mut body = Vec::new();
    let mut buf = [0u8; 4096];

    if status != 200 {
        loop {
            if cancel.is_cancelled() {
                return ProviderReport {
                    outcome: ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    parsed: None,
                    response: TransportResponse {
                        status: Some(status),
                        body,
                        failure: Some(TransportFailure::Cancelled),
                    },
                };
            }
            match stream.reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(err) => {
                    if cancel.is_cancelled() {
                        return ProviderReport {
                            outcome: ProviderOutcome::Cancelled {
                                partial_text: String::new(),
                            },
                            parsed: None,
                            response: TransportResponse {
                                status: Some(status),
                                body,
                                failure: Some(TransportFailure::Cancelled),
                            },
                        };
                    }
                    let detail = err.to_string();
                    return ProviderReport {
                        outcome: ProviderOutcome::Dropped {
                            partial_text: String::new(),
                            detail: detail.clone(),
                        },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body,
                            failure: Some(TransportFailure::Dropped(detail)),
                        },
                    };
                }
            }
        }
        let detail = String::from_utf8_lossy(&body).into_owned();
        return ProviderReport {
            outcome: ProviderOutcome::HttpError {
                status,
                partial_text: String::new(),
                detail,
            },
            parsed: None,
            response: TransportResponse {
                status: Some(status),
                body,
                failure: None,
            },
        };
    }

    let mut parser = StreamParser::new(
        request.protocol,
        &request.model,
        Some(request.max_tokens),
        trace_id,
    );
    let mut stream_done = false;
    let mut feed_error: Option<canonical::Error> = None;

    loop {
        if cancel.is_cancelled() {
            let partial_text = parser.partial_text().to_owned();
            return ProviderReport {
                outcome: ProviderOutcome::Cancelled { partial_text },
                parsed: None,
                response: TransportResponse {
                    status: Some(status),
                    body,
                    failure: Some(TransportFailure::Cancelled),
                },
            };
        }
        match stream.reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                body.extend_from_slice(&buf[..n]);
                if stream_done {
                    continue;
                }
                match parser.feed(&buf[..n], &mut |delta| {
                    dispatch_delta(delta, on_item, cancel)
                }) {
                    Ok(FeedResult::Continue) => {}
                    Ok(FeedResult::Done) => {
                        stream_done = true;
                    }
                    Ok(FeedResult::Raised(_)) => {
                        break;
                    }
                    Err(error) => {
                        feed_error = Some(error);
                        break;
                    }
                }
            }
            Err(err) => {
                let partial_text = parser.partial_text().to_owned();
                if cancel.is_cancelled() {
                    return ProviderReport {
                        outcome: ProviderOutcome::Cancelled { partial_text },
                        parsed: None,
                        response: TransportResponse {
                            status: Some(status),
                            body,
                            failure: Some(TransportFailure::Cancelled),
                        },
                    };
                }
                let detail = err.to_string();
                return ProviderReport {
                    outcome: ProviderOutcome::Dropped {
                        partial_text,
                        detail: detail.clone(),
                    },
                    parsed: None,
                    response: TransportResponse {
                        status: Some(status),
                        body,
                        failure: Some(TransportFailure::Dropped(detail)),
                    },
                };
            }
        }
    }

    if let Some(error) = feed_error {
        let detail = error.to_string();
        return ProviderReport {
            outcome: ProviderOutcome::Internal { detail },
            parsed: Some(Err(error)),
            response: TransportResponse {
                status: Some(status),
                body,
                failure: None,
            },
        };
    }
    if cancel.is_cancelled() {
        let partial_text = parser.partial_text().to_owned();
        return ProviderReport {
            outcome: ProviderOutcome::Cancelled { partial_text },
            parsed: None,
            response: TransportResponse {
                status: Some(status),
                body,
                failure: Some(TransportFailure::Cancelled),
            },
        };
    }

    let parsed = parser.finish(&mut |delta| dispatch_delta(delta, on_item, cancel));
    let partial_text = match &parsed {
        Ok(StreamOutcome::Finished(done)) => done
            .message
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        _ => String::new(),
    };
    let outcome = if cancel.is_cancelled() {
        ProviderOutcome::Cancelled { partial_text }
    } else {
        map_parsed_outcome(&parsed, partial_text)
    };
    ProviderReport {
        outcome,
        parsed: Some(parsed),
        response: TransportResponse {
            status: Some(status),
            body,
            failure: None,
        },
    }
}

/// True incremental streaming adapter implementing [`ProviderPort`].
/// Emits text and tool-call deltas to `on_item` as bytes arrive over the
/// transport, before upstream closes or pauses subsequent chunks.
pub struct StreamingWireProvider<'a, T> {
    /// The exact model admitted for this fixed route; no cross-provider fallback.
    pub model: &'a str,
    pub transport: T,
    pub options: RequestOptions<'a>,
    pub trace_id: String,
}

impl<T: StreamingTransportPort> StreamingWireProvider<'_, T> {
    pub fn exchange_streaming(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> canonical::Result<ProviderReport> {
        if request.model != self.model {
            return Err(canonical::Error::Unsupported(
                "fixed-route provider cannot dispatch another model".into(),
            ));
        }
        let prepared = prepare(request, &self.options)?;
        if cancel.is_cancelled() {
            return Ok(ProviderReport {
                outcome: ProviderOutcome::Cancelled {
                    partial_text: String::new(),
                },
                parsed: None,
                response: TransportResponse {
                    status: None,
                    body: Vec::new(),
                    failure: Some(TransportFailure::Cancelled),
                },
            });
        }
        match self
            .transport
            .open_stream(&prepared.sealed, &self.trace_id, cancel)
        {
            Ok(stream) => Ok(stream_decode(
                &prepared,
                stream,
                &self.trace_id,
                on_item,
                cancel,
            )),
            Err(failure) => {
                let outcome = match &failure {
                    TransportFailure::Cancelled => ProviderOutcome::Cancelled {
                        partial_text: String::new(),
                    },
                    TransportFailure::Dropped(detail) => ProviderOutcome::Dropped {
                        partial_text: String::new(),
                        detail: detail.clone(),
                    },
                    TransportFailure::Internal(detail) => ProviderOutcome::Internal {
                        detail: detail.clone(),
                    },
                };
                Ok(ProviderReport {
                    outcome,
                    parsed: None,
                    response: TransportResponse {
                        status: None,
                        body: Vec::new(),
                        failure: Some(failure),
                    },
                })
            }
        }
    }
}

impl<T: StreamingTransportPort> ProviderPort for StreamingWireProvider<'_, T> {
    fn stream(
        &self,
        request: &ProviderRequest,
        on_item: &mut dyn FnMut(StreamItem),
        cancel: &CancelToken,
    ) -> ProviderOutcome {
        match self.exchange_streaming(request, on_item, cancel) {
            Ok(report) => report.outcome,
            Err(error) => ProviderOutcome::Internal {
                detail: error.to_string(),
            },
        }
    }
}
