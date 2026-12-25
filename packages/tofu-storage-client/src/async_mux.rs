//! Async multiplexed `storage.v2` transport over persistent `AF_UNIX` / TCP.
//!
//! Multiplexes unlimited concurrent RPCs (reads, writes, streamed >8 MiB
//! uploads/responses, and long-lived commit watches) over one authenticated
//! persistent socket using `storage.v2`'s native 16-byte `correlation_id`:
//! - Zero `spawn_blocking` hops on the Tokio runtime;
//! - Zero arbitrary concurrency caps or debounce timers (Principles 3 & 5):
//!   the writer task opportunistically drains immediately-ready frames before
//!   a single `flush().await`;
//! - Single-flight lazy connect/reconnect via `tokio::sync::watch`;
//! - Caller timeout or [`Cancellation`] transitions its inflight slot into a
//!   discarded response stream without disrupting sibling RPCs on the
//!   shared socket;
//! - Pre-dispatch failure tracking (`TransportError::NotDispatched`) preserves
//!   exact command replay safety.

use std::collections::HashMap;
use std::io::{self, Cursor};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};

use tofu_contracts::storage_protocol::{
    derive_auth_token, encode_request_frame_into, read_frame, write_blob_chunk_frame, write_frame,
    Hello, Message, RequestRef, MAX_FRAME_BODY_BYTES, PROTOCOL_VERSION,
};

use crate::cancel::Cancellation;
use crate::contract::contract;
use crate::session::{
    response_id, upload_chunks, ResponseStream, TransportError, TransportResult, WireResponse,
};

const SOCKET_TIMEOUT_SLACK: Duration = Duration::from_secs(1);

#[derive(Clone)]
pub(crate) struct AsyncMuxConfig {
    pub host: String,
    pub port: u16,
    pub unix_socket: Option<PathBuf>,
    pub secret: Vec<u8>,
    pub owner_id: u64,
    pub tenant_id: Option<u64>,
}

enum MuxStream {
    Tcp(TcpStream),
    #[cfg(unix)]
    Unix(UnixStream),
}

enum MuxReader {
    Tcp(BufReader<tokio::net::tcp::OwnedReadHalf>),
    #[cfg(unix)]
    Unix(BufReader<tokio::net::unix::OwnedReadHalf>),
}

enum MuxWriter {
    Tcp(BufWriter<tokio::net::tcp::OwnedWriteHalf>),
    #[cfg(unix)]
    Unix(BufWriter<tokio::net::unix::OwnedWriteHalf>),
}

impl MuxStream {
    fn into_split(self) -> (MuxReader, MuxWriter) {
        match self {
            Self::Tcp(stream) => {
                let (r, w) = stream.into_split();
                (
                    MuxReader::Tcp(BufReader::new(r)),
                    MuxWriter::Tcp(BufWriter::new(w)),
                )
            }
            #[cfg(unix)]
            Self::Unix(stream) => {
                let (r, w) = stream.into_split();
                (
                    MuxReader::Unix(BufReader::new(r)),
                    MuxWriter::Unix(BufWriter::new(w)),
                )
            }
        }
    }
}

impl MuxReader {
    async fn read_frame_or_eof(&mut self) -> TransportResult<Option<Message>> {
        match self {
            Self::Tcp(r) => read_async_frame_or_eof(r).await,
            #[cfg(unix)]
            Self::Unix(r) => read_async_frame_or_eof(r).await,
        }
    }
}

impl MuxWriter {
    async fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Tcp(w) => w.write_all(bytes).await,
            #[cfg(unix)]
            Self::Unix(w) => w.write_all(bytes).await,
        }
    }

    async fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Tcp(w) => w.flush().await,
            #[cfg(unix)]
            Self::Unix(w) => w.flush().await,
        }
    }

    async fn shutdown(&mut self) {
        match self {
            Self::Tcp(w) => {
                let _ = w.shutdown().await;
            }
            #[cfg(unix)]
            Self::Unix(w) => {
                let _ = w.shutdown().await;
            }
        }
    }
}

async fn read_async_frame_or_eof<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> TransportResult<Option<Message>> {
    let mut header = [0u8; 4];
    let mut read = 0usize;
    while read < 4 {
        match reader.read(&mut header[read..]).await {
            Ok(0) if read == 0 => return Ok(None),
            Ok(0) => return Err(TransportError::ConnectionClosed),
            Ok(n) => read += n,
            Err(_) => return Err(TransportError::Io),
        }
    }
    let body_len = u32::from_be_bytes(header) as usize;
    if body_len == 0 || body_len > MAX_FRAME_BODY_BYTES {
        return Err(TransportError::Protocol(format!(
            "storage.v2 frame body length {body_len} out of bounds"
        )));
    }
    let mut frame = vec![0u8; 4 + body_len + 4];
    frame[..4].copy_from_slice(&header);
    reader
        .read_exact(&mut frame[4..])
        .await
        .map_err(|err| match err.kind() {
            io::ErrorKind::UnexpectedEof => TransportError::ConnectionClosed,
            _ => TransportError::Io,
        })?;
    let mut cursor = Cursor::new(frame.as_slice());
    read_frame(&mut cursor).map(Some).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            TransportError::ConnectionClosed
        } else {
            TransportError::Protocol(err.to_string())
        }
    })
}

async fn write_single_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    message: &Message,
) -> TransportResult<()> {
    let mut raw = Vec::new();
    write_frame(&mut raw, message).map_err(|e| TransportError::Codec(e.to_string()))?;
    writer
        .write_all(&raw)
        .await
        .map_err(|_| TransportError::Io)?;
    writer.flush().await.map_err(|_| TransportError::Io)
}

fn validate_loopback_addrs(addrs: &[SocketAddr]) -> io::Result<()> {
    if addrs.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "no loopback address resolved",
        ));
    }
    for addr in addrs {
        if !tofu_contracts::net::is_loopback_or_mapped(addr.ip()) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing non-loopback address {addr}"),
            ));
        }
    }
    Ok(())
}

async fn run_before_deadline<T, F>(
    deadline: tokio::time::Instant,
    timeout_msg: &'static str,
    fut: F,
) -> io::Result<T>
where
    F: std::future::Future<Output = io::Result<T>>,
{
    tokio::time::timeout_at(deadline, fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, timeout_msg))?
}

async fn connect_tcp_loopback(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let deadline = tokio::time::Instant::now() + timeout;
    let addrs: Vec<SocketAddr> = run_before_deadline(
        deadline,
        "loopback DNS lookup timed out",
        tokio::net::lookup_host((host, port)),
    )
    .await?
    .collect();
    validate_loopback_addrs(&addrs)?;
    let mut last_error = None;
    for addr in addrs {
        match run_before_deadline(
            deadline,
            "loopback TCP connect timed out",
            TcpStream::connect(addr),
        )
        .await
        {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::TimedOut {
                    return Err(err);
                }
                #[cfg(target_os = "linux")]
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EADDRINUSE | libc::EADDRNOTAVAIL)
                ) && addr.is_ipv4()
                {
                    if let Ok(sock) = TcpSocket::new_v4() {
                        let source = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 0);
                        if sock.bind(source).is_ok() {
                            match run_before_deadline(
                                deadline,
                                "loopback TCP connect timed out",
                                sock.connect(addr),
                            )
                            .await
                            {
                                Ok(stream) => {
                                    let _ = stream.set_nodelay(true);
                                    return Ok(stream);
                                }
                                Err(retry_err) if retry_err.kind() == io::ErrorKind::TimedOut => {
                                    return Err(retry_err);
                                }
                                Err(_) => {}
                            }
                        }
                    }
                }
                last_error = Some(err);
            }
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("no loopback address resolved")))
}

async fn connect_split_and_handshake(
    config: &AsyncMuxConfig,
    timeout: Duration,
) -> TransportResult<(MuxReader, MuxWriter, u32)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let remaining = || deadline.saturating_duration_since(tokio::time::Instant::now());
    #[cfg(unix)]
    let stream = if let Some(ref sock_path) = config.unix_socket {
        match tokio::time::timeout(remaining(), UnixStream::connect(sock_path)).await {
            Ok(Ok(unix)) => MuxStream::Unix(unix),
            Ok(Err(err))
                if matches!(
                    err.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) =>
            {
                MuxStream::Tcp(
                    connect_tcp_loopback(&config.host, config.port, remaining())
                        .await
                        .map_err(|_| TransportError::Io)?,
                )
            }
            Ok(Err(_)) | Err(_) => return Err(TransportError::Io),
        }
    } else {
        MuxStream::Tcp(
            connect_tcp_loopback(&config.host, config.port, remaining())
                .await
                .map_err(|_| TransportError::Io)?,
        )
    };
    #[cfg(not(unix))]
    let stream = MuxStream::Tcp(
        connect_tcp_loopback(&config.host, config.port, remaining())
            .await
            .map_err(|_| TransportError::Io)?,
    );

    let (mut reader, mut writer) = stream.into_split();
    let correlation_id = make_correlation(1);
    let schema_ids = vec![contract().storage_schema_version];
    let auth_token =
        derive_auth_token(&config.secret).map_err(|err| TransportError::Codec(err.to_string()))?;
    let hello = Message::Hello(Hello {
        correlation_id,
        minimum_version: PROTOCOL_VERSION,
        maximum_version: PROTOCOL_VERSION,
        schema_ids: schema_ids.clone(),
        auth_token,
    });
    match &mut writer {
        MuxWriter::Tcp(w) => write_single_frame(w, &hello).await?,
        #[cfg(unix)]
        MuxWriter::Unix(w) => write_single_frame(w, &hello).await?,
    }
    let reply = reader
        .read_frame_or_eof()
        .await?
        .ok_or(TransportError::ConnectionClosed)?;
    let Message::Response(response) = reply else {
        return Err(TransportError::Protocol(
            "storage.v2 Hello answered by non-response".to_owned(),
        ));
    };
    if response.correlation_id != correlation_id {
        return Err(TransportError::Protocol(
            "storage.v2 Hello correlation mismatch".to_owned(),
        ));
    }
    if response.status != 0 {
        return Err(TransportError::Wire {
            code: response
                .error_code
                .unwrap_or_else(|| "database_protocol_error".to_owned()),
            message: response
                .error_message
                .unwrap_or_else(|| "storage.v2 Hello refused".to_owned()),
            retryable: response.retryable,
        });
    }
    if !schema_ids.contains(&response.schema_id) {
        return Err(TransportError::Protocol(
            "storage.v2 negotiated unknown schema".to_owned(),
        ));
    }
    Ok((reader, writer, response.schema_id))
}

fn make_correlation(counter: u32) -> [u8; 16] {
    let mut id = [0u8; 16];
    id[..10].copy_from_slice(b"tofu-amux-");
    id[10..14].copy_from_slice(&counter.to_be_bytes());
    id[14] = 1;
    id[15] = 1;
    id
}

struct OutboundFrame {
    /// Pre-encoded framed bytes (1 frame for normal RPCs, N+1 frames for >8 MiB
    /// streamed BlobChunk uploads).
    frames: Vec<Vec<u8>>,
    /// Writer, cancellation and connection failure race to claim this frame.
    /// Only a winner that prevents the write can report NotDispatched.
    claimed: Arc<AtomicBool>,
}

type Inflight = Arc<StdMutex<HashMap<[u8; 16], InflightEntry>>>;

struct InflightEntry {
    stream: ResponseStream,
    tx: Option<oneshot::Sender<TransportResult<WireResponse>>>,
    claimed: Arc<AtomicBool>,
}

struct MuxConnection {
    schema_id: u32,
    counter: AtomicU32,
    outbound_tx: mpsc::UnboundedSender<OutboundFrame>,
    inflight: Inflight,
    closed: Arc<AtomicBool>,
    reader_abort: tokio::task::AbortHandle,
    writer_abort: tokio::task::AbortHandle,
}

impl MuxConnection {
    fn next_correlation(&self) -> [u8; 16] {
        loop {
            let next = self.counter.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if next != 0 && next != 1 {
                return make_correlation(next);
            }
        }
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.outbound_tx.is_closed()
    }

    fn fail_all(&self, kind: FailureKind) {
        self.closed.store(true, Ordering::Release);
        let drained = std::mem::take(&mut *self.inflight.lock().unwrap_or_else(|p| p.into_inner()));
        for entry in drained.into_values() {
            if let Some(tx) = entry.tx {
                let error = if entry.claimed.swap(true, Ordering::AcqRel) {
                    kind.to_error()
                } else {
                    TransportError::NotDispatched
                };
                let _ = tx.send(Err(error));
            }
        }
    }

    fn shutdown(&self) {
        self.fail_all(FailureKind::ConnectionClosed);
        self.reader_abort.abort();
        self.writer_abort.abort();
    }
}

enum FailureKind {
    ConnectionClosed,
    Io,
    Protocol(String),
}

impl FailureKind {
    fn to_error(&self) -> TransportError {
        match self {
            Self::ConnectionClosed => TransportError::ConnectionClosed,
            Self::Io => TransportError::Io,
            Self::Protocol(detail) => TransportError::Protocol(detail.clone()),
        }
    }
}

struct PendingResponse {
    inflight: Inflight,
    correlation_id: [u8; 16],
    rx: oneshot::Receiver<TransportResult<WireResponse>>,
    completed: bool,
}

impl PendingResponse {
    async fn receive(
        mut self,
        budget: Duration,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<WireResponse> {
        let wait = tokio::time::timeout(budget, &mut self.rx);
        let outcome = if let Some(cancel) = cancellation {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(self.abandon(TransportError::Io)),
                result = wait => result,
            }
        } else {
            wait.await
        };
        let reply = match outcome {
            Ok(reply) => reply,
            Err(_) => return Err(self.abandon(TransportError::Timeout)),
        };
        self.completed = true;
        reply.map_err(|_| TransportError::ConnectionClosed)?
    }

    fn abandon(&mut self, claimed: TransportError) -> TransportError {
        self.completed = true;
        let mut map = self.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(entry) = map.get_mut(&self.correlation_id) {
            if !entry.claimed.swap(true, Ordering::AcqRel) {
                map.remove(&self.correlation_id);
                return TransportError::NotDispatched;
            }
            entry.tx = None;
            entry.stream.discard();
        }
        claimed
    }
}

impl Drop for PendingResponse {
    fn drop(&mut self) {
        if !self.completed {
            self.abandon(TransportError::Io);
        }
    }
}

#[derive(Clone)]
enum HandshakeFailure {
    Wire {
        code: String,
        message: String,
        retryable: bool,
    },
    Protocol(String),
}

impl HandshakeFailure {
    fn into_transport_error(self) -> TransportError {
        match self {
            Self::Wire {
                code,
                message,
                retryable,
            } => TransportError::Wire {
                code,
                message,
                retryable,
            },
            Self::Protocol(detail) => TransportError::Protocol(detail),
        }
    }
}

type HandshakeWatch = Option<Result<Arc<MuxConnection>, HandshakeFailure>>;

enum SlotState {
    Idle,
    Connected(Arc<MuxConnection>),
    Connecting(u64, watch::Receiver<HandshakeWatch>),
    Closed,
}

pub(crate) struct AsyncMuxClient {
    config: AsyncMuxConfig,
    slot: Arc<StdMutex<SlotState>>,
    connecting_gen: AtomicU64,
}

impl AsyncMuxClient {
    pub(crate) fn new(config: AsyncMuxConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            slot: Arc::new(StdMutex::new(SlotState::Idle)),
            connecting_gen: AtomicU64::new(0),
        })
    }

    pub(crate) fn close(&self) {
        let prev = {
            let mut guard = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::replace(&mut *guard, SlotState::Closed)
        };
        if let SlotState::Connected(conn) = prev {
            conn.shutdown();
        }
    }

    fn evict_if_same(slot: &Arc<StdMutex<SlotState>>, dead: &Arc<MuxConnection>) {
        let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let SlotState::Connected(ref current) = *guard {
            if Arc::ptr_eq(current, dead) {
                *guard = SlotState::Idle;
            }
        }
    }

    async fn get_connection(&self, timeout: Duration) -> TransportResult<Arc<MuxConnection>> {
        enum Action {
            Ready(Arc<MuxConnection>),
            Wait(watch::Receiver<HandshakeWatch>),
            Connect(u64, watch::Sender<HandshakeWatch>),
            Closed,
        }
        let action = {
            let mut guard = self
                .slot
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match &*guard {
                SlotState::Closed => Action::Closed,
                SlotState::Connected(conn) if !conn.is_closed() => Action::Ready(Arc::clone(conn)),
                // A cancelled leader drops its sender. The next caller takes
                // over instead of waiting on a permanently closed channel.
                SlotState::Connecting(_, rx) if rx.has_changed().is_ok() => {
                    Action::Wait(rx.clone())
                }
                SlotState::Idle | SlotState::Connected(_) | SlotState::Connecting(_, _) => {
                    let gen_id = self.connecting_gen.fetch_add(1, Ordering::Relaxed) + 1;
                    let (tx, rx) = watch::channel(None);
                    *guard = SlotState::Connecting(gen_id, rx);
                    Action::Connect(gen_id, tx)
                }
            }
        };
        match action {
            Action::Closed => Err(TransportError::NotDispatched),
            Action::Ready(conn) => Ok(conn),
            Action::Wait(mut rx) => {
                if let Some(outcome) = rx.borrow().clone() {
                    return outcome.map_err(HandshakeFailure::into_transport_error);
                }
                match tokio::time::timeout(timeout, rx.changed()).await {
                    Ok(Ok(())) => match rx.borrow().clone() {
                        Some(outcome) => outcome.map_err(HandshakeFailure::into_transport_error),
                        None => Err(TransportError::NotDispatched),
                    },
                    _ => Err(TransportError::NotDispatched),
                }
            }
            Action::Connect(gen_id, tx) => {
                let (reader, writer, schema_id) = match tokio::time::timeout(
                    timeout,
                    connect_split_and_handshake(&self.config, timeout),
                )
                .await
                {
                    Ok(Ok(connected)) => connected,
                    Ok(Err(err @ (TransportError::Wire { .. } | TransportError::Protocol(_)))) => {
                        let failure = match &err {
                            TransportError::Wire {
                                code,
                                message,
                                retryable,
                            } => HandshakeFailure::Wire {
                                code: code.clone(),
                                message: message.clone(),
                                retryable: *retryable,
                            },
                            TransportError::Protocol(detail) => {
                                HandshakeFailure::Protocol(detail.clone())
                            }
                            _ => HandshakeFailure::Protocol(String::new()),
                        };
                        {
                            let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
                            if matches!(*slot, SlotState::Connecting(g, _) if g == gen_id) {
                                *slot = SlotState::Idle;
                            }
                        }
                        let _ = tx.send(Some(Err(failure)));
                        return Err(err);
                    }
                    _ => {
                        let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
                        if matches!(*slot, SlotState::Connecting(g, _) if g == gen_id) {
                            *slot = SlotState::Idle;
                        }
                        return Err(TransportError::NotDispatched);
                    }
                };
                let mut slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
                if matches!(*slot, SlotState::Closed) {
                    return Err(TransportError::NotDispatched);
                }
                let conn = self.spawn_connection(reader, writer, schema_id);
                *slot = SlotState::Connected(Arc::clone(&conn));
                let _ = tx.send(Some(Ok(Arc::clone(&conn))));
                Ok(conn)
            }
        }
    }

    fn spawn_connection(
        &self,
        mut reader: MuxReader,
        mut writer: MuxWriter,
        schema_id: u32,
    ) -> Arc<MuxConnection> {
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<OutboundFrame>();
        let inflight = Arc::new(StdMutex::new(HashMap::<[u8; 16], InflightEntry>::new()));
        let closed = Arc::new(AtomicBool::new(false));
        let slot_for_reader = Arc::clone(&self.slot);
        let slot_for_writer = Arc::clone(&self.slot);

        let conn_holder_r: Arc<StdMutex<Option<Arc<MuxConnection>>>> =
            Arc::new(StdMutex::new(None));
        let conn_holder_w = Arc::clone(&conn_holder_r);
        let conn_holder_reader = Arc::clone(&conn_holder_r);
        // A peer can close immediately after Hello. Both failure paths need
        // the connection handles before retiring the other task.
        let mut starting = conn_holder_r.lock().unwrap_or_else(|p| p.into_inner());
        let inflight_r = Arc::clone(&inflight);
        let closed_w = Arc::clone(&closed);

        // Writer task: opportunistically drains all immediately-ready frames
        // into the BufWriter before one flush().await (zero timers/knobs).
        let writer_handle = tokio::spawn(async move {
            while let Some(first) = outbound_rx.recv().await {
                if closed_w.load(Ordering::Acquire) {
                    break;
                }
                // Snapshot the ready count so continuous producers cannot
                // postpone this flush. Release each frame as soon as written.
                let ready = outbound_rx.len();
                let queued = std::iter::from_fn(|| outbound_rx.try_recv().ok()).take(ready);
                let mut write_failed = false;
                for item in std::iter::once(first).chain(queued) {
                    if item.claimed.swap(true, Ordering::AcqRel) {
                        continue;
                    }
                    for raw in &item.frames {
                        if writer.write_all(raw).await.is_err() {
                            write_failed = true;
                            break;
                        }
                    }
                    if write_failed {
                        break;
                    }
                }
                if !write_failed && writer.flush().await.is_err() {
                    write_failed = true;
                }
                if write_failed {
                    writer.shutdown().await;
                    if let Some(conn) = conn_holder_w
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .clone()
                    {
                        Self::evict_if_same(&slot_for_writer, &conn);
                        conn.fail_all(FailureKind::Io);
                        conn.reader_abort.abort();
                    }
                    return;
                }
            }
            writer.shutdown().await;
        });

        // Reader task: demultiplexes ResponseChunk / Response frames by correlation_id.
        let reader_handle = tokio::spawn(async move {
            let terminal = loop {
                match reader.read_frame_or_eof().await {
                    Ok(None) => break FailureKind::ConnectionClosed,
                    Ok(Some(message)) => {
                        if let Err(proto) = dispatch_incoming_frame(schema_id, &inflight_r, message)
                        {
                            break FailureKind::Protocol(proto);
                        }
                    }
                    Err(TransportError::ConnectionClosed) => break FailureKind::ConnectionClosed,
                    Err(TransportError::Protocol(detail)) => break FailureKind::Protocol(detail),
                    Err(_) => break FailureKind::Io,
                }
            };
            if let Some(conn) = conn_holder_reader
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone()
            {
                Self::evict_if_same(&slot_for_reader, &conn);
                conn.fail_all(terminal);
                conn.writer_abort.abort();
            }
        });

        let conn = Arc::new(MuxConnection {
            schema_id,
            counter: AtomicU32::new(1),
            outbound_tx,
            inflight,
            closed,
            reader_abort: reader_handle.abort_handle(),
            writer_abort: writer_handle.abort_handle(),
        });
        *starting = Some(Arc::clone(&conn));
        conn
    }

    pub(crate) async fn request_bytes(
        &self,
        operation: &str,
        payload_bytes: &[u8],
        command_id: Option<&str>,
        timeout: Duration,
        deadline_unix_ms: u64,
        cancellation: Option<&Cancellation>,
    ) -> TransportResult<WireResponse> {
        let connecting = self.get_connection(timeout);
        let conn = if let Some(cancel) = cancellation {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(TransportError::NotDispatched),
                result = connecting => result?,
            }
        } else {
            connecting.await?
        };
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(TransportError::NotDispatched);
        }
        self.enqueue(
            &conn,
            operation,
            payload_bytes,
            command_id,
            deadline_unix_ms,
        )?
        .receive(timeout.saturating_add(SOCKET_TIMEOUT_SLACK), cancellation)
        .await
    }

    fn enqueue(
        &self,
        conn: &MuxConnection,
        operation: &str,
        payload: &[u8],
        command_id: Option<&str>,
        deadline_unix_ms: u64,
    ) -> TransportResult<PendingResponse> {
        let correlation_id = conn.next_correlation();
        let frames = build_request_frames(RequestRef {
            correlation_id,
            schema_id: conn.schema_id,
            owner_id: self.config.owner_id,
            tenant_id: self.config.tenant_id,
            operation,
            command_id,
            deadline_unix_ms,
            payload,
        })?;
        let (tx, rx) = oneshot::channel();
        let claimed = Arc::new(AtomicBool::new(false));
        let mut map = conn.inflight.lock().unwrap_or_else(|p| p.into_inner());
        if conn.is_closed() {
            return Err(TransportError::NotDispatched);
        }
        let std::collections::hash_map::Entry::Vacant(slot) = map.entry(correlation_id) else {
            return Err(TransportError::NotDispatched);
        };
        slot.insert(InflightEntry {
            stream: ResponseStream::default(),
            tx: Some(tx),
            claimed: Arc::clone(&claimed),
        });
        let outbound = OutboundFrame { frames, claimed };
        if conn.outbound_tx.send(outbound).is_err() {
            map.remove(&correlation_id);
            return Err(TransportError::NotDispatched);
        }
        Ok(PendingResponse {
            inflight: Arc::clone(&conn.inflight),
            correlation_id,
            rx,
            completed: false,
        })
    }

    /// Enqueue the entire batch before awaiting replies under a shared deadline.
    pub(crate) async fn request_many_bytes(
        &self,
        requests: &[(String, Vec<u8>)],
        timeout: Duration,
        deadline_unix_ms: u64,
    ) -> TransportResult<Vec<TransportResult<WireResponse>>> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.get_connection(timeout).await?;
        let pending: Vec<_> = requests
            .iter()
            .map(|(operation, body)| self.enqueue(&conn, operation, body, None, deadline_unix_ms))
            .collect();
        let started = tokio::time::Instant::now();
        let budget = timeout.saturating_add(SOCKET_TIMEOUT_SLACK);
        let mut outcomes = Vec::with_capacity(pending.len());
        for item in pending {
            outcomes.push(match item {
                Ok(reply) => {
                    reply
                        .receive(budget.saturating_sub(started.elapsed()), None)
                        .await
                }
                Err(error) => Err(error),
            });
        }
        Ok(outcomes)
    }
}

fn build_request_frames(mut request: RequestRef<'_>) -> TransportResult<Vec<Vec<u8>>> {
    let chunks = upload_chunks(&mut request)?;
    let mut frames = Vec::with_capacity(chunks.len() + 1);
    let mut scratch = Vec::new();
    let codec = |e: io::Error| TransportError::Codec(e.to_string());
    for chunk in chunks {
        let mut raw = Vec::new();
        write_blob_chunk_frame(&mut raw, &chunk, &mut scratch).map_err(codec)?;
        frames.push(raw);
    }
    let mut raw = Vec::new();
    encode_request_frame_into(&mut raw, &request).map_err(codec)?;
    frames.push(raw);
    Ok(frames)
}

fn dispatch_incoming_frame(
    expected_schema_id: u32,
    inflight: &Inflight,
    message: Message,
) -> Result<(), String> {
    let id = response_id(&message, expected_schema_id)?;
    let mut map = inflight.lock().unwrap_or_else(|p| p.into_inner());
    let Some(entry) = map.get_mut(&id) else {
        return Err("storage.v2 response correlation mismatch".to_owned());
    };
    // Keep a malformed reply registered so fail_all delivers the protocol
    // violation to this caller too. Dropping its sender would look like EOF.
    if let Some(wire) = entry.stream.accept(message)? {
        let tx = entry.tx.take();
        map.remove(&id);
        drop(map);
        if let Some(tx) = tx {
            let _ = tx.send(Ok(wire));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn peer() -> (tokio::net::TcpListener, Arc<AsyncMuxClient>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mux = AsyncMuxClient::new(AsyncMuxConfig {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            unix_socket: None,
            secret: vec![b'x'; 32],
            owner_id: 1,
            tenant_id: None,
        });
        (listener, mux)
    }

    #[tokio::test]
    async fn dropping_first_handshake_allows_the_next_caller_to_connect() {
        let (listener, mux) = peer().await;
        for _ in 0..2 {
            // Drop the leading future as soon as the peer accepts, before Hello replies.
            tokio::select! {
                accepted = listener.accept() => { accepted.unwrap(); }
                _ = mux.get_connection(Duration::from_secs(5)) => panic!("no new handshake"),
            }
        }
    }

    #[tokio::test]
    async fn a_cancelled_queued_request_never_reaches_the_peer() {
        let (listener, mux) = peer().await;
        let socket = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (mut peer, _) = listener.accept().await.unwrap();
        let (reader, writer) = MuxStream::Tcp(socket).into_split();
        let conn = mux.spawn_connection(reader, writer, contract().storage_schema_version);
        // On this single-threaded runtime neither request can be written until we yield.
        let first = mux
            .enqueue(&conn, "record.put", b"{}", Some("first"), 1)
            .unwrap();
        let cancel = Cancellation::new();
        cancel.cancel();
        assert!(matches!(
            first.receive(Duration::from_secs(5), Some(&cancel)).await,
            Err(TransportError::NotDispatched)
        ));
        let second = mux.enqueue(&conn, "record.get", b"{}", None, 1).unwrap();
        let Some(Message::Request(request)) = read_async_frame_or_eof(&mut peer).await.unwrap()
        else {
            panic!("expected the second request");
        };
        assert_eq!(request.correlation_id, second.correlation_id);
        conn.shutdown();
    }

    #[tokio::test]
    async fn connect_tcp_loopback_validates_loopback_and_rejects_non_loopback() {
        for ok in ["127.0.0.1:7000", "[::1]:7000", "[::ffff:127.0.0.1]:7000"] {
            let addr: SocketAddr = ok.parse().unwrap();
            assert!(
                validate_loopback_addrs(&[addr]).is_ok(),
                "expected loopback {ok} to be accepted"
            );
        }
        for bad in ["192.0.2.1:7000", "[::ffff:10.0.0.1]:7000", "10.0.0.1:7000"] {
            let addr: SocketAddr = bad.parse().unwrap();
            let err = validate_loopback_addrs(&[addr])
                .expect_err(&format!("expected non-loopback {bad} to be rejected"));
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
        let mixed = [
            "127.0.0.1:7000".parse().unwrap(),
            "192.0.2.1:7000".parse().unwrap(),
        ];
        assert_eq!(
            validate_loopback_addrs(&mixed).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(validate_loopback_addrs(&[]).is_err());

        for bad_host in ["192.0.2.1", "::ffff:10.0.0.1"] {
            let res = tokio::time::timeout(
                Duration::from_millis(300),
                connect_tcp_loopback(bad_host, 80, Duration::from_millis(100)),
            )
            .await
            .expect("non-loopback rejection must not hang");
            let err = res.expect_err(&format!("expected {bad_host} to be rejected"));
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let _stream = connect_tcp_loopback("127.0.0.1", port, Duration::from_secs(2))
            .await
            .expect("127.0.0.1 listener should connect");
    }

    #[tokio::test]
    async fn connect_tcp_loopback_honors_short_timeout() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(30);
        let outcome = tokio::time::timeout(
            Duration::from_millis(300),
            run_before_deadline(
                deadline,
                "loopback TCP connect timed out",
                std::future::pending::<io::Result<TcpStream>>(),
            ),
        )
        .await
        .expect("run_before_deadline must time out promptly");
        let err = outcome.expect_err("stalled connect must fail with TimedOut");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test]
    async fn mid_header_and_mid_frame_eof_classify_as_connection_closed() {
        let mut partial_header = Cursor::new(&[0u8, 1u8][..]);
        assert!(matches!(
            read_async_frame_or_eof(&mut partial_header).await,
            Err(TransportError::ConnectionClosed)
        ));

        let mut partial_body = Vec::new();
        partial_body.extend_from_slice(&32u32.to_be_bytes());
        partial_body.extend_from_slice(&[0xAA; 10]);
        let mut cursor = Cursor::new(partial_body.as_slice());
        assert!(matches!(
            read_async_frame_or_eof(&mut cursor).await,
            Err(TransportError::ConnectionClosed)
        ));

        // Intact invalid length frame still classifies as Protocol.
        let mut zero_len = Cursor::new(&[0u8, 0, 0, 0][..]);
        assert!(matches!(
            read_async_frame_or_eof(&mut zero_len).await,
            Err(TransportError::Protocol(_))
        ));
    }

    #[tokio::test]
    async fn handshake_waiters_receive_deterministic_wire_refusal() {
        let (listener, mux) = peer().await;
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let Some(Message::Hello(hello)) = read_async_frame_or_eof(&mut socket).await.unwrap()
            else {
                panic!("expected Hello");
            };
            let reply = Message::Response(tofu_contracts::storage_protocol::Response {
                correlation_id: hello.correlation_id,
                schema_id: contract().storage_schema_version,
                status: 1,
                payload: Vec::new(),
                error_code: Some("database_forbidden".to_owned()),
                error_message: Some("invalid auth token".to_owned()),
                retryable: false,
            });
            write_single_frame(&mut socket, &reply).await.unwrap();
        });

        let mux1 = Arc::clone(&mux);
        let mux2 = Arc::clone(&mux);
        let (r1, r2) = tokio::join!(
            mux1.get_connection(Duration::from_secs(5)),
            mux2.get_connection(Duration::from_secs(5)),
        );
        server.await.unwrap();

        for res in [r1, r2] {
            match res {
                Err(TransportError::Wire {
                    code,
                    message,
                    retryable,
                }) => {
                    assert_eq!(code, "database_forbidden");
                    assert_eq!(message, "invalid auth token");
                    assert!(!retryable);
                }
                Ok(_) => panic!("expected handshake refusal"),
                Err(other) => panic!("expected TransportError::Wire, got {other:?}"),
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn missing_unix_socket_falls_back_directly_to_tcp_without_stat() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let missing_path =
            std::env::temp_dir().join(format!("tofu-amux-missing-{}.sock", uuid::Uuid::new_v4()));
        let mux = AsyncMuxClient::new(AsyncMuxConfig {
            host: "127.0.0.1".into(),
            port,
            unix_socket: Some(missing_path),
            secret: vec![b'x'; 32],
            owner_id: 1,
            tenant_id: None,
        });
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let Some(Message::Hello(hello)) = read_async_frame_or_eof(&mut socket).await.unwrap()
            else {
                panic!("expected Hello");
            };
            let reply = Message::Response(tofu_contracts::storage_protocol::Response {
                correlation_id: hello.correlation_id,
                schema_id: contract().storage_schema_version,
                status: 0,
                payload: Vec::new(),
                error_code: None,
                error_message: None,
                retryable: false,
            });
            write_single_frame(&mut socket, &reply).await.unwrap();
            socket
        });
        let conn = mux.get_connection(Duration::from_secs(5)).await.unwrap();
        let _server_socket = server.await.unwrap();
        conn.shutdown();
    }
}
