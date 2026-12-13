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
//!   lightweight `Discarded` tombstone without disrupting sibling RPCs on the
//!   shared socket;
//! - Pre-dispatch failure tracking (`TransportError::NotDispatched`) preserves
//!   exact command replay safety.

use std::collections::HashMap;
use std::io::{self, Cursor};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
#[cfg(unix)]
use tokio::net::UnixStream;
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::{mpsc, oneshot, watch};

use tofu_contracts::storage_protocol::{
    derive_auth_token, read_frame, write_frame, BlobChunk, Hello, Message, Request, Response,
    MAX_BLOB_CHUNK_BYTES, MAX_FRAME_BODY_BYTES, MAX_PAYLOAD_BYTES, PROTOCOL_VERSION,
};

use crate::cancel::Cancellation;
use crate::contract::contract;
use crate::session::{TransportError, TransportResult, WireResponse};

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
            Ok(0) => {
                return Err(TransportError::Protocol(
                    "storage.v2 frame header truncated at EOF".to_owned(),
                ))
            }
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
            io::ErrorKind::UnexpectedEof => {
                TransportError::Protocol("storage.v2 frame truncated at EOF".to_owned())
            }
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

async fn connect_tcp_loopback(host: &str, port: u16) -> io::Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port)).await?.collect();
    let mut last_error = None;
    for addr in addrs {
        match TcpStream::connect(addr).await {
            Ok(stream) => {
                let _ = stream.set_nodelay(true);
                return Ok(stream);
            }
            Err(err) => {
                #[cfg(target_os = "linux")]
                if matches!(
                    err.raw_os_error(),
                    Some(libc::EADDRINUSE | libc::EADDRNOTAVAIL)
                ) && addr.is_ipv4()
                {
                    if let Ok(sock) = TcpSocket::new_v4() {
                        let source = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)), 0);
                        if sock.bind(source).is_ok() {
                            if let Ok(stream) = sock.connect(addr).await {
                                let _ = stream.set_nodelay(true);
                                return Ok(stream);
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
) -> TransportResult<(MuxReader, MuxWriter, u32)> {
    #[cfg(unix)]
    let stream = if let Some(ref sock_path) = config.unix_socket {
        if sock_path.exists() {
            match UnixStream::connect(sock_path).await {
                Ok(unix) => MuxStream::Unix(unix),
                Err(_) => MuxStream::Tcp(
                    connect_tcp_loopback(&config.host, config.port)
                        .await
                        .map_err(|_| TransportError::Io)?,
                ),
            }
        } else {
            MuxStream::Tcp(
                connect_tcp_loopback(&config.host, config.port)
                    .await
                    .map_err(|_| TransportError::Io)?,
            )
        }
    } else {
        MuxStream::Tcp(
            connect_tcp_loopback(&config.host, config.port)
                .await
                .map_err(|_| TransportError::Io)?,
        )
    };
    #[cfg(not(unix))]
    let stream = MuxStream::Tcp(
        connect_tcp_loopback(&config.host, config.port)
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
    dispatched: Arc<AtomicBool>,
}

enum InflightEntry {
    Active {
        tx: oneshot::Sender<TransportResult<WireResponse>>,
        dispatched: Arc<AtomicBool>,
        streamed: Vec<u8>,
        stream_id: Option<[u8; 16]>,
        chunks: u32,
        final_seen: bool,
    },
    /// Caller timed out or cancelled before the peer answered: keep validating
    /// wire framing and discard bytes without tearing down sibling RPCs.
    Discarded {
        stream_id: Option<[u8; 16]>,
        chunks: u32,
        final_seen: bool,
    },
}

struct MuxConnection {
    schema_id: u32,
    counter: AtomicU32,
    outbound_tx: mpsc::UnboundedSender<OutboundFrame>,
    inflight: Arc<StdMutex<HashMap<[u8; 16], InflightEntry>>>,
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
        let drained: Vec<InflightEntry> = {
            let mut map = self
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.drain().map(|(_, entry)| entry).collect()
        };
        for entry in drained {
            if let InflightEntry::Active { tx, dispatched, .. } = entry {
                let err = if !dispatched.load(Ordering::Acquire) {
                    TransportError::NotDispatched
                } else {
                    kind.to_error()
                };
                let _ = tx.send(Err(err));
            }
        }
    }

    fn shutdown(&self) {
        self.fail_all(FailureKind::ConnectionClosed);
        self.reader_abort.abort();
        self.writer_abort.abort();
    }
}

#[derive(Clone)]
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

struct InflightGuard {
    inflight: Arc<StdMutex<HashMap<[u8; 16], InflightEntry>>>,
    correlation_id: [u8; 16],
    completed: bool,
}

impl InflightGuard {
    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let mut map = self
            .inflight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(entry) = map.get_mut(&self.correlation_id) {
            if let InflightEntry::Active {
                stream_id,
                chunks,
                final_seen,
                ..
            } = entry
            {
                let (sid, c, fin) = (*stream_id, *chunks, *final_seen);
                *entry = InflightEntry::Discarded {
                    stream_id: sid,
                    chunks: c,
                    final_seen: fin,
                };
            }
        }
    }
}

enum SlotState {
    Idle,
    Connected(Arc<MuxConnection>),
    Connecting(watch::Receiver<Option<Result<Arc<MuxConnection>, FailureKind>>>),
    Closed,
}

pub(crate) struct AsyncMuxClient {
    config: AsyncMuxConfig,
    slot: Arc<StdMutex<SlotState>>,
}

impl AsyncMuxClient {
    pub(crate) fn new(config: AsyncMuxConfig) -> Arc<Self> {
        Arc::new(Self {
            config,
            slot: Arc::new(StdMutex::new(SlotState::Idle)),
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
            Wait(watch::Receiver<Option<Result<Arc<MuxConnection>, FailureKind>>>),
            Connect(watch::Sender<Option<Result<Arc<MuxConnection>, FailureKind>>>),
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
                SlotState::Connecting(rx) => Action::Wait(rx.clone()),
                SlotState::Idle | SlotState::Connected(_) => {
                    let (tx, rx) = watch::channel(None);
                    *guard = SlotState::Connecting(rx);
                    Action::Connect(tx)
                }
            }
        };
        match action {
            Action::Closed => Err(TransportError::NotDispatched),
            Action::Ready(conn) => Ok(conn),
            Action::Wait(mut rx) => {
                let waited = tokio::time::timeout(timeout, async {
                    loop {
                        if let Some(res) = rx.borrow().clone() {
                            return Ok(res);
                        }
                        if rx.changed().await.is_err() {
                            return Err(TransportError::NotDispatched);
                        }
                    }
                })
                .await;
                match waited {
                    Ok(Ok(Ok(conn))) => Ok(conn),
                    Ok(Ok(Err(_))) => Err(TransportError::NotDispatched),
                    Ok(Err(e)) => Err(e),
                    Err(_) => Err(TransportError::NotDispatched),
                }
            }
            Action::Connect(tx) => {
                let connect_res =
                    tokio::time::timeout(timeout, connect_split_and_handshake(&self.config)).await;
                match connect_res {
                    Ok(Ok((reader, writer, schema_id))) => {
                        let conn = self.spawn_connection(reader, writer, schema_id);
                        {
                            let mut guard = self
                                .slot
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if matches!(*guard, SlotState::Closed) {
                                drop(guard);
                                conn.shutdown();
                                let _ = tx.send(Some(Err(FailureKind::ConnectionClosed)));
                                return Err(TransportError::NotDispatched);
                            }
                            *guard = SlotState::Connected(Arc::clone(&conn));
                        }
                        let _ = tx.send(Some(Ok(Arc::clone(&conn))));
                        Ok(conn)
                    }
                    Ok(Err(err)) => {
                        {
                            let mut guard = self
                                .slot
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if matches!(*guard, SlotState::Connecting(_)) {
                                *guard = SlotState::Idle;
                            }
                        }
                        let _ = tx.send(Some(Err(FailureKind::Io)));
                        Err(match err {
                            TransportError::Wire { .. } | TransportError::Protocol(_) => err,
                            _ => TransportError::NotDispatched,
                        })
                    }
                    Err(_) => {
                        {
                            let mut guard = self
                                .slot
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if matches!(*guard, SlotState::Connecting(_)) {
                                *guard = SlotState::Idle;
                            }
                        }
                        let _ = tx.send(Some(Err(FailureKind::Io)));
                        Err(TransportError::NotDispatched)
                    }
                }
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
        let inflight_r = Arc::clone(&inflight);
        let closed_w = Arc::clone(&closed);

        // Writer task: opportunistically drains all immediately-ready frames
        // into the BufWriter before one flush().await (zero timers/knobs).
        let writer_handle = tokio::spawn(async move {
            while let Some(first) = outbound_rx.recv().await {
                if closed_w.load(Ordering::Acquire) {
                    break;
                }
                let mut batch = Vec::with_capacity(8);
                batch.push(first);
                while let Ok(next) = outbound_rx.try_recv() {
                    batch.push(next);
                }
                let mut write_failed = false;
                for item in batch {
                    // Mark dispatched before bytes hit the kernel buffer so
                    // partial/ambiguous writes are never treated as NotDispatched.
                    item.dispatched.store(true, Ordering::Release);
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
        *conn_holder_r.lock().unwrap_or_else(|p| p.into_inner()) = Some(Arc::clone(&conn));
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
        if cancellation.is_some_and(Cancellation::is_cancelled) {
            return Err(TransportError::NotDispatched);
        }
        let conn = self.get_connection(timeout).await?;
        let correlation_id = conn.next_correlation();
        let frames = build_request_frames(
            correlation_id,
            conn.schema_id,
            self.config.owner_id,
            self.config.tenant_id,
            operation,
            command_id,
            deadline_unix_ms,
            payload_bytes,
        )?;

        let (tx, rx) = oneshot::channel();
        let dispatched = Arc::new(AtomicBool::new(false));
        {
            let mut map = conn
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if conn.is_closed() {
                return Err(TransportError::NotDispatched);
            }
            map.insert(
                correlation_id,
                InflightEntry::Active {
                    tx,
                    dispatched: Arc::clone(&dispatched),
                    streamed: Vec::new(),
                    stream_id: None,
                    chunks: 0,
                    final_seen: false,
                },
            );
        }
        let mut guard = InflightGuard {
            inflight: Arc::clone(&conn.inflight),
            correlation_id,
            completed: false,
        };

        let outbound = OutboundFrame {
            frames,
            dispatched: Arc::clone(&dispatched),
        };
        if conn.outbound_tx.send(outbound).is_err() {
            guard.disarm();
            let mut map = conn
                .inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            map.remove(&correlation_id);
            return Err(TransportError::NotDispatched);
        }

        let wait_budget = timeout.saturating_add(SOCKET_TIMEOUT_SLACK);
        let outcome = if let Some(cancel) = cancellation {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(if dispatched.load(Ordering::Acquire) {
                    TransportError::Io
                } else {
                    TransportError::NotDispatched
                }),
                res = tokio::time::timeout(wait_budget, rx) => match res {
                    Ok(Ok(wire_res)) => {
                        guard.disarm();
                        wire_res
                    }
                    Ok(Err(_)) => {
                        guard.disarm();
                        Err(if dispatched.load(Ordering::Acquire) {
                            TransportError::ConnectionClosed
                        } else {
                            TransportError::NotDispatched
                        })
                    }
                    Err(_) => Err(TransportError::Io),
                }
            }
        } else {
            match tokio::time::timeout(wait_budget, rx).await {
                Ok(Ok(wire_res)) => {
                    guard.disarm();
                    wire_res
                }
                Ok(Err(_)) => {
                    guard.disarm();
                    Err(if dispatched.load(Ordering::Acquire) {
                        TransportError::ConnectionClosed
                    } else {
                        TransportError::NotDispatched
                    })
                }
                Err(_) => Err(TransportError::Io),
            }
        };
        outcome
    }

    /// Dispatch a batch of read-only requests concurrently over one multiplexed
    /// connection: all frames are enqueued before awaiting any response, so the
    /// writer coalesces them into a single `flush().await` and the server executes
    /// them in parallel.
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
        let mut pending = Vec::with_capacity(requests.len());
        for (operation, payload_bytes) in requests {
            let correlation_id = conn.next_correlation();
            let frames = build_request_frames(
                correlation_id,
                conn.schema_id,
                self.config.owner_id,
                self.config.tenant_id,
                operation,
                None,
                deadline_unix_ms,
                payload_bytes,
            )?;
            let (tx, rx) = oneshot::channel();
            let dispatched = Arc::new(AtomicBool::new(false));
            {
                let mut map = conn
                    .inflight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if conn.is_closed() {
                    return Err(TransportError::NotDispatched);
                }
                map.insert(
                    correlation_id,
                    InflightEntry::Active {
                        tx,
                        dispatched: Arc::clone(&dispatched),
                        streamed: Vec::new(),
                        stream_id: None,
                        chunks: 0,
                        final_seen: false,
                    },
                );
            }
            let guard = InflightGuard {
                inflight: Arc::clone(&conn.inflight),
                correlation_id,
                completed: false,
            };
            let outbound = OutboundFrame {
                frames,
                dispatched: Arc::clone(&dispatched),
            };
            if conn.outbound_tx.send(outbound).is_err() {
                drop(guard);
                return Err(TransportError::NotDispatched);
            }
            pending.push((rx, dispatched, guard));
        }

        let deadline = tokio::time::Instant::now() + timeout.saturating_add(SOCKET_TIMEOUT_SLACK);
        let mut outcomes = Vec::with_capacity(pending.len());
        for (rx, dispatched, mut guard) in pending {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let res = match tokio::time::timeout(remaining, rx).await {
                Ok(Ok(wire_res)) => {
                    guard.disarm();
                    wire_res
                }
                Ok(Err(_)) => {
                    guard.disarm();
                    Err(if dispatched.load(Ordering::Acquire) {
                        TransportError::ConnectionClosed
                    } else {
                        TransportError::NotDispatched
                    })
                }
                Err(_) => Err(TransportError::Io),
            };
            outcomes.push(res);
        }
        Ok(outcomes)
    }
}

#[allow(clippy::too_many_arguments)]
fn build_request_frames(
    correlation_id: [u8; 16],
    schema_id: u32,
    owner_id: u64,
    tenant_id: Option<u64>,
    operation: &str,
    command_id: Option<&str>,
    deadline_unix_ms: u64,
    payload_bytes: &[u8],
) -> TransportResult<Vec<Vec<u8>>> {
    if payload_bytes.len() <= MAX_PAYLOAD_BYTES {
        let message = Message::Request(Request {
            correlation_id,
            deadline_unix_ms,
            owner_id,
            tenant_id,
            command_id: command_id.map(str::to_owned),
            schema_id,
            operation: operation.to_owned(),
            payload: payload_bytes.to_vec(),
        });
        let mut raw = Vec::new();
        write_frame(&mut raw, &message).map_err(|e| TransportError::Codec(e.to_string()))?;
        return Ok(vec![raw]);
    }
    let total = payload_bytes.len() as u64;
    let total_chunks = payload_bytes.len().div_ceil(MAX_BLOB_CHUNK_BYTES);
    let mut frames = Vec::with_capacity(total_chunks + 1);
    for (index, chunk) in payload_bytes.chunks(MAX_BLOB_CHUNK_BYTES).enumerate() {
        let msg = Message::BlobChunk(BlobChunk {
            correlation_id,
            deadline_unix_ms,
            owner_id,
            tenant_id,
            command_id: command_id.map(str::to_owned),
            schema_id,
            stream_id: correlation_id,
            chunk_index: index as u32,
            final_chunk: index + 1 == total_chunks,
            total_payload_bytes: total,
            payload: chunk.to_vec(),
        });
        let mut raw = Vec::new();
        write_frame(&mut raw, &msg).map_err(|e| TransportError::Codec(e.to_string()))?;
        frames.push(raw);
    }
    let terminator = Message::Request(Request {
        correlation_id,
        deadline_unix_ms,
        owner_id,
        tenant_id,
        command_id: command_id.map(str::to_owned),
        schema_id,
        operation: operation.to_owned(),
        payload: Vec::new(),
    });
    let mut raw = Vec::new();
    write_frame(&mut raw, &terminator).map_err(|e| TransportError::Codec(e.to_string()))?;
    frames.push(raw);
    Ok(frames)
}

fn dispatch_incoming_frame(
    expected_schema_id: u32,
    inflight: &Arc<StdMutex<HashMap<[u8; 16], InflightEntry>>>,
    message: Message,
) -> Result<(), String> {
    let (frame_correlation, frame_schema) = match &message {
        Message::Response(response) => (response.correlation_id, response.schema_id),
        Message::ResponseChunk(chunk) => (chunk.correlation_id, chunk.schema_id),
        Message::Hello(hello) => (hello.correlation_id, 0),
        Message::Request(request) => (request.correlation_id, request.schema_id),
        Message::BlobChunk(chunk) => (chunk.correlation_id, chunk.schema_id),
    };
    if frame_schema != expected_schema_id {
        return Err("storage.v2 response schema mismatch".to_owned());
    }
    match message {
        Message::ResponseChunk(chunk) => {
            let mut map = inflight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = map.get_mut(&frame_correlation) else {
                return Err("storage.v2 response correlation mismatch".to_owned());
            };
            match entry {
                InflightEntry::Active {
                    streamed,
                    stream_id,
                    chunks,
                    final_seen,
                    ..
                } => {
                    validate_response_chunk(&chunk, stream_id, chunks, final_seen)?;
                    streamed.extend_from_slice(&chunk.payload);
                }
                InflightEntry::Discarded {
                    stream_id,
                    chunks,
                    final_seen,
                } => {
                    validate_response_chunk(&chunk, stream_id, chunks, final_seen)?;
                }
            }
            Ok(())
        }
        Message::Response(response) => {
            let entry = {
                let mut map = inflight
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                map.remove(&frame_correlation)
            };
            let Some(entry) = entry else {
                return Err("storage.v2 response correlation mismatch".to_owned());
            };
            match entry {
                InflightEntry::Active {
                    tx,
                    streamed,
                    chunks,
                    final_seen,
                    ..
                } => {
                    let wire = finish_mux_response(response, chunks, final_seen, streamed)?;
                    let _ = tx.send(Ok(wire));
                    Ok(())
                }
                InflightEntry::Discarded {
                    chunks, final_seen, ..
                } => {
                    let _ = finish_mux_response(response, chunks, final_seen, Vec::new())?;
                    Ok(())
                }
            }
        }
        _ => Err("storage.v2 request answered by non-response".to_owned()),
    }
}

fn validate_response_chunk(
    chunk: &tofu_contracts::storage_protocol::ResponseChunk,
    stream_id: &mut Option<[u8; 16]>,
    chunks: &mut u32,
    final_seen: &mut bool,
) -> Result<(), String> {
    if *final_seen
        || chunk.payload.is_empty()
        || chunk.payload.len() > MAX_BLOB_CHUNK_BYTES
        || chunk.stream_id.iter().all(|byte| *byte == 0)
        || chunk.chunk_index != *chunks
    {
        return Err("invalid storage.v2 response chunk sequence".to_owned());
    }
    match *stream_id {
        None => *stream_id = Some(chunk.stream_id),
        Some(identity) if identity != chunk.stream_id => {
            return Err("storage.v2 response stream identity changed".to_owned());
        }
        Some(_) => {}
    }
    *chunks += 1;
    *final_seen = chunk.final_chunk;
    Ok(())
}

fn finish_mux_response(
    response: Response,
    chunks: u32,
    final_seen: bool,
    streamed: Vec<u8>,
) -> Result<WireResponse, String> {
    let payload = if chunks > 0 {
        if !final_seen
            || response.status != 0
            || !response.payload.is_empty()
            || response.error_code.is_some()
            || response.error_message.is_some()
            || response.retryable
        {
            return Err("invalid storage.v2 streamed response terminator".to_owned());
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
