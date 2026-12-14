//! One authenticated storage.v2 connection (`tofu_db/wire::StorageV2Session`).
//!
//! Frames and message types live in `tofu_contracts::storage_protocol`; this
//! module owns the client half of the session contract: Hello exactly once,
//! exact correlation/schema checks, bounded request upload streams for
//! payloads larger than one frame, strict response-chunk reassembly, and
//! pipelined reads in send-buffer segments. It holds no retry policy.

use std::collections::HashMap;
use std::io::{self, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
#[cfg(unix)]
use std::path::Path;
use std::time::Duration;

use crate::cancel::{Cancellation, InterruptSocket};

use serde_json::{Map, Value};
use tofu_contracts::storage_protocol::{
    encode_request_frame_into, read_frame_or_eof_with_admission, write_blob_chunk_frame,
    write_frame, write_request_frame, BlobChunkRef, Hello, Message, RequestRef, Response,
    MAX_BLOB_CHUNK_BYTES, MAX_PAYLOAD_BYTES, PROTOCOL_VERSION,
};

/// A transport-level outcome, classified by the client (`wire` exception types).
#[derive(Debug)]
pub enum TransportError {
    /// `StorageV2Error`: a classified failure response (here: a refused Hello).
    Wire {
        code: String,
        message: String,
        retryable: bool,
    },
    /// The peer closed at a frame boundary: the parser is still aligned.
    ConnectionClosed,
    /// The transport failed before any bytes of this request reached the socket
    /// (safe to replay even for non-idempotent commands).
    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    NotDispatched,
    /// The peer violated framing, checksum or session rules.
    Protocol(String),
    /// Socket I/O failed or timed out.
    Io,
    /// A local encoding failure before or while building a frame.
    Codec(String),
}

impl From<io::Error> for TransportError {
    fn from(_error: io::Error) -> Self {
        TransportError::Io
    }
}

pub type TransportResult<T> = Result<T, TransportError>;

/// One decoded response, success or classified failure.
#[derive(Debug)]
pub struct WireResponse {
    pub status: u16,
    pub payload: Vec<u8>,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    pub retryable: bool,
    /// A transport that already decoded its payload (the in-process adapter).
    pub payload_value: Option<Value>,
}

impl WireResponse {
    /// The decoded JSON payload; an empty payload is `null`.
    pub fn json(&self) -> Result<Value, String> {
        if let Some(value) = &self.payload_value {
            return Ok(value.clone());
        }
        if self.payload.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_slice(&self.payload).map_err(|error| format!("JSONDecodeError: {error}"))
    }
}

/// One exclusive session the client's pool and replay loop drive.
///
/// [`Session`] is the loopback framed transport. The trait exists so an
/// in-process authority (the embedded engine adapter the Python supervisor
/// owns) can be driven by the same pool, replay and error classification;
/// it holds no retry policy of its own.
pub trait SessionTransport: Send {
    /// The per-exchange transport bound (`set_timeout`).
    fn set_timeout(&mut self, timeout: Duration) -> TransportResult<()>;
    /// One request/response exchange.
    fn request(
        &mut self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse>;
    /// One request/response exchange over an already-serialized payload.
    /// The default decodes the object back into a [`Map`] for transports
    /// whose logic inspects fields; framed transports override it to send
    /// the bytes untouched. The object must decode as a JSON object.
    fn request_bytes(
        &mut self,
        operation: &str,
        payload_bytes: &[u8],
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        let payload: Map<String, Value> = serde_json::from_slice(payload_bytes)
            .map_err(|error| TransportError::Codec(format!("TypeError: {error}")))?;
        self.request(operation, &payload, command_id, deadline_unix_ms)
    }
    /// Pipelined independent reads; `None` marks a read that must run alone.
    fn request_many(
        &mut self,
        requests: &[(String, Map<String, Value>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>>;
    /// Pipelined reads over already-serialized payloads. The default
    /// decodes each object back into a [`Map`] for field-inspecting
    /// transports; framed transports override it to frame raw bytes.
    fn request_many_bytes(
        &mut self,
        requests: &[(String, Vec<u8>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        let mut decoded: Vec<(String, Map<String, Value>)> = Vec::with_capacity(requests.len());
        for (operation, payload_bytes) in requests {
            let payload: Map<String, Value> = serde_json::from_slice(payload_bytes)
                .map_err(|error| TransportError::Codec(format!("TypeError: {error}")))?;
            decoded.push((operation.clone(), payload));
        }
        self.request_many(&decoded, deadline_unix_ms)
    }
    /// A handle that wakes an in-flight exchange; `None` when the transport
    /// cannot be interrupted (an in-process execute runs to completion).
    fn interrupt_handle(&mut self) -> Option<InterruptSocket>;
    /// Whether an idle session is still usable.
    fn probe_liveness(&mut self) -> bool;
    /// Retire the session. Never blocks.
    fn close(&mut self);
}

impl SessionTransport for Session {
    fn set_timeout(&mut self, timeout: Duration) -> TransportResult<()> {
        Session::set_timeout(self, timeout).map_err(TransportError::from)
    }

    fn request(
        &mut self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        Session::request(self, operation, payload, command_id, deadline_unix_ms)
    }

    fn request_bytes(
        &mut self,
        operation: &str,
        payload_bytes: &[u8],
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        Session::request_payload_bytes(self, operation, payload_bytes, command_id, deadline_unix_ms)
    }

    fn request_many(
        &mut self,
        requests: &[(String, Map<String, Value>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        Session::request_many(self, requests, deadline_unix_ms)
    }

    fn request_many_bytes(
        &mut self,
        requests: &[(String, Vec<u8>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        Session::request_many_bytes(self, requests, deadline_unix_ms)
    }

    fn interrupt_handle(&mut self) -> Option<InterruptSocket> {
        Session::interrupt_handle(self).ok()
    }

    fn probe_liveness(&mut self) -> bool {
        Session::probe_liveness(self)
    }

    fn close(&mut self) {
        Session::close(self);
    }
}

fn read_error(error: io::Error) -> TransportError {
    match error.kind() {
        // A short read after the first byte and every framing/checksum
        // violation leave the parser misaligned.
        io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData => {
            TransportError::Protocol(error.to_string())
        }
        _ => TransportError::Io,
    }
}

fn write_error(error: io::Error) -> TransportError {
    match error.kind() {
        // Frame validation refused a field before any byte was written; the
        // Python wire client raises the same text as a ValueError.
        io::ErrorKind::InvalidInput => TransportError::Codec(format!("ValueError: {error}")),
        _ => TransportError::Io,
    }
}

#[cfg(target_os = "linux")]
fn connect_from_alternate_loopback(target: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    use std::os::fd::FromRawFd;
    let SocketAddr::V4(target) = target else {
        return Err(io::Error::from(io::ErrorKind::AddrNotAvailable));
    };
    // SAFETY: plain BSD-socket calls on a descriptor this function owns; the
    // TcpStream takes ownership immediately and closes it on every path.
    unsafe {
        let descriptor = libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if descriptor < 0 {
            return Err(io::Error::last_os_error());
        }
        let stream = TcpStream::from_raw_fd(descriptor);
        let address = |ip: [u8; 4], port: u16| libc::sockaddr_in {
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: port.to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(ip),
            },
            sin_zero: [0; 8],
        };
        let length = std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
        let source = address([127, 0, 0, 2], 0);
        if libc::bind(
            descriptor,
            &source as *const _ as *const libc::sockaddr,
            length,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        // A blocking connect honors SO_SNDTIMEO on Linux.
        stream.set_write_timeout(Some(timeout))?;
        let destination = address(target.ip().octets(), target.port());
        if libc::connect(
            descriptor,
            &destination as *const _ as *const libc::sockaddr,
            length,
        ) != 0
        {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EINPROGRESS) {
                return Err(io::Error::from(io::ErrorKind::TimedOut));
            }
            return Err(error);
        }
        Ok(stream)
    }
}

/// `tofu_db/_loopback::create_connection`: connect once; a Linux loopback
/// tuple exhaustion retries from 127.0.0.2, whose tuple pool is independent.
/// No Hello or request has been sent when that recovery runs.
pub(crate) fn connect(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut last_error = io::Error::new(io::ErrorKind::NotFound, "no address resolved");
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            #[cfg(target_os = "linux")]
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EADDRINUSE) | Some(libc::EADDRNOTAVAIL)
                ) && host == "127.0.0.1" =>
            {
                return connect_from_alternate_loopback(address, timeout);
            }
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

pub(crate) fn idle_socket(stream: &TcpStream) -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let mut descriptor = libc::pollfd {
            fd: stream.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for a descriptor this session owns.
        let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
        ready == 0
    }
    #[cfg(not(unix))]
    {
        let mut byte = [0u8; 1];
        if stream.set_nonblocking(true).is_err() {
            return false;
        }
        let idle = matches!(stream.peek(&mut byte), Err(error) if error.kind() == io::ErrorKind::WouldBlock);
        idle && stream.set_nonblocking(false).is_ok()
    }
}

enum SessionStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

impl SessionStream {
    fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_read_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(s) => s.set_read_timeout(timeout),
        }
    }

    fn set_write_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.set_write_timeout(timeout),
            #[cfg(unix)]
            Self::Unix(s) => s.set_write_timeout(timeout),
        }
    }

    fn try_clone(&self) -> io::Result<Self> {
        match self {
            Self::Tcp(s) => Ok(Self::Tcp(s.try_clone()?)),
            #[cfg(unix)]
            Self::Unix(s) => Ok(Self::Unix(s.try_clone()?)),
        }
    }

    fn clone_interrupt_socket(&self) -> io::Result<InterruptSocket> {
        match self {
            Self::Tcp(s) => Ok(InterruptSocket::Tcp(s.try_clone()?)),
            #[cfg(unix)]
            Self::Unix(s) => Ok(InterruptSocket::Unix(s.try_clone()?)),
        }
    }

    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.shutdown(how),
            #[cfg(unix)]
            Self::Unix(s) => s.shutdown(how),
        }
    }

    fn is_idle(&self) -> bool {
        match self {
            Self::Tcp(s) => idle_socket(s),
            #[cfg(unix)]
            Self::Unix(s) => {
                use std::os::fd::AsRawFd;
                let mut descriptor = libc::pollfd {
                    fd: s.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd for a descriptor this session owns.
                let ready = unsafe { libc::poll(&mut descriptor, 1, 0) };
                ready == 0
            }
        }
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> std::os::fd::RawFd {
        use std::os::fd::AsRawFd;
        match self {
            Self::Tcp(s) => s.as_raw_fd(),
            Self::Unix(s) => s.as_raw_fd(),
        }
    }
}

impl Read for SessionStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for SessionStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            #[cfg(unix)]
            Self::Unix(s) => s.write(buf),
        }
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write_vectored(bufs),
            #[cfg(unix)]
            Self::Unix(s) => s.write_vectored(bufs),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(s) => s.flush(),
            #[cfg(unix)]
            Self::Unix(s) => s.flush(),
        }
    }
}

pub struct Session {
    stream: SessionStream,
    reader: BufReader<SessionStream>,
    owner_id: u64,
    tenant_id: Option<u64>,
    schema_id: u32,
    counter: u32,
    /// Last applied socket read/write timeout in nanoseconds (`0` = unset).
    /// Avoids two `setsockopt` syscalls per pooled RPC when consecutive calls
    /// share the same timeout.
    last_timeout_nanos: std::sync::atomic::AtomicU64,
    /// Reusable fixed-bound scratch buffer holding only the MessagePack header
    /// / trailer (never the variable-size payload) for zero-copy vectored writes.
    write_scratch: Vec<u8>,
}

impl Session {
    #[allow(clippy::too_many_arguments)]
    pub fn connect(
        host: &str,
        port: u16,
        secret: &[u8],
        owner_id: u64,
        tenant_id: Option<u64>,
        schema_ids: &[u32],
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Self> {
        let tcp = connect(host, port, timeout)?;
        tcp.set_nodelay(true)?;
        Self::handshake(
            SessionStream::Tcp(tcp),
            secret,
            owner_id,
            tenant_id,
            schema_ids,
            timeout,
            cancellation,
        )
    }

    /// Connect over a local `AF_UNIX` stream socket (bypassing loopback TCP
    /// and ephemeral port allocation) using the exact same authenticated
    /// `storage.v2` Hello framing.
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub fn connect_unix(
        socket_path: &Path,
        secret: &[u8],
        owner_id: u64,
        tenant_id: Option<u64>,
        schema_ids: &[u32],
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Self> {
        let unix = UnixStream::connect(socket_path)?;
        Self::handshake(
            SessionStream::Unix(unix),
            secret,
            owner_id,
            tenant_id,
            schema_ids,
            timeout,
            cancellation,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn handshake(
        stream: SessionStream,
        secret: &[u8],
        owner_id: u64,
        tenant_id: Option<u64>,
        schema_ids: &[u32],
        timeout: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<Self> {
        let token = tofu_contracts::storage_protocol::derive_auth_token(secret)
            .map_err(|error| TransportError::Codec(error.to_string()))?;
        let mut schemas = schema_ids.to_vec();
        schemas.sort_unstable();
        schemas.dedup();
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        // A cold connect is cancellable too: the caller's Stop must release a
        // peer that accepted the stream but never answered Hello. Avoid dup/close
        // syscalls when no cancellation handle was supplied.
        let _binding = cancellation.and_then(|cancel| {
            stream
                .clone_interrupt_socket()
                .ok()
                .map(|handle| cancel.bind(handle))
        });
        let reader = BufReader::new(stream.try_clone()?);
        let initial_nanos = u64::try_from(timeout.as_nanos()).unwrap_or(0);
        let mut session = Self {
            stream,
            reader,
            owner_id,
            tenant_id,
            schema_id: 0,
            counter: 1,
            last_timeout_nanos: std::sync::atomic::AtomicU64::new(initial_nanos),
            write_scratch: Vec::with_capacity(256),
        };
        let correlation_id = session.next_correlation();
        let hello = Message::Hello(Hello {
            correlation_id,
            minimum_version: PROTOCOL_VERSION,
            maximum_version: PROTOCOL_VERSION,
            schema_ids: schemas.clone(),
            auth_token: token,
        });
        write_frame(&mut session.stream, &hello).map_err(write_error)?;
        let acknowledgement = session.read_frame()?;
        let Message::Response(response) = acknowledgement else {
            return Err(TransportError::Protocol(
                "storage.v2 hello acknowledgement mismatch".to_owned(),
            ));
        };
        if response.correlation_id != correlation_id {
            return Err(TransportError::Protocol(
                "storage.v2 hello acknowledgement mismatch".to_owned(),
            ));
        }
        if response.status != 0 {
            return Err(TransportError::Wire {
                code: response
                    .error_code
                    .filter(|code| !code.is_empty())
                    .unwrap_or_else(|| "unknown".to_owned()),
                message: response.error_message.unwrap_or_default(),
                retryable: response.retryable,
            });
        }
        if !schemas.contains(&response.schema_id) {
            return Err(TransportError::Protocol(
                "storage.v2 hello selected an unoffered schema".to_owned(),
            ));
        }
        session.schema_id = response.schema_id;
        Ok(session)
    }

    /// The socket's per-operation transport bound for the next exchange.
    pub fn set_timeout(&self, timeout: Duration) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let timeout = timeout.max(Duration::from_millis(1));
        let nanos = u64::try_from(timeout.as_nanos()).unwrap_or(0);
        if nanos != 0 && self.last_timeout_nanos.load(Ordering::Relaxed) == nanos {
            return Ok(());
        }
        self.stream.set_read_timeout(Some(timeout))?;
        self.stream.set_write_timeout(Some(timeout))?;
        self.last_timeout_nanos.store(nanos, Ordering::Relaxed);
        Ok(())
    }

    /// A clone of the socket that `shutdown` wakes an in-flight exchange with.
    pub fn interrupt_handle(&self) -> io::Result<InterruptSocket> {
        self.stream.clone_interrupt_socket()
    }

    /// Idle receive readiness: the daemon never speaks first, so buffered
    /// bytes, EOF, reset or unsolicited bytes all make a session unusable.
    pub fn probe_liveness(&self) -> bool {
        if !self.reader.buffer().is_empty() {
            return false;
        }
        self.stream.is_idle()
    }

    pub fn close(&self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }

    fn next_correlation(&mut self) -> [u8; 16] {
        self.counter = self.counter.wrapping_add(1);
        if self.counter == 0 {
            self.counter = 1;
        }
        // Exactly the bytes wire sends: never all-zero, 16 bytes.
        let mut correlation = [0u8; 16];
        correlation[..10].copy_from_slice(b"tofu-diff-");
        correlation[10..14].copy_from_slice(&self.counter.to_be_bytes());
        correlation[14] = 1;
        correlation[15] = 1;
        correlation
    }

    fn read_frame(&mut self) -> TransportResult<Message> {
        match read_frame_or_eof_with_admission(&mut self.reader, |_| Ok(())) {
            Ok(Some(message)) => Ok(message),
            Ok(None) => Err(TransportError::ConnectionClosed),
            Err(error) => Err(read_error(error)),
        }
    }

    pub fn request(
        &mut self,
        operation: &str,
        payload: &Map<String, Value>,
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        let payload_bytes = serde_json::to_vec(payload)
            .map_err(|error| TransportError::Codec(format!("TypeError: {error}")))?;
        self.request_payload_bytes(operation, &payload_bytes, command_id, deadline_unix_ms)
    }

    /// Sends an already-serialized payload object without re-serializing a
    /// [`Map`] tree or copying the payload: frames and chunks raw bytes via
    /// zero-copy vectored writes.
    pub fn request_payload_bytes(
        &mut self,
        operation: &str,
        payload_bytes: &[u8],
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<WireResponse> {
        let correlation_id = self.next_correlation();
        let inline_payload: &[u8] = if payload_bytes.len() > MAX_PAYLOAD_BYTES {
            let chunk_count = payload_bytes.len().div_ceil(MAX_BLOB_CHUNK_BYTES);
            if chunk_count as u64 > 1 << 32 {
                return Err(TransportError::Codec(
                    "ValueError: storage.v2 chunk index exceeds its u32 representation".to_owned(),
                ));
            }
            for (index, chunk) in payload_bytes.chunks(MAX_BLOB_CHUNK_BYTES).enumerate() {
                let chunk_ref = BlobChunkRef {
                    correlation_id,
                    deadline_unix_ms,
                    owner_id: self.owner_id,
                    tenant_id: self.tenant_id,
                    command_id,
                    schema_id: self.schema_id,
                    payload: chunk,
                    stream_id: correlation_id,
                    chunk_index: index as u32,
                    final_chunk: index + 1 == chunk_count,
                    total_payload_bytes: payload_bytes.len() as u64,
                };
                write_blob_chunk_frame(&mut self.stream, &chunk_ref, &mut self.write_scratch)
                    .map_err(write_error)?;
            }
            &[]
        } else {
            payload_bytes
        };
        let request = RequestRef {
            correlation_id,
            deadline_unix_ms,
            owner_id: self.owner_id,
            tenant_id: self.tenant_id,
            command_id,
            schema_id: self.schema_id,
            operation,
            payload: inline_payload,
        };
        write_request_frame(&mut self.stream, &request, &mut self.write_scratch)
            .map_err(write_error)?;
        self.receive_response(correlation_id)
    }

    /// Pipelined reads: every response is read only after its segment is sent.
    ///
    /// The daemon serves a session's frames in order. Requests go out in
    /// segments that fit this socket's send buffer, so a send never waits for
    /// a peer that itself waits for its responses to be read. A read whose
    /// payload needs a streamed upload is not sent: its element is `None`.
    pub fn request_many(
        &mut self,
        requests: &[(String, Map<String, Value>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        let mut serialized: Vec<(String, Vec<u8>)> = Vec::with_capacity(requests.len());
        for (operation, payload) in requests {
            let payload_bytes = serde_json::to_vec(payload)
                .map_err(|error| TransportError::Codec(format!("TypeError: {error}")))?;
            serialized.push((operation.clone(), payload_bytes));
        }
        self.request_many_bytes(&serialized, deadline_unix_ms)
    }

    /// Pipelined reads over already-serialized payloads (see
    /// [`Self::request_many`]): frames raw bytes into one contiguous buffer
    /// without per-frame payload clones or segment re-copying.
    pub fn request_many_bytes(
        &mut self,
        requests: &[(String, Vec<u8>)],
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<Option<WireResponse>>> {
        let estimated_bytes: usize = requests
            .iter()
            .filter(|(_, payload)| payload.len() <= MAX_PAYLOAD_BYTES)
            .map(|(op, payload)| payload.len() + op.len() + 96)
            .sum();
        let mut wire_buf = Vec::with_capacity(estimated_bytes);
        let mut spans: Vec<([u8; 16], usize, usize)> = Vec::with_capacity(requests.len());
        let mut slots: Vec<Option<usize>> = Vec::with_capacity(requests.len());
        for (operation, payload_bytes) in requests {
            if payload_bytes.len() > MAX_PAYLOAD_BYTES {
                slots.push(None);
                continue;
            }
            let correlation_id = self.next_correlation();
            let req = RequestRef {
                correlation_id,
                deadline_unix_ms,
                owner_id: self.owner_id,
                tenant_id: self.tenant_id,
                command_id: None,
                schema_id: self.schema_id,
                operation: operation.as_str(),
                payload: payload_bytes.as_slice(),
            };
            let start = wire_buf.len();
            encode_request_frame_into(&mut wire_buf, &req).map_err(write_error)?;
            let end = wire_buf.len();
            slots.push(Some(spans.len()));
            spans.push((correlation_id, start, end));
        }
        let send_capacity = self.send_capacity();
        let mut responses = Vec::with_capacity(spans.len());
        let mut start = 0;
        while start < spans.len() {
            let seg_byte_start = spans[start].1;
            let mut end = start + 1;
            let mut size = spans[start].2 - seg_byte_start;
            while end < spans.len()
                && send_capacity
                    .is_some_and(|capacity| size + (spans[end].2 - spans[end].1) <= capacity)
            {
                size += spans[end].2 - spans[end].1;
                end += 1;
            }
            let seg_byte_end = spans[end - 1].2;
            self.stream
                .write_all(&wire_buf[seg_byte_start..seg_byte_end])?;
            let segment_responses = self.receive_responses_unordered(&spans[start..end])?;
            responses.extend(segment_responses);
            start = end;
        }
        if !self.reader.buffer().is_empty() {
            return Err(TransportError::Protocol(
                "storage.v2 peer sent bytes after the pipelined responses".to_owned(),
            ));
        }
        let mut responses: Vec<Option<WireResponse>> = responses.into_iter().map(Some).collect();
        Ok(slots
            .into_iter()
            .map(|slot| slot.and_then(|index| responses[index].take()))
            .collect())
    }

    /// `SO_SNDBUF`; without it each request is its own segment.
    fn send_capacity(&self) -> Option<usize> {
        #[cfg(unix)]
        {
            let mut value: libc::c_int = 0;
            let mut length = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: getsockopt writes one c_int into a correctly sized buffer.
            let status = unsafe {
                libc::getsockopt(
                    self.stream.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    &mut value as *mut _ as *mut libc::c_void,
                    &mut length,
                )
            };
            (status == 0 && value > 0).then_some(value as usize)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Receive responses for a pipelined segment in any completion order,
    /// demultiplexing response chunks and terminal responses by `correlation_id`.
    fn receive_responses_unordered(
        &mut self,
        segment: &[([u8; 16], usize, usize)],
    ) -> TransportResult<Vec<WireResponse>> {
        if segment.len() == 1 {
            return Ok(vec![self.receive_response(segment[0].0)?]);
        }
        struct Pending {
            index: usize,
            streamed: Vec<u8>,
            stream_id: Option<[u8; 16]>,
            chunks: u32,
            final_seen: bool,
        }
        let mut pending: HashMap<[u8; 16], Pending> = HashMap::with_capacity(segment.len());
        for (index, &(correlation_id, _, _)) in segment.iter().enumerate() {
            pending.insert(
                correlation_id,
                Pending {
                    index,
                    streamed: Vec::new(),
                    stream_id: None,
                    chunks: 0,
                    final_seen: false,
                },
            );
        }
        let mut results: Vec<Option<WireResponse>> = (0..segment.len()).map(|_| None).collect();
        while !pending.is_empty() {
            let message = self.read_frame()?;
            let (frame_correlation, frame_schema) = match &message {
                Message::Response(response) => (response.correlation_id, response.schema_id),
                Message::ResponseChunk(chunk) => (chunk.correlation_id, chunk.schema_id),
                Message::Hello(hello) => (hello.correlation_id, 0),
                Message::Request(request) => (request.correlation_id, request.schema_id),
                Message::BlobChunk(chunk) => (chunk.correlation_id, chunk.schema_id),
            };
            if frame_schema != self.schema_id {
                return Err(TransportError::Protocol(
                    "storage.v2 response schema mismatch".to_owned(),
                ));
            }
            match message {
                Message::ResponseChunk(chunk) => {
                    let Some(slot) = pending.get_mut(&frame_correlation) else {
                        return Err(TransportError::Protocol(
                            "storage.v2 response correlation mismatch".to_owned(),
                        ));
                    };
                    if slot.final_seen
                        || chunk.payload.is_empty()
                        || chunk.payload.len() > MAX_BLOB_CHUNK_BYTES
                        || chunk.stream_id.iter().all(|byte| *byte == 0)
                        || chunk.chunk_index != slot.chunks
                    {
                        return Err(TransportError::Protocol(
                            "invalid storage.v2 response chunk sequence".to_owned(),
                        ));
                    }
                    match slot.stream_id {
                        None => slot.stream_id = Some(chunk.stream_id),
                        Some(identity) if identity != chunk.stream_id => {
                            return Err(TransportError::Protocol(
                                "storage.v2 response stream identity changed".to_owned(),
                            ))
                        }
                        Some(_) => {}
                    }
                    slot.streamed.extend_from_slice(&chunk.payload);
                    slot.chunks += 1;
                    slot.final_seen = chunk.final_chunk;
                }
                Message::Response(response) => {
                    let Some(slot) = pending.remove(&frame_correlation) else {
                        return Err(TransportError::Protocol(
                            "storage.v2 response correlation mismatch".to_owned(),
                        ));
                    };
                    let finished = self.finish_response(
                        response,
                        slot.chunks,
                        slot.final_seen,
                        slot.streamed,
                    )?;
                    results[slot.index] = Some(finished);
                }
                _ => {
                    return Err(TransportError::Protocol(
                        "storage.v2 request answered by non-response".to_owned(),
                    ))
                }
            }
        }
        Ok(results
            .into_iter()
            .map(|item| item.expect("every pipelined slot answered"))
            .collect())
    }

    fn receive_response(&mut self, correlation_id: [u8; 16]) -> TransportResult<WireResponse> {
        let mut streamed: Vec<u8> = Vec::new();
        let mut stream_id: Option<[u8; 16]> = None;
        let mut chunks: u32 = 0;
        let mut final_seen = false;
        loop {
            let message = self.read_frame()?;
            let (frame_correlation, frame_schema) = match &message {
                Message::Response(response) => (response.correlation_id, response.schema_id),
                Message::ResponseChunk(chunk) => (chunk.correlation_id, chunk.schema_id),
                Message::Hello(hello) => (hello.correlation_id, 0),
                Message::Request(request) => (request.correlation_id, request.schema_id),
                Message::BlobChunk(chunk) => (chunk.correlation_id, chunk.schema_id),
            };
            if frame_correlation != correlation_id {
                return Err(TransportError::Protocol(
                    "storage.v2 response correlation mismatch".to_owned(),
                ));
            }
            if frame_schema != self.schema_id {
                return Err(TransportError::Protocol(
                    "storage.v2 response schema mismatch".to_owned(),
                ));
            }
            match message {
                Message::ResponseChunk(chunk) => {
                    if final_seen
                        || chunk.payload.is_empty()
                        || chunk.payload.len() > MAX_BLOB_CHUNK_BYTES
                        || chunk.stream_id.iter().all(|byte| *byte == 0)
                        || chunk.chunk_index != chunks
                    {
                        return Err(TransportError::Protocol(
                            "invalid storage.v2 response chunk sequence".to_owned(),
                        ));
                    }
                    match stream_id {
                        None => stream_id = Some(chunk.stream_id),
                        Some(identity) if identity != chunk.stream_id => {
                            return Err(TransportError::Protocol(
                                "storage.v2 response stream identity changed".to_owned(),
                            ))
                        }
                        Some(_) => {}
                    }
                    streamed.extend_from_slice(&chunk.payload);
                    chunks += 1;
                    final_seen = chunk.final_chunk;
                }
                Message::Response(response) => {
                    return self.finish_response(response, chunks, final_seen, streamed);
                }
                _ => {
                    return Err(TransportError::Protocol(
                        "storage.v2 request answered by non-response".to_owned(),
                    ))
                }
            }
        }
    }

    fn finish_response(
        &self,
        response: Response,
        chunks: u32,
        final_seen: bool,
        streamed: Vec<u8>,
    ) -> TransportResult<WireResponse> {
        let payload = if chunks > 0 {
            if !final_seen
                || response.status != 0
                || !response.payload.is_empty()
                || response.error_code.is_some()
                || response.error_message.is_some()
                || response.retryable
            {
                return Err(TransportError::Protocol(
                    "invalid storage.v2 streamed response terminator".to_owned(),
                ));
            }
            streamed
        } else {
            response.payload
        };
        Ok(WireResponse {
            status: response.status,
            payload,
            error_code: response.error_code,
            error_message: response.error_message,
            retryable: response.retryable,
            payload_value: None,
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use std::io::BufReader;
    use std::net::TcpListener;
    use std::sync::{mpsc, Arc};
    use std::thread;

    use serde_json::json;
    use tofu_contracts::storage_protocol::{
        read_frame_or_eof_with_admission, write_frame, Message, Request, Response, ResponseChunk,
    };

    use super::*;

    const SECRET: &[u8] = b"0123456789abcdef0123456789abcdef";
    const SCHEMA_ID: u32 = 42;

    fn read_msg(reader: &mut BufReader<TcpStream>) -> Option<Message> {
        read_frame_or_eof_with_admission(reader, |_| Ok(())).expect("peer read frame")
    }

    fn ok_response(correlation_id: [u8; 16], schema_id: u32, payload: Vec<u8>) -> Message {
        Message::Response(Response {
            correlation_id,
            schema_id,
            status: 0,
            payload,
            error_code: None,
            error_message: None,
            retryable: false,
        })
    }

    fn accept_and_hello(
        stream: &mut TcpStream,
        reader: &mut BufReader<TcpStream>,
        selected_schema: u32,
    ) -> Hello {
        let Some(Message::Hello(hello)) = read_msg(reader) else {
            panic!("expected Hello frame");
        };
        let ack = ok_response(hello.correlation_id, selected_schema, Vec::new());
        write_frame(stream, &ack).expect("write hello ack");
        hello
    }

    fn spawn_tcp_peer<F>(handler: F) -> (u16, thread::JoinHandle<()>)
    where
        F: FnOnce(TcpStream) + Send + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept client");
            handler(stream);
        });
        (port, handle)
    }

    #[test]
    fn wire_response_json_handles_override_empty_valid_and_invalid_payloads() {
        let predecoded = WireResponse {
            status: 0,
            payload: b"not-json".to_vec(),
            error_code: None,
            error_message: None,
            retryable: false,
            payload_value: Some(json!({"cached": true})),
        };
        assert_eq!(predecoded.json().unwrap(), json!({"cached": true}));

        let empty = WireResponse {
            status: 0,
            payload: Vec::new(),
            error_code: None,
            error_message: None,
            retryable: false,
            payload_value: None,
        };
        assert_eq!(empty.json().unwrap(), Value::Null);

        let valid = WireResponse {
            status: 0,
            payload: br#"{"n":7}"#.to_vec(),
            error_code: None,
            error_message: None,
            retryable: false,
            payload_value: None,
        };
        assert_eq!(valid.json().unwrap(), json!({"n": 7}));

        let broken = WireResponse {
            status: 0,
            payload: b"{broken".to_vec(),
            error_code: None,
            error_message: None,
            retryable: false,
            payload_value: None,
        };
        let err = broken.json().unwrap_err();
        assert!(err.starts_with("JSONDecodeError:"), "{err}");
    }

    #[test]
    fn tcp_handshake_roundtrip_liveness_probe_and_eof_detection() {
        let (unsolicited_tx, unsolicited_rx) = mpsc::channel::<()>();
        let (sent_tx, sent_rx) = mpsc::channel::<()>();
        let (done_tx, done_rx) = mpsc::channel::<()>();

        let (port, peer) = spawn_tcp_peer(move |mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let hello = accept_and_hello(&mut stream, &mut reader, SCHEMA_ID);
            assert_eq!(hello.schema_ids, vec![7, SCHEMA_ID]);

            let Some(Message::Request(req)) = read_msg(&mut reader) else {
                panic!("expected Request");
            };
            assert_eq!(req.operation, "conversation.get");
            assert_eq!(req.owner_id, 9);
            assert_eq!(req.tenant_id, Some(3));
            assert_eq!(req.command_id.as_deref(), Some("cmd-42"));
            assert_eq!(req.schema_id, SCHEMA_ID);

            let resp = ok_response(req.correlation_id, SCHEMA_ID, br#"{"ok":true}"#.to_vec());
            write_frame(&mut stream, &resp).unwrap();

            // Wait until client confirms idle liveness, then send unsolicited bytes immediately.
            unsolicited_rx.recv().unwrap();
            stream.set_nodelay(true).unwrap();
            stream.write_all(b"X").unwrap();
            stream.flush().unwrap();
            sent_tx.send(()).unwrap();
            done_rx.recv().unwrap();
        });

        let mut session = Session::connect(
            "127.0.0.1",
            port,
            SECRET,
            9,
            Some(3),
            &[SCHEMA_ID, 7, SCHEMA_ID],
            Duration::from_secs(5),
            None,
        )
        .expect("tcp connect");

        assert!(session.probe_liveness(), "fresh idle session is live");

        let mut payload = Map::new();
        payload.insert("id".into(), json!("c1"));
        let answer = session
            .request("conversation.get", &payload, Some("cmd-42"), 999_999)
            .expect("request succeeds");
        assert_eq!(answer.status, 0);
        assert_eq!(answer.json().unwrap(), json!({"ok": true}));
        assert!(session.probe_liveness(), "aligned idle session stays live");

        // Unsolicited bytes from peer must fail liveness probe.
        unsolicited_tx.send(()).unwrap();
        sent_rx.recv().unwrap();
        // Wait until kernel delivers the 1-byte loopback write to the socket receive queue.
        let mut observed_unlive = false;
        for _ in 0..10_000 {
            if !session.probe_liveness() {
                observed_unlive = true;
                break;
            }
            thread::yield_now();
        }
        assert!(
            observed_unlive,
            "unsolicited bytes must mark session unlive"
        );
        done_tx.send(()).unwrap();
        peer.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_handshake_and_request_roundtrip() {
        use std::os::unix::net::UnixListener;

        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("storage.sock");
        let listener = UnixListener::bind(&sock_path).expect("bind unix");

        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept unix");
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let Some(Message::Hello(hello)) =
                read_frame_or_eof_with_admission(&mut reader, |_| Ok(())).unwrap()
            else {
                panic!("expected Hello");
            };
            write_frame(
                &mut stream,
                &ok_response(hello.correlation_id, SCHEMA_ID, Vec::new()),
            )
            .unwrap();
            let Some(Message::Request(req)) =
                read_frame_or_eof_with_admission(&mut reader, |_| Ok(())).unwrap()
            else {
                panic!("expected Request");
            };
            write_frame(
                &mut stream,
                &ok_response(req.correlation_id, SCHEMA_ID, br#"{"unix":1}"#.to_vec()),
            )
            .unwrap();
        });

        let mut session = Session::connect_unix(
            &sock_path,
            SECRET,
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        )
        .expect("unix connect");
        assert!(session.probe_liveness());
        let resp = session
            .request_payload_bytes("ping", b"{}", None, 1000)
            .expect("unix request");
        assert_eq!(resp.json().unwrap(), json!({"unix": 1}));
        peer.join().unwrap();
    }

    #[test]
    fn handshake_classifies_codec_wire_protocol_eof_and_truncated_errors() {
        // 1. Short secret fails locally with Codec error.
        let (port_unused, peer_unused) = spawn_tcp_peer(|_s| {});
        match Session::connect(
            "127.0.0.1",
            port_unused,
            b"too-short",
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        ) {
            Err(TransportError::Codec(msg)) => {
                assert_eq!(msg, "TOFU_STORAGE_TOKEN must contain 32..256 ASCII bytes")
            }
            Err(other) => panic!("expected Codec error, got {other:?}"),
            Ok(_) => panic!("expected Codec error, got Ok"),
        }
        peer_unused.join().unwrap();

        // 2. Peer refuses Hello with non-zero status -> TransportError::Wire.
        let (port_wire, peer_wire) = spawn_tcp_peer(|mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let Some(Message::Hello(hello)) = read_msg(&mut reader) else {
                panic!("expected Hello");
            };
            let err_resp = Message::Response(Response {
                correlation_id: hello.correlation_id,
                schema_id: SCHEMA_ID,
                status: 1,
                payload: Vec::new(),
                error_code: Some("auth_failed".into()),
                error_message: Some("bad token".into()),
                retryable: true,
            });
            write_frame(&mut stream, &err_resp).unwrap();
        });
        match Session::connect(
            "127.0.0.1",
            port_wire,
            SECRET,
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        ) {
            Err(TransportError::Wire {
                code,
                message,
                retryable,
            }) => {
                assert_eq!(code, "auth_failed");
                assert_eq!(message, "bad token");
                assert!(retryable);
            }
            Err(other) => panic!("expected Wire error, got {other:?}"),
            Ok(_) => panic!("expected Wire error, got Ok"),
        }
        peer_wire.join().unwrap();

        // 3. Wrong correlation ID on Hello ack -> Protocol mismatch.
        let (port_corr, peer_corr) = spawn_tcp_peer(|mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            assert!(matches!(read_msg(&mut reader), Some(Message::Hello(_))));
            let bad = ok_response([0x55; 16], SCHEMA_ID, Vec::new());
            write_frame(&mut stream, &bad).unwrap();
        });
        match Session::connect(
            "127.0.0.1",
            port_corr,
            SECRET,
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        ) {
            Err(TransportError::Protocol(msg)) => {
                assert_eq!(msg, "storage.v2 hello acknowledgement mismatch");
            }
            Err(other) => panic!("expected Protocol error, got {other:?}"),
            Ok(_) => panic!("expected Protocol error, got Ok"),
        }
        peer_corr.join().unwrap();

        // 4. Unoffered schema ID -> Protocol error.
        let (port_schema, peer_schema) = spawn_tcp_peer(|mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            accept_and_hello(&mut stream, &mut reader, 999);
        });
        match Session::connect(
            "127.0.0.1",
            port_schema,
            SECRET,
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        ) {
            Err(TransportError::Protocol(msg)) => {
                assert_eq!(msg, "storage.v2 hello selected an unoffered schema");
            }
            Err(other) => panic!("expected unoffered schema error, got {other:?}"),
            Ok(_) => panic!("expected unoffered schema error, got Ok"),
        }
        peer_schema.join().unwrap();

        // 5. Peer closes immediately at frame boundary -> ConnectionClosed.
        let (port_eof, peer_eof) = spawn_tcp_peer(|stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            assert!(matches!(read_msg(&mut reader), Some(Message::Hello(_))));
            drop(stream);
        });
        match Session::connect(
            "127.0.0.1",
            port_eof,
            SECRET,
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        ) {
            Err(TransportError::ConnectionClosed) => {}
            Err(other) => panic!("expected ConnectionClosed, got {other:?}"),
            Ok(_) => panic!("expected ConnectionClosed, got Ok"),
        }
        peer_eof.join().unwrap();

        // 6. Peer sends truncated frame bytes and closes -> Protocol (not ConnectionClosed).
        let (port_trunc, peer_trunc) = spawn_tcp_peer(|mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            assert!(matches!(read_msg(&mut reader), Some(Message::Hello(_))));
            stream.write_all(&[0x00, 0x00, 0x00, 0x10, 0xaa]).unwrap();
            stream.flush().unwrap();
            drop(stream);
        });
        match Session::connect(
            "127.0.0.1",
            port_trunc,
            SECRET,
            1,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        ) {
            Err(TransportError::Protocol(_)) => {}
            Err(other) => panic!("expected Protocol on truncated frame, got {other:?}"),
            Ok(_) => panic!("expected Protocol on truncated frame, got Ok"),
        }
        peer_trunc.join().unwrap();
    }

    #[test]
    fn oversized_request_streams_blob_chunks_and_reassembles_streamed_response() {
        let large_len = MAX_PAYLOAD_BYTES + 1024;
        let large_payload = vec![b'a'; large_len];
        let expected_payload = large_payload.clone();

        let (port, peer) = spawn_tcp_peer(move |mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            accept_and_hello(&mut stream, &mut reader, SCHEMA_ID);

            // Receive all BlobChunks until Request terminator.
            let mut reassembled = Vec::new();
            let mut expected_idx = 0u32;
            let mut stream_corr = None;
            let req = loop {
                match read_msg(&mut reader).expect("frame") {
                    Message::BlobChunk(chunk) => {
                        assert_eq!(chunk.chunk_index, expected_idx);
                        assert_eq!(chunk.stream_id, chunk.correlation_id);
                        assert_eq!(chunk.total_payload_bytes, expected_payload.len() as u64);
                        stream_corr = Some(chunk.correlation_id);
                        reassembled.extend_from_slice(&chunk.payload);
                        expected_idx += 1;
                    }
                    Message::Request(req) => break req,
                    other => panic!("unexpected frame {other:?}"),
                }
            };
            assert!(expected_idx >= 2, "must span multiple BlobChunks");
            assert_eq!(stream_corr, Some(req.correlation_id));
            assert!(
                req.payload.is_empty(),
                "terminator Request has empty payload"
            );
            assert_eq!(reassembled, expected_payload);

            // Reply with two ResponseChunks + empty terminator Response.
            let sid = [7u8; 16];
            write_frame(
                &mut stream,
                &Message::ResponseChunk(ResponseChunk {
                    correlation_id: req.correlation_id,
                    schema_id: SCHEMA_ID,
                    payload: br#"{"parts":["#.to_vec(),
                    stream_id: sid,
                    chunk_index: 0,
                    final_chunk: false,
                }),
            )
            .unwrap();
            write_frame(
                &mut stream,
                &Message::ResponseChunk(ResponseChunk {
                    correlation_id: req.correlation_id,
                    schema_id: SCHEMA_ID,
                    payload: br#"1,2]}"#.to_vec(),
                    stream_id: sid,
                    chunk_index: 1,
                    final_chunk: true,
                }),
            )
            .unwrap();
            write_frame(
                &mut stream,
                &ok_response(req.correlation_id, SCHEMA_ID, Vec::new()),
            )
            .unwrap();
        });

        let mut session = Session::connect(
            "127.0.0.1",
            port,
            SECRET,
            7,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(10),
            None,
        )
        .expect("connect");

        let answer = session
            .request_payload_bytes("blob.put", &large_payload, Some("cmd-big"), 999_999)
            .expect("streamed request and response succeed");
        assert_eq!(answer.json().unwrap(), json!({"parts": [1, 2]}));
        peer.join().unwrap();
    }

    #[test]
    fn pipelined_request_many_demultiplexes_out_of_order_and_skips_oversized() {
        let (port, peer) = spawn_tcp_peer(|mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            accept_and_hello(&mut stream, &mut reader, SCHEMA_ID);

            let Some(Message::Request(r0)) = read_msg(&mut reader) else {
                panic!("expected r0");
            };
            let Some(Message::Request(r1)) = read_msg(&mut reader) else {
                panic!("expected r1");
            };
            assert_eq!(r0.operation, "op.first");
            assert_eq!(r1.operation, "op.third");

            // Answer r1 BEFORE r0, interleaving streamed chunks for r0 and r1.
            let sid0 = [1u8; 16];
            let sid1 = [2u8; 16];
            write_frame(
                &mut stream,
                &Message::ResponseChunk(ResponseChunk {
                    correlation_id: r1.correlation_id,
                    schema_id: SCHEMA_ID,
                    payload: br#"{"which":"#.to_vec(),
                    stream_id: sid1,
                    chunk_index: 0,
                    final_chunk: false,
                }),
            )
            .unwrap();
            write_frame(
                &mut stream,
                &Message::ResponseChunk(ResponseChunk {
                    correlation_id: r0.correlation_id,
                    schema_id: SCHEMA_ID,
                    payload: br#"{"which":"first"}"#.to_vec(),
                    stream_id: sid0,
                    chunk_index: 0,
                    final_chunk: true,
                }),
            )
            .unwrap();
            write_frame(
                &mut stream,
                &Message::ResponseChunk(ResponseChunk {
                    correlation_id: r1.correlation_id,
                    schema_id: SCHEMA_ID,
                    payload: br#""third"}"#.to_vec(),
                    stream_id: sid1,
                    chunk_index: 1,
                    final_chunk: true,
                }),
            )
            .unwrap();
            write_frame(
                &mut stream,
                &ok_response(r1.correlation_id, SCHEMA_ID, Vec::new()),
            )
            .unwrap();
            write_frame(
                &mut stream,
                &ok_response(r0.correlation_id, SCHEMA_ID, Vec::new()),
            )
            .unwrap();
        });

        let mut session = Session::connect(
            "127.0.0.1",
            port,
            SECRET,
            7,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        )
        .expect("connect");

        let oversized = vec![b'x'; MAX_PAYLOAD_BYTES + 1];
        let results = session
            .request_many_bytes(
                &[
                    ("op.first".into(), b"{}".to_vec()),
                    ("op.too_big".into(), oversized),
                    ("op.third".into(), b"{}".to_vec()),
                ],
                999_999,
            )
            .expect("pipelined reads succeed");

        assert_eq!(results.len(), 3);
        assert_eq!(
            results[0].as_ref().unwrap().json().unwrap(),
            json!({"which": "first"})
        );
        assert!(results[1].is_none(), "oversized read must return None slot");
        assert_eq!(
            results[2].as_ref().unwrap().json().unwrap(),
            json!({"which": "third"})
        );
        peer.join().unwrap();
    }

    #[test]
    fn response_protocol_violations_are_classified_precisely() {
        let cases: Vec<(&str, Box<dyn FnOnce([u8; 16], &mut TcpStream) + Send>, &str)> = vec![
            (
                "wrong_correlation",
                Box::new(|_corr, stream| {
                    write_frame(stream, &ok_response([0x99; 16], SCHEMA_ID, b"{}".to_vec()))
                        .unwrap();
                }),
                "storage.v2 response correlation mismatch",
            ),
            (
                "wrong_schema",
                Box::new(|corr, stream| {
                    write_frame(stream, &ok_response(corr, SCHEMA_ID + 1, b"{}".to_vec())).unwrap();
                }),
                "storage.v2 response schema mismatch",
            ),
            (
                "non_response_frame",
                Box::new(|corr, stream| {
                    let req = Message::Request(Request {
                        correlation_id: corr,
                        deadline_unix_ms: 1,
                        owner_id: 1,
                        tenant_id: None,
                        command_id: None,
                        schema_id: SCHEMA_ID,
                        operation: "x".into(),
                        payload: Vec::new(),
                    });
                    write_frame(stream, &req).unwrap();
                }),
                "storage.v2 request answered by non-response",
            ),
            (
                "chunk_wrong_index",
                Box::new(|corr, stream| {
                    write_frame(
                        stream,
                        &Message::ResponseChunk(ResponseChunk {
                            correlation_id: corr,
                            schema_id: SCHEMA_ID,
                            payload: b"a".to_vec(),
                            stream_id: [1; 16],
                            chunk_index: 1,
                            final_chunk: true,
                        }),
                    )
                    .unwrap();
                }),
                "invalid storage.v2 response chunk sequence",
            ),
            (
                "chunk_stream_id_changed",
                Box::new(|corr, stream| {
                    write_frame(
                        stream,
                        &Message::ResponseChunk(ResponseChunk {
                            correlation_id: corr,
                            schema_id: SCHEMA_ID,
                            payload: b"a".to_vec(),
                            stream_id: [1; 16],
                            chunk_index: 0,
                            final_chunk: false,
                        }),
                    )
                    .unwrap();
                    write_frame(
                        stream,
                        &Message::ResponseChunk(ResponseChunk {
                            correlation_id: corr,
                            schema_id: SCHEMA_ID,
                            payload: b"b".to_vec(),
                            stream_id: [2; 16],
                            chunk_index: 1,
                            final_chunk: true,
                        }),
                    )
                    .unwrap();
                }),
                "storage.v2 response stream identity changed",
            ),
            (
                "terminator_without_final_chunk",
                Box::new(|corr, stream| {
                    write_frame(
                        stream,
                        &Message::ResponseChunk(ResponseChunk {
                            correlation_id: corr,
                            schema_id: SCHEMA_ID,
                            payload: b"a".to_vec(),
                            stream_id: [1; 16],
                            chunk_index: 0,
                            final_chunk: false,
                        }),
                    )
                    .unwrap();
                    write_frame(stream, &ok_response(corr, SCHEMA_ID, Vec::new())).unwrap();
                }),
                "invalid storage.v2 streamed response terminator",
            ),
            (
                "terminator_with_non_empty_payload",
                Box::new(|corr, stream| {
                    write_frame(
                        stream,
                        &Message::ResponseChunk(ResponseChunk {
                            correlation_id: corr,
                            schema_id: SCHEMA_ID,
                            payload: b"a".to_vec(),
                            stream_id: [1; 16],
                            chunk_index: 0,
                            final_chunk: true,
                        }),
                    )
                    .unwrap();
                    write_frame(stream, &ok_response(corr, SCHEMA_ID, b"extra".to_vec())).unwrap();
                }),
                "invalid storage.v2 streamed response terminator",
            ),
        ];

        for (label, respond, expected_msg) in cases {
            let (port, peer) = spawn_tcp_peer(move |mut stream| {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                accept_and_hello(&mut stream, &mut reader, SCHEMA_ID);
                let Some(Message::Request(req)) = read_msg(&mut reader) else {
                    panic!("expected request in case {label}");
                };
                respond(req.correlation_id, &mut stream);
            });
            let mut session = Session::connect(
                "127.0.0.1",
                port,
                SECRET,
                7,
                None,
                &[SCHEMA_ID],
                Duration::from_secs(5),
                None,
            )
            .expect("connect");
            match session.request_payload_bytes("op.test", b"{}", None, 1000) {
                Err(TransportError::Protocol(msg)) => {
                    assert_eq!(msg, expected_msg, "case {label}");
                }
                other => panic!("case {label}: expected Protocol({expected_msg:?}), got {other:?}"),
            }
            peer.join().unwrap();
        }
    }

    #[test]
    fn timeout_and_cancellation_interrupt_wake_blocked_session_deterministically() {
        // 1. Socket read timeout returns TransportError::Io without hanging.
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let (port_to, peer_to) = spawn_tcp_peer(move |mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            accept_and_hello(&mut stream, &mut reader, SCHEMA_ID);
            assert!(matches!(read_msg(&mut reader), Some(Message::Request(_))));
            done_rx.recv().expect("client timed out");
        });
        let mut session = Session::connect(
            "127.0.0.1",
            port_to,
            SECRET,
            7,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(5),
            None,
        )
        .expect("connect");
        // Calling set_timeout twice with identical duration exercises the cached fast path.
        session.set_timeout(Duration::from_millis(25)).unwrap();
        session.set_timeout(Duration::from_millis(25)).unwrap();
        match session.request_payload_bytes("slow.op", b"{}", None, 1000) {
            Err(TransportError::Io) => {}
            other => panic!("expected TransportError::Io on read timeout, got {other:?}"),
        }
        done_tx.send(()).unwrap();
        peer_to.join().unwrap();

        // 2. Interrupt handle via Cancellation wakes a long-timeout blocked read immediately.
        let cancel = Arc::new(Cancellation::new());
        let cancel_peer = Arc::clone(&cancel);
        let (done2_tx, done2_rx) = mpsc::channel::<()>();
        let (port_int, peer_int) = spawn_tcp_peer(move |mut stream| {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            accept_and_hello(&mut stream, &mut reader, SCHEMA_ID);
            // Reading the Request guarantees client is blocked in receive_response().
            assert!(matches!(read_msg(&mut reader), Some(Message::Request(_))));
            cancel_peer.cancel();
            done2_rx.recv().expect("client woke from interrupt");
        });
        let mut session = Session::connect(
            "127.0.0.1",
            port_int,
            SECRET,
            7,
            None,
            &[SCHEMA_ID],
            Duration::from_secs(30),
            None,
        )
        .expect("connect");
        let _binding = cancel.bind(session.interrupt_handle().expect("interrupt handle"));
        match session.request_payload_bytes("blocked.op", b"{}", None, 1000) {
            Err(TransportError::ConnectionClosed | TransportError::Io) => {}
            other => panic!("expected ConnectionClosed or Io on interrupt, got {other:?}"),
        }
        done2_tx.send(()).unwrap();
        peer_int.join().unwrap();
    }
}
