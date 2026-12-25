//! HTTP/2 ALPN multiplexing pool/reactor and HttpStreamingTransport / Http1LoopbackTransport.

use super::*;

// ── Outbound HTTP/2 ALPN multiplexing reactor & single-flight pool ──────────

pub(in crate::engine) fn h2_io_handle() -> &'static tokio::runtime::Handle {
    static HANDLE: OnceLock<tokio::runtime::Handle> = OnceLock::new();
    HANDLE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("tofu-h2-io".into())
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .expect("tofu-h2-io runtime");
                let _ = tx.send(rt.handle().clone());
                rt.block_on(std::future::pending::<()>());
            })
            .expect("spawn tofu-h2-io thread");
        rx.recv().expect("tofu-h2-io handle")
    })
}

// RFC 9113 §6.7 HTTP/2 keepalive liveness contract matching `tofu-front-rs`:
// sends a PING frame every 30s so long-thinking model pauses (120s+ TTFT)
// do not trigger silent NAT/proxy/edge idle EOFs, and evicts half-open sockets
// if the peer fails to return PONG within 20s.
pub(in crate::engine) const H2_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(30);
pub(in crate::engine) const H2_KEEPALIVE_TIMEOUT: Duration = Duration::from_secs(20);

/// Enable OS-level TCP keepalive (`SO_KEEPALIVE`) using the host kernel's
/// default probe timers (zero application-level tuning knobs).
#[cfg(unix)]
fn enable_tcp_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let enabled: libc::c_int = 1;
    // SAFETY: `stream.as_raw_fd()` is a live socket descriptor for the duration
    // of this call, and `enabled` is a valid aligned `c_int` of matching size.
    unsafe {
        let _ = libc::setsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_KEEPALIVE,
            (&raw const enabled).cast::<libc::c_void>(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        );
    }
}

#[cfg(not(unix))]
fn enable_tcp_keepalive(_stream: &TcpStream) {}

enum H2KeepaliveState {
    Idle(std::pin::Pin<Box<tokio::time::Sleep>>),
    WaitingPong(std::pin::Pin<Box<tokio::time::Sleep>>),
}

/// Drive an HTTP/2 client connection concurrently with RFC 9113 `PING`/`PONG`
/// keepalive. Returns when the connection closes cleanly, errors, or fails to
/// respond with `PONG` within `pong_timeout`.
pub(in crate::engine) async fn drive_h2_connection_with_keepalive<T, B>(
    mut h2_conn: h2::client::Connection<T, B>,
    ping_interval: Duration,
    pong_timeout: Duration,
) where
    T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
    B: bytes::Buf,
{
    let Some(mut ping_pong) = h2_conn.ping_pong() else {
        let _ = h2_conn.await;
        return;
    };
    let mut state = H2KeepaliveState::Idle(Box::pin(tokio::time::sleep(ping_interval)));
    let mut h2_conn = std::pin::pin!(h2_conn);
    poll_fn(|cx| {
        if h2_conn.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(());
        }
        loop {
            match &mut state {
                H2KeepaliveState::Idle(sleep) => {
                    if sleep.as_mut().poll(cx).is_pending() {
                        return std::task::Poll::Pending;
                    }
                    if ping_pong.send_ping(h2::Ping::opaque()).is_err() {
                        return std::task::Poll::Ready(());
                    }
                    state =
                        H2KeepaliveState::WaitingPong(Box::pin(tokio::time::sleep(pong_timeout)));
                    // Drive the connection once so the queued PING frame is
                    // flushed immediately instead of waiting for another wakeup.
                    if h2_conn.as_mut().poll(cx).is_ready() {
                        return std::task::Poll::Ready(());
                    }
                }
                H2KeepaliveState::WaitingPong(timeout) => match ping_pong.poll_pong(cx) {
                    std::task::Poll::Ready(Ok(_)) => {
                        state = H2KeepaliveState::Idle(Box::pin(tokio::time::sleep(ping_interval)));
                    }
                    std::task::Poll::Ready(Err(_)) => {
                        return std::task::Poll::Ready(());
                    }
                    std::task::Poll::Pending => {
                        if timeout.as_mut().poll(cx).is_ready() {
                            // Peer stopped responding to HTTP/2 PING frames
                            // (half-open/silent proxy drop). Terminate and
                            // let the caller evict this connection from H2Pool.
                            return std::task::Poll::Ready(());
                        }
                        return std::task::Poll::Pending;
                    }
                },
            }
        }
    })
    .await;
}

pub(in crate::engine) enum H2Slot {
    Dialing {
        dial_id: u64,
    },
    Ready {
        conn_id: u64,
        send: h2::client::SendRequest<Bytes>,
        /// Ensures N multiplexed streams failing on the same dead H2 socket
        /// report at most one route-health observation for that connection.
        drop_reported: Arc<std::sync::atomic::AtomicBool>,
    },
    Http1Only,
}

#[derive(Default)]
pub(in crate::engine) struct H2Pool {
    pub(in crate::engine) slots: Mutex<HashMap<KeepAliveKey, H2Slot>>,
    pub(in crate::engine) changed: Condvar,
    pub(in crate::engine) next_id: AtomicU64,
}

pub(in crate::engine) enum H2Acquire {
    Ready {
        conn_id: u64,
        send: h2::client::SendRequest<Bytes>,
        drop_reported: Arc<std::sync::atomic::AtomicBool>,
    },
    ClaimedDial(H2DialGuard),
    Http1Only,
}

pub(in crate::engine) struct H2DialGuard {
    pub(in crate::engine) pool: Arc<H2Pool>,
    pub(in crate::engine) key: KeepAliveKey,
    pub(in crate::engine) dial_id: u64,
    pub(in crate::engine) finished: bool,
}

impl H2DialGuard {
    pub(in crate::engine) fn dial_id(&self) -> u64 {
        self.dial_id
    }

    pub(in crate::engine) fn finish_h2(
        mut self,
        send: h2::client::SendRequest<Bytes>,
    ) -> (u64, Arc<std::sync::atomic::AtomicBool>) {
        self.finished = true;
        let conn_id = self.dial_id;
        let drop_reported = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut slots = self.pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.insert(
            self.key.clone(),
            H2Slot::Ready {
                conn_id,
                send,
                drop_reported: Arc::clone(&drop_reported),
            },
        );
        self.pool.changed.notify_all();
        (conn_id, drop_reported)
    }

    pub(in crate::engine) fn finish_http1(mut self) {
        self.finished = true;
        let mut slots = self.pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.insert(self.key.clone(), H2Slot::Http1Only);
        self.pool.changed.notify_all();
    }
}

impl Drop for H2DialGuard {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut slots = self.pool.slots.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            slots.get(&self.key),
            Some(H2Slot::Dialing { dial_id }) if *dial_id == self.dial_id
        ) {
            slots.remove(&self.key);
            self.pool.changed.notify_all();
        }
    }
}

impl H2Pool {
    pub(in crate::engine) fn acquire_or_claim_dial(
        self: &Arc<Self>,
        key: &KeepAliveKey,
        cancel: &CancelToken,
    ) -> Result<H2Acquire, TransportFailure> {
        let wake_pool = Arc::clone(self);
        let _cancel_guard = cancel.on_cancel(move || {
            let _lock = wake_pool.slots.lock().unwrap_or_else(|e| e.into_inner());
            wake_pool.changed.notify_all();
        });
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if cancel.is_cancelled() {
                return Err(TransportFailure::Cancelled);
            }
            match slots.get(key) {
                Some(H2Slot::Http1Only) => return Ok(H2Acquire::Http1Only),
                Some(H2Slot::Ready {
                    conn_id,
                    send,
                    drop_reported,
                }) => {
                    return Ok(H2Acquire::Ready {
                        conn_id: *conn_id,
                        send: send.clone(),
                        drop_reported: Arc::clone(drop_reported),
                    });
                }
                Some(H2Slot::Dialing { .. }) => {
                    slots = self.changed.wait(slots).unwrap_or_else(|e| e.into_inner());
                }
                None => {
                    let dial_id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
                    slots.insert(key.clone(), H2Slot::Dialing { dial_id });
                    return Ok(H2Acquire::ClaimedDial(H2DialGuard {
                        pool: Arc::clone(self),
                        key: key.clone(),
                        dial_id,
                        finished: false,
                    }));
                }
            }
        }
    }

    pub(in crate::engine) fn evict_if_conn(&self, key: &KeepAliveKey, conn_id: u64) {
        let mut slots = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if matches!(
            slots.get(key),
            Some(H2Slot::Ready { conn_id: current, .. }) if *current == conn_id
        ) {
            slots.remove(key);
            self.changed.notify_all();
        }
    }
}

pub(in crate::engine) enum AlpnDialOutcome {
    H2(h2::client::SendRequest<Bytes>),
    Http1(PooledTransportStream),
}

#[derive(Debug)]
pub(in crate::engine) enum H2SendError {
    StaleBeforeSend(String),
    /// The HTTP/2 stream closed while the request body was still incomplete
    /// (END_STREAM was never sent). The peer could not have dispatched an
    /// incomplete request, so the POST may be retried on a fresh connection.
    /// The server/proxy closed or reset the H2 stream before the request body
    /// finished transmitting; safe to retry on HTTP/1.1 since the full request
    /// body was never delivered.
    ClosedBeforeBodyComplete(#[allow(dead_code)] String),
    Cancelled,
    /// The connection or stream closed after the request body was sent but
    /// before any response head arrived. Delivery is unknown: the pooled
    /// connection is evicted and the caller classifies this as
    /// `TransportFailure::DeliveryUnknown`, so the identical request is never
    /// reissued.
    Dropped(String),
    Internal(String),
}

pub(in crate::engine) enum H2SendStep {
    Response(Result<http::Response<h2::RecvStream>, h2::Error>),
    Capacity(Option<Result<usize, h2::Error>>),
}

/// Pull-on-read synchronous `Read` adapter over one HTTP/2 `RecvStream`.
/// Releases HTTP/2 flow-control capacity immediately on each consumed chunk,
/// uses zero queue-size knobs, and cancels strictly this single stream via
/// `RST_STREAM(CANCEL)` on cancel or early drop without affecting sibling streams.
pub(in crate::engine) struct H2BodyReader {
    pub(in crate::engine) pull_tx: Option<tokio::sync::mpsc::UnboundedSender<()>>,
    pub(in crate::engine) chunk_rx: std::sync::mpsc::Receiver<io::Result<Bytes>>,
    pub(in crate::engine) current: Bytes,
    pub(in crate::engine) eof: bool,
    pub(in crate::engine) cancel: CancelToken,
    pub(in crate::engine) _cancel_guard: CancelGuard,
}

impl Read for H2BodyReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        if self.cancel.is_cancelled() {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        }
        while self.current.is_empty() {
            if self.eof {
                return Ok(0);
            }
            let Some(pull_tx) = self.pull_tx.as_ref() else {
                self.eof = true;
                return Ok(0);
            };
            if pull_tx.send(()).is_err() {
                self.eof = true;
                return Ok(0);
            }
            match self.chunk_rx.recv() {
                Ok(Ok(bytes)) if bytes.is_empty() => {
                    self.eof = true;
                    self.pull_tx = None;
                    return Ok(0);
                }
                Ok(Ok(bytes)) => {
                    self.current = bytes;
                }
                Ok(Err(err)) => {
                    self.eof = true;
                    self.pull_tx = None;
                    return Err(err);
                }
                Err(_) => {
                    self.eof = true;
                    self.pull_tx = None;
                    if self.cancel.is_cancelled() {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                    }
                    return Ok(0);
                }
            }
        }
        let n = buf.len().min(self.current.len());
        buf[..n].copy_from_slice(&self.current[..n]);
        self.current.advance(n);
        Ok(n)
    }
}

pub(in crate::engine) fn build_h2_post_request(
    target: &ParsedHttpUrl,
    request: &SealedRequest,
    trace_id: &str,
) -> Result<http::Request<()>, TransportFailure> {
    let uri = format!("https://{}{}", target.host_header(), target.path);
    let mut builder = http::Request::builder()
        .method(http::Method::POST)
        .uri(&uri);
    let mut has_accept = false;
    let mut has_trace = false;
    let mut has_content_type = false;
    for (name, value) in &request.headers {
        let lower = name.trim().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host"
                | "connection"
                | "keep-alive"
                | "proxy-connection"
                | "transfer-encoding"
                | "upgrade"
                | "te"
                | "content-length"
        ) {
            continue;
        }
        if lower == "accept" {
            has_accept = true;
        } else if lower == "x-tofu-trace-id" {
            has_trace = true;
        } else if lower == "content-type" {
            has_content_type = true;
        }
        let hname = http::header::HeaderName::from_bytes(lower.as_bytes()).map_err(|err| {
            TransportFailure::Internal(format!("invalid HTTP/2 header name {name:?}: {err}"))
        })?;
        let hval = http::header::HeaderValue::from_str(value).map_err(|err| {
            TransportFailure::Internal(format!("invalid HTTP/2 header value for {name:?}: {err}"))
        })?;
        builder = builder.header(hname, hval);
    }
    if !has_content_type {
        builder = builder.header(http::header::CONTENT_TYPE, "application/json");
    }
    if !has_accept {
        builder = builder.header(http::header::ACCEPT, "text/event-stream, application/json");
    }
    if !trace_id.is_empty() && !has_trace {
        let hval = http::header::HeaderValue::from_str(trace_id).map_err(|err| {
            TransportFailure::Internal(format!("invalid trace_id header value: {err}"))
        })?;
        builder = builder.header("x-tofu-trace-id", hval);
    }
    builder = builder.header(http::header::CONTENT_LENGTH, request.payload.len());
    builder
        .body(())
        .map_err(|err| TransportFailure::Internal(format!("build HTTP/2 request failed: {err}")))
}

/// Race an arbitrary async operation against `CancelToken` using pure std
/// `poll_fn` + `tokio::sync::Notify` (zero proc-macro deps, race-free wakeup).
pub(in crate::engine) async fn race_cancel<F: Future>(
    notify: &tokio::sync::Notify,
    cancel: &CancelToken,
    fut: F,
) -> Option<F::Output> {
    let mut notified = std::pin::pin!(notify.notified());
    let mut fut = std::pin::pin!(fut);
    poll_fn(|cx| {
        if cancel.is_cancelled() {
            return std::task::Poll::Ready(None);
        }
        if notified.as_mut().poll(cx).is_ready() || cancel.is_cancelled() {
            return std::task::Poll::Ready(None);
        }
        match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(val) => std::task::Poll::Ready(Some(val)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

pub(in crate::engine) fn send_on_h2(
    send: h2::client::SendRequest<Bytes>,
    target: &ParsedHttpUrl,
    request: &SealedRequest,
    trace_id: &str,
    cancel: &CancelToken,
    h2_pool: &Arc<H2Pool>,
    pool_key: &KeepAliveKey,
    conn_id: u64,
) -> Result<StreamingHttpBody, H2SendError> {
    if cancel.is_cancelled() {
        return Err(H2SendError::Cancelled);
    }
    let http_req = match build_h2_post_request(target, request, trace_id) {
        Ok(req) => req,
        Err(TransportFailure::Internal(detail)) => return Err(H2SendError::Internal(detail)),
        Err(TransportFailure::Cancelled) => return Err(H2SendError::Cancelled),
        Err(TransportFailure::NotDelivered(detail))
        | Err(TransportFailure::DeliveryUnknown(detail))
        | Err(TransportFailure::StreamAborted(detail)) => return Err(H2SendError::Dropped(detail)),
        Err(TransportFailure::RouteUnavailable(reason)) => {
            return Err(H2SendError::Internal(reason.detail()))
        }
    };
    let payload = Bytes::copy_from_slice(&request.payload);
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let cancel_for_cb = Arc::clone(&cancel_notify);
    let cancel_guard = cancel.on_cancel(move || cancel_for_cb.notify_waiters());
    if cancel.is_cancelled() {
        return Err(H2SendError::Cancelled);
    }

    let (head_tx, head_rx) = std::sync::mpsc::channel();
    let cancel_task = Arc::clone(&cancel_notify);
    let cancel_token_task = cancel.clone();
    let cancel_clone = cancel.clone();
    let evict_pool = Arc::clone(h2_pool);
    let evict_key = pool_key.clone();
    h2_io_handle().spawn(async move {
        let Some(ready_res) = race_cancel(&cancel_task, &cancel_token_task, send.ready()).await
        else {
            let _ = head_tx.send(Err(H2SendError::Cancelled));
            return;
        };
        let mut ready_send = match ready_res {
            Ok(s) => s,
            Err(err) => {
                let _ = head_tx.send(Err(H2SendError::StaleBeforeSend(err.to_string())));
                return;
            }
        };
        let (response_fut, mut send_stream) =
            match ready_send.send_request(http_req, payload.is_empty()) {
                Ok(pair) => pair,
                Err(err) => {
                    let _ = head_tx.send(Err(H2SendError::StaleBeforeSend(err.to_string())));
                    return;
                }
            };
        let mut response_fut = Box::pin(response_fut);
        let mut early_response = None;
        let mut body_complete = payload.is_empty();
        if !payload.is_empty() {
            let mut remaining = payload;
            while !remaining.is_empty() {
                send_stream.reserve_capacity(remaining.len());
                let step = race_cancel(
                    &cancel_task,
                    &cancel_token_task,
                    poll_fn(|cx| {
                        // A peer may answer before the request body finishes —
                        // e.g. a gateway rejecting an oversized or rate-limited
                        // upload. Per RFC 9113 §8.1 it then resets the request
                        // stream (usually NO_ERROR), which closes the send half.
                        // Poll the response head before send capacity so that
                        // finalized reply wins over that reset instead of being
                        // misreported as an uncertain delivery failure.
                        if let std::task::Poll::Ready(resp) = response_fut.as_mut().poll(cx) {
                            return std::task::Poll::Ready(H2SendStep::Response(resp));
                        }
                        match send_stream.poll_capacity(cx) {
                            std::task::Poll::Ready(cap) => {
                                std::task::Poll::Ready(H2SendStep::Capacity(cap))
                            }
                            std::task::Poll::Pending => std::task::Poll::Pending,
                        }
                    }),
                )
                .await;
                let Some(step) = step else {
                    send_stream.send_reset(h2::Reason::CANCEL);
                    let _ = head_tx.send(Err(H2SendError::Cancelled));
                    return;
                };
                let cap = match step {
                    H2SendStep::Response(resp) => {
                        early_response = Some(resp);
                        break;
                    }
                    H2SendStep::Capacity(cap) => match cap {
                        Some(Ok(n)) => n,
                        Some(Err(err)) => {
                            // Still inside the upload loop: END_STREAM has not
                            // been sent, so the peer cannot have dispatched this
                            // request. Safe to retry on a fresh connection.
                            let _ =
                                head_tx.send(Err(H2SendError::ClosedBeforeBodyComplete(format!(
                                    "h2 send capacity failed before request body completed: {err}"
                                ))));
                            return;
                        }
                        None => {
                            let _ = head_tx.send(Err(H2SendError::ClosedBeforeBodyComplete(
                                "h2 send stream closed before request body completed".into(),
                            )));
                            return;
                        }
                    },
                };
                if cap == 0 {
                    continue;
                }
                let chunk = remaining.split_to(cap.min(remaining.len()));
                let end = remaining.is_empty();
                if let Err(err) = send_stream.send_data(chunk, end) {
                    let _ = head_tx.send(Err(H2SendError::ClosedBeforeBodyComplete(format!(
                        "h2 request body write failed before END_STREAM was sent: {err}"
                    ))));
                    return;
                }
                if end {
                    body_complete = true;
                }
            }
        }
        let resp_res = match early_response {
            Some(resp_res) => resp_res,
            None => {
                let Some(resp_res) =
                    race_cancel(&cancel_task, &cancel_token_task, response_fut.as_mut()).await
                else {
                    send_stream.send_reset(h2::Reason::CANCEL);
                    let _ = head_tx.send(Err(H2SendError::Cancelled));
                    return;
                };
                resp_res
            }
        };
        let response = match resp_res {
            Ok(resp) => resp,
            Err(err) => {
                // RFC 9113 §6.8 (remote GOAWAY delivered only to streams with
                // stream_id > last_stream_id) and §8.1.4 (remote
                // RST_STREAM(REFUSED_STREAM)) prove the peer performed zero
                // application processing for this stream; evict and retry
                // cleanly instead of surfacing false delivery_unknown.
                let provably_unprocessed = (err.is_remote() && err.is_go_away())
                    || (err.is_remote()
                        && err.is_reset()
                        && err.reason() == Some(h2::Reason::REFUSED_STREAM));
                let _ = head_tx.send(Err(
                    match crate::engine::delivery_fence::classify_h2_response_head_failure(
                        provably_unprocessed,
                        body_complete,
                    ) {
                        crate::engine::delivery_fence::DeliveryHeadClassification::NotDelivered
                            if provably_unprocessed =>
                        {
                            H2SendError::StaleBeforeSend(format!(
                                "h2 stream refused before processing: {err}"
                            ))
                        }
                        crate::engine::delivery_fence::DeliveryHeadClassification::NotDelivered => {
                            H2SendError::ClosedBeforeBodyComplete(format!(
                                "h2 response head failed before request body completed: {err}"
                            ))
                        }
                        crate::engine::delivery_fence::DeliveryHeadClassification::DeliveryUnknown => {
                            H2SendError::Dropped(format!("h2 response head failed: {err}"))
                        }
                    },
                ));
                return;
            }
        };
        let status = response.status().as_u16();
        let (retry_after_secs, response_meta) = parse_upstream_response_meta(
            response
                .headers()
                .iter()
                .filter_map(|(k, v)| v.to_str().ok().map(|vs| (k.as_str(), vs))),
            current_unix_ms(),
        );
        let mut recv_stream = response.into_body();
        let (pull_tx, mut pull_rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        let (chunk_tx, chunk_rx) = std::sync::mpsc::channel::<io::Result<Bytes>>();
        let cancel_body = Arc::clone(&cancel_task);
        let cancel_token_body = cancel_token_task.clone();
        tokio::spawn(async move {
            while pull_rx.recv().await.is_some() {
                loop {
                    let Some(next) =
                        race_cancel(&cancel_body, &cancel_token_body, recv_stream.data()).await
                    else {
                        drop(recv_stream);
                        let _ = chunk_tx
                            .send(Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled")));
                        return;
                    };
                    match next {
                        Some(Ok(bytes)) if bytes.is_empty() => continue,
                        Some(Ok(bytes)) => {
                            let _ = recv_stream.flow_control().release_capacity(bytes.len());
                            if chunk_tx.send(Ok(bytes)).is_err() {
                                return;
                            }
                            break;
                        }
                        Some(Err(err)) => {
                            if err.is_io() || err.is_go_away() {
                                evict_pool.evict_if_conn(&evict_key, conn_id);
                            }
                            let _ = chunk_tx
                                .send(Err(io::Error::other(format!("h2 body read failed: {err}"))));
                            return;
                        }
                        None => {
                            let _ = chunk_tx.send(Ok(Bytes::new()));
                            return;
                        }
                    }
                }
            }
        });
        let _ = head_tx.send(Ok((
            status,
            retry_after_secs,
            response_meta,
            pull_tx,
            chunk_rx,
        )));
    });

    match head_rx.recv() {
        Ok(Ok((status, retry_after_secs, response_meta, pull_tx, chunk_rx))) => {
            Ok(StreamingHttpBody {
                status,
                retry_after_secs,
                response_meta,
                reader: Box::new(H2BodyReader {
                    pull_tx: Some(pull_tx),
                    chunk_rx,
                    current: Bytes::new(),
                    eof: false,
                    cancel: cancel_clone,
                    _cancel_guard: cancel_guard,
                }),
            })
        }
        Ok(Err(err)) => Err(err),
        Err(_) => Err(if cancel.is_cancelled() {
            H2SendError::Cancelled
        } else {
            H2SendError::Dropped("h2 transport task terminated unexpectedly".into())
        }),
    }
}

/// Real outbound HTTP/1.1, HTTP/2 (ALPN), and HTTPS/TLS incremental streaming
/// transport (`rustls` + `ring` + Mozilla `webpki-roots` + enterprise
/// `SSL_CERT_FILE`/OS CAs) with per-origin HTTP/2 stream multiplexing and
/// HTTP/1.1 Keep-Alive connection pooling.
///
/// Enforces strict TLS certificate and hostname verification by default,
/// observes `CancelToken` via immediate per-stream `RST_STREAM(CANCEL)` (HTTP/2)
/// or socket shutdown (HTTP/1.1), accepts an explicit proxy route from the
/// caller (no ambient env-var route selection), and never performs blind retries
/// after response headers or bytes are observed.
#[derive(Clone)]
pub struct HttpStreamingTransport {
    tls: Arc<rustls::ClientConfig>,
    /// Identical TLS trust/protocol configuration pinned to `["http/1.1"]` ALPN
    /// so HTTP/1.1 connections (including automatic HTTP/2 -> HTTP/1.1 fallback
    /// after `ClosedBeforeBodyComplete`) never negotiate `h2` on an HTTP/1.1 wire.
    tls_http1: Arc<rustls::ClientConfig>,
    proxy: Option<ParsedProxy>,
    pub(in crate::engine) route_service: Option<EngineRouteBinding>,
    environment: Option<ProxyEnvironment>,
    healed_proxies: Arc<Mutex<HashMap<String, ParsedProxy>>>,
    pool: Arc<Mutex<KeepAlivePool>>,
    h2_pool: Arc<H2Pool>,
}

impl HttpStreamingTransport {
    /// Build a shared default `rustls::ClientConfig` trusting Mozilla roots
    /// (`webpki-roots`) plus enterprise `SSL_CERT_FILE`/`SSL_CERT_DIR` and OS
    /// CA bundles over safe TLS 1.2 / 1.3 versions using `ring` with ALPN
    /// preference `["h2", "http/1.1"]`.
    pub fn default_tls_config() -> Result<Arc<rustls::ClientConfig>, TransportFailure> {
        static DEFAULT: OnceLock<Result<Arc<rustls::ClientConfig>, String>> = OnceLock::new();
        DEFAULT
            .get_or_init(|| {
                let mut roots = rustls::RootCertStore::empty();
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
                load_extra_ca_roots(&mut roots);
                Self::build_tls_config(roots).map_err(|e| format!("{e:?}"))
            })
            .clone()
            .map_err(TransportFailure::Internal)
    }

    pub(in crate::engine) fn build_tls_config(
        roots: rustls::RootCertStore,
    ) -> Result<Arc<rustls::ClientConfig>, TransportFailure> {
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|err| TransportFailure::Internal(format!("TLS config failed: {err}")))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Ok(Arc::new(config))
    }

    /// Create a direct outbound HTTP/HTTPS streaming transport with Mozilla + OS/enterprise roots.
    pub fn new() -> Result<Self, TransportFailure> {
        Ok(Self::with_tls_config(Self::default_tls_config()?))
    }

    /// Standalone callers without a Settings directory explicitly inject
    /// the shared resolver. Resolve bypass and scheme for every destination.
    pub(in crate::engine) fn with_environment(
        environment: ProxyEnvironment,
    ) -> Result<Self, TransportFailure> {
        Ok(Self {
            environment: Some(environment),
            ..Self::new()?
        })
    }

    /// Create an outbound transport verifying TLS peers against an explicit `RootCertStore`.
    pub fn with_root_certificates(roots: rustls::RootCertStore) -> Result<Self, TransportFailure> {
        Ok(Self::with_tls_config(Self::build_tls_config(roots)?))
    }

    /// Create an outbound transport with a caller-supplied `rustls::ClientConfig`.
    pub fn with_tls_config(tls: Arc<rustls::ClientConfig>) -> Self {
        let mut http1_cfg = (*tls).clone();
        http1_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            tls,
            tls_http1: Arc::new(http1_cfg),
            proxy: None,
            route_service: None,
            environment: None,
            healed_proxies: Arc::new(Mutex::new(HashMap::new())),
            pool: Arc::new(Mutex::new(KeepAlivePool::default())),
            h2_pool: Arc::new(H2Pool::default()),
        }
    }

    /// Route outbound connections through an explicitly injected HTTP proxy
    /// (`http://[user:pass@]host:port`), using HTTP `CONNECT` tunneling for `https://` targets.
    pub fn with_http_proxy(mut self, proxy_url: &str) -> Result<Self, TransportFailure> {
        let parsed = ParsedProxy::parse_http(proxy_url)?;
        self.proxy = Some(parsed);
        Ok(self)
    }

    /// Attach the shared outbound network route authority (`docs/NETWORK.md`)
    /// so external requests automatically use admitted proxy/direct routes.
    pub fn with_route_service(mut self, owner_id: u64, service: Arc<OutboundRouteService>) -> Self {
        self.route_service = Some(EngineRouteBinding {
            owner_id,
            service,
            scope: None,
        });
        self
    }

    /// Attach the shared outbound network route authority with an explicit
    /// policy scope (e.g. `"subscription"` for OAuth token exchanges).
    pub fn with_route_service_scope(
        mut self,
        owner_id: u64,
        service: Arc<OutboundRouteService>,
        scope: &'static str,
    ) -> Self {
        self.route_service = Some(EngineRouteBinding {
            owner_id,
            service,
            scope: Some(scope),
        });
        self
    }

    pub(in crate::engine) fn connect_tcp_and_proxy_tunnel(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        cancel: &CancelToken,
    ) -> Result<(TcpStream, CancelGuard), DialFailure> {
        self.connect_tcp_and_proxy_tunnel_with_timeout(
            target,
            proxy,
            crate::engine::tools::web::DEFAULT_HTTP_TIMEOUT,
            cancel,
        )
    }

    pub(in crate::engine) fn connect_tcp_and_proxy_tunnel_with_timeout(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        connect_timeout: Duration,
        cancel: &CancelToken,
    ) -> Result<(TcpStream, CancelGuard), DialFailure> {
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        let deadline = Instant::now() + connect_timeout;
        let (connect_host, connect_port) = match proxy {
            Some(proxy) => (proxy.host.as_str(), proxy.port),
            None => (target.host.as_str(), target.port),
        };
        let mut stream =
            connect_tcp_with_cancel(connect_host, connect_port, connect_timeout, cancel)?;
        let _ = stream.set_nodelay(true);
        enable_tcp_keepalive(&stream);
        let cancel_socket = stream.try_clone().map_err(|err| {
            DialFailure::Internal(TransportFailure::Internal(format!(
                "socket clone failed: {err}"
            )))
        })?;
        let guard = cancel.on_cancel(move || {
            let _ = cancel_socket.shutdown(Shutdown::Both);
        });
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        if let Some(proxy) = proxy {
            let needs_tunnel = match &proxy.protocol {
                ProxyProtocol::Http { .. } => target.scheme == HttpScheme::Https,
                ProxyProtocol::Socks5 { .. } => true,
            };
            if needs_tunnel {
                let tunnel_timeout = deadline.saturating_duration_since(Instant::now());
                if tunnel_timeout.is_zero() {
                    return Err(if cancel.is_cancelled() {
                        DialFailure::Cancelled
                    } else {
                        DialFailure::Network(TransportFailure::not_delivered(
                            "connect failed: timed out before proxy tunnel".into(),
                        ))
                    });
                }
                let _ = stream.set_read_timeout(Some(tunnel_timeout));
                let _ = stream.set_write_timeout(Some(tunnel_timeout));
                let tunnel_res = match &proxy.protocol {
                    ProxyProtocol::Http { authorization } => establish_http_connect_tunnel(
                        &mut stream,
                        &target.authority(),
                        authorization.as_deref(),
                        cancel,
                    ),
                    ProxyProtocol::Socks5 { username, password } => establish_socks5_tunnel(
                        &mut stream,
                        &target.host,
                        target.port,
                        username.as_deref(),
                        password.as_deref(),
                        cancel,
                    ),
                };
                let _ = stream.set_read_timeout(None);
                let _ = stream.set_write_timeout(None);
                tunnel_res?;
            }
        }
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        Ok((stream, guard))
    }

    pub(in crate::engine) fn dial_https_alpn_with_proxy(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        pool_key: &KeepAliveKey,
        conn_id: u64,
        cancel: &CancelToken,
    ) -> Result<AlpnDialOutcome, DialFailure> {
        let (std_tcp, _tcp_guard) = self.connect_tcp_and_proxy_tunnel(target, proxy, cancel)?;
        let server_name = ServerName::try_from(target.host.clone()).map_err(|err| {
            DialFailure::Internal(TransportFailure::Internal(format!(
                "invalid TLS server name: {err}"
            )))
        })?;
        std_tcp.set_nonblocking(true).map_err(|err| {
            DialFailure::Internal(TransportFailure::Internal(format!(
                "set_nonblocking failed: {err}"
            )))
        })?;
        let tls = Arc::clone(&self.tls);
        let h2_pool = Arc::clone(&self.h2_pool);
        let key_owned = pool_key.clone();
        let cancel_notify = Arc::new(tokio::sync::Notify::new());
        let cancel_cb = Arc::clone(&cancel_notify);
        let _async_guard = cancel.on_cancel(move || cancel_cb.notify_waiters());
        if cancel.is_cancelled() {
            return Err(DialFailure::Cancelled);
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let cancel_token_dial = cancel.clone();
        h2_io_handle().spawn(async move {
            let tokio_tcp = match tokio::net::TcpStream::from_std(std_tcp) {
                Ok(s) => s,
                Err(err) => {
                    let _ = tx.send(Err(DialFailure::Internal(TransportFailure::Internal(
                        format!("tokio TcpStream conversion failed: {err}"),
                    ))));
                    return;
                }
            };
            let connector = tokio_rustls::TlsConnector::from(tls);
            let Some(tls_res) = race_cancel(
                &cancel_notify,
                &cancel_token_dial,
                connector.connect(server_name, tokio_tcp),
            )
            .await
            else {
                let _ = tx.send(Err(DialFailure::Cancelled));
                return;
            };
            let tls_stream = match tls_res {
                Ok(s) => s,
                Err(err) => {
                    let _ = tx.send(Err(DialFailure::Network(TransportFailure::not_delivered(
                        format!("TLS handshake failed: {err}"),
                    ))));
                    return;
                }
            };
            let negotiated_h2 = tls_stream.get_ref().1.alpn_protocol() == Some(b"h2");
            if negotiated_h2 {
                let Some(h2_res) = race_cancel(
                    &cancel_notify,
                    &cancel_token_dial,
                    h2::client::Builder::new()
                        .enable_push(false)
                        .handshake::<_, Bytes>(tls_stream),
                )
                .await
                else {
                    let _ = tx.send(Err(DialFailure::Cancelled));
                    return;
                };
                match h2_res {
                    Ok((send_req, h2_conn)) => {
                        tokio::spawn(async move {
                            drive_h2_connection_with_keepalive(
                                h2_conn,
                                H2_KEEPALIVE_INTERVAL,
                                H2_KEEPALIVE_TIMEOUT,
                            )
                            .await;
                            h2_pool.evict_if_conn(&key_owned, conn_id);
                        });
                        let _ = tx.send(Ok(AlpnDialOutcome::H2(send_req)));
                    }
                    Err(err) => {
                        let _ =
                            tx.send(Err(DialFailure::Network(TransportFailure::not_delivered(
                                format!("HTTP/2 handshake failed: {err}"),
                            ))));
                    }
                }
            } else {
                let (tokio_tcp, client_conn) = tls_stream.into_inner();
                let std_tcp = match tokio_tcp.into_std() {
                    Ok(s) => s,
                    Err(err) => {
                        let _ = tx.send(Err(DialFailure::Internal(TransportFailure::Internal(
                            format!("tokio into_std failed: {err}"),
                        ))));
                        return;
                    }
                };
                if let Err(err) = std_tcp.set_nonblocking(false) {
                    let _ = tx.send(Err(DialFailure::Internal(TransportFailure::Internal(
                        format!("restore blocking socket failed: {err}"),
                    ))));
                    return;
                }
                let pooled = PooledTransportStream::Tls(Box::new(rustls::StreamOwned::new(
                    client_conn,
                    std_tcp,
                )));
                let _ = tx.send(Ok(AlpnDialOutcome::Http1(pooled)));
            }
        });
        match rx.recv() {
            Ok(outcome) => outcome,
            Err(_) => Err(if cancel.is_cancelled() {
                DialFailure::Cancelled
            } else {
                DialFailure::Network(TransportFailure::not_delivered(
                    "ALPN dial task terminated unexpectedly".into(),
                ))
            }),
        }
    }

    pub(in crate::engine) fn dial_fresh_with_proxy(
        &self,
        target: &ParsedHttpUrl,
        proxy: Option<&ParsedProxy>,
        cancel: &CancelToken,
    ) -> Result<(PooledTransportStream, CancelGuard), DialFailure> {
        let (stream, guard) = self.connect_tcp_and_proxy_tunnel(target, proxy, cancel)?;
        let pooled = match target.scheme {
            HttpScheme::Http => PooledTransportStream::Plain(stream),
            HttpScheme::Https => {
                let server_name = ServerName::try_from(target.host.clone()).map_err(|err| {
                    DialFailure::Internal(TransportFailure::Internal(format!(
                        "invalid TLS server name: {err}"
                    )))
                })?;
                let conn = rustls::ClientConnection::new(Arc::clone(&self.tls_http1), server_name)
                    .map_err(|err| {
                        DialFailure::Internal(TransportFailure::Internal(format!(
                            "TLS connection init failed: {err}"
                        )))
                    })?;
                let mut tls_stream = rustls::StreamOwned::new(conn, stream);
                while tls_stream.conn.is_handshaking() {
                    if let Err(err) = tls_stream.conn.complete_io(&mut tls_stream.sock) {
                        return Err(if cancel.is_cancelled() {
                            DialFailure::Cancelled
                        } else {
                            DialFailure::Network(TransportFailure::not_delivered(format!(
                                "TLS handshake failed: {err}"
                            )))
                        });
                    }
                }
                PooledTransportStream::Tls(Box::new(tls_stream))
            }
        };
        Ok((pooled, guard))
    }

    pub(in crate::engine) fn take_idle_http1(
        &self,
        key: &KeepAliveKey,
    ) -> Option<PooledTransportStream> {
        loop {
            let mut stream = self.pool.lock().ok()?.pop(key)?;
            // A peer may close after a complete response. Probe outside the pool
            // lock and through TLS so close_notify and buffered plaintext count.
            // Only WouldBlock means idle. EOF, errors or unsolicited bytes make
            // this socket unusable before we commit the next POST to it.
            stream.socket().set_nonblocking(true).ok()?;
            let probe = stream.read(&mut [0]);
            stream.socket().set_nonblocking(false).ok()?;
            if matches!(probe, Err(err) if err.kind() == io::ErrorKind::WouldBlock) {
                return Some(stream);
            }
        }
    }

    pub(in crate::engine) fn send_on_stream(
        &self,
        mut stream: PooledTransportStream,
        headers: &[u8],
        body: &[u8],
        guard: CancelGuard,
        cancel: &CancelToken,
        pool_key: KeepAliveKey,
        reusable_route: bool,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if let Err(err) = write_all_vectored_pair(&mut stream, headers, body) {
            return Err(if cancel.is_cancelled() {
                TransportFailure::Cancelled
            } else {
                TransportFailure::response_head_lost(format!("request write failed: {err}"))
            });
        }
        let mut reader = BufReader::new(stream);
        let (head, connection_close) = match read_http1_head_with_connection(&mut reader) {
            Ok(pair) => pair,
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
            reader: Box::new(PooledBodyReader {
                inner: Some(body_reader),
                _guard: guard,
                reusable: !connection_close && reusable_route,
                cancel: cancel.clone(),
                pool_key,
                pool: Arc::clone(&self.pool),
            }),
        })
    }

    pub(in crate::engine) fn open_stream_with_proxy(
        &self,
        target: &ParsedHttpUrl,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
        proxy: Option<&ParsedProxy>,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        let pool_key = KeepAliveKey {
            scheme: target.scheme,
            host: target.host.clone(),
            port: target.port,
            proxy: proxy.map(|p| p.pool_identity),
        };
        let keep_alive = true;

        // 0. For HTTPS origins when ALPN offers `h2`, prefer multiplexed HTTP/2
        //    over a single shared TLS/proxy connection per `KeepAliveKey`.
        //    Transparently falls back to HTTP/1.1 keep-alive if ALPN selects
        //    `http/1.1` (or no ALPN) without redoing the TLS handshake.
        let mut fallback_tls_stream: Option<PooledTransportStream> = None;
        if target.scheme == HttpScheme::Https && self.tls.alpn_protocols.iter().any(|p| p == b"h2")
        {
            for attempt in 0..2 {
                match self.h2_pool.acquire_or_claim_dial(&pool_key, cancel)? {
                    H2Acquire::Http1Only => break,
                    H2Acquire::Ready { conn_id, send, .. } => {
                        match send_on_h2(
                            send,
                            target,
                            request,
                            trace_id,
                            cancel,
                            &self.h2_pool,
                            &pool_key,
                            conn_id,
                        ) {
                            Ok(body) => return Ok(body),
                            Err(H2SendError::StaleBeforeSend(_)) => {
                                self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                continue;
                            }
                            Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                if attempt == 0 {
                                    continue;
                                }
                                // Fall back to HTTP/1.1 on the same route instead
                                // of failing when the peer/proxy closes H2 before
                                // request body completion.
                                break;
                            }
                            Err(H2SendError::Cancelled) => return Err(TransportFailure::Cancelled),
                            Err(H2SendError::Dropped(detail)) => {
                                self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                return Err(TransportFailure::response_head_lost(detail));
                            }
                            Err(H2SendError::Internal(detail)) => {
                                return Err(TransportFailure::Internal(detail));
                            }
                        }
                    }
                    H2Acquire::ClaimedDial(dial_guard) => {
                        let conn_id = dial_guard.dial_id();
                        match self
                            .dial_https_alpn_with_proxy(target, proxy, &pool_key, conn_id, cancel)
                            .map_err(TransportFailure::from)?
                        {
                            AlpnDialOutcome::H2(send) => {
                                let _ = dial_guard.finish_h2(send.clone());
                                match send_on_h2(
                                    send,
                                    target,
                                    request,
                                    trace_id,
                                    cancel,
                                    &self.h2_pool,
                                    &pool_key,
                                    conn_id,
                                ) {
                                    Ok(body) => return Ok(body),
                                    Err(H2SendError::StaleBeforeSend(detail)) => {
                                        self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                        return Err(TransportFailure::not_delivered(detail));
                                    }
                                    Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                        self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                        if attempt == 0 {
                                            continue;
                                        }
                                        // Both H2 attempts closed before body
                                        // completion; fall back to HTTP/1.1 on
                                        // the same route instead of failing.
                                        break;
                                    }
                                    Err(H2SendError::Cancelled) => {
                                        return Err(TransportFailure::Cancelled);
                                    }
                                    Err(H2SendError::Dropped(detail)) => {
                                        self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                        return Err(TransportFailure::response_head_lost(detail));
                                    }
                                    Err(H2SendError::Internal(detail)) => {
                                        return Err(TransportFailure::Internal(detail));
                                    }
                                }
                            }
                            AlpnDialOutcome::Http1(pooled_tls) => {
                                dial_guard.finish_http1();
                                fallback_tls_stream = Some(pooled_tls);
                                break;
                            }
                        }
                    }
                }
            }
        }

        let is_http_proxy = proxy.is_some_and(ParsedProxy::is_http);
        let plain_via_http_proxy = target.scheme == HttpScheme::Http && is_http_proxy;
        let request_target = if plain_via_http_proxy {
            request.url.as_str()
        } else {
            target.path.as_str()
        };
        let proxy_authorization = if target.scheme == HttpScheme::Http {
            proxy.and_then(ParsedProxy::http_authorization)
        } else {
            None
        };
        let headers = encode_http1_post_headers_mode(
            request_target,
            &target.host_header(),
            request,
            trace_id,
            keep_alive,
            proxy_authorization,
            plain_via_http_proxy,
        )?;

        if let Some(stream) = fallback_tls_stream {
            let cancel_socket = stream
                .socket()
                .try_clone()
                .map_err(|err| TransportFailure::Internal(format!("socket clone failed: {err}")))?;
            let guard = cancel.on_cancel(move || {
                let _ = cancel_socket.shutdown(Shutdown::Both);
            });
            if cancel.is_cancelled() {
                return Err(TransportFailure::Cancelled);
            }
            return self.send_on_stream(
                stream,
                &headers,
                &request.payload,
                guard,
                cancel,
                pool_key,
                keep_alive,
            );
        }

        // 1. Try reusing a warm keep-alive TCP/TLS (or proxied tunnel) connection from the pool.
        if let Some(stream) = self.take_idle_http1(&pool_key) {
            if let Ok(cancel_socket) = stream.socket().try_clone() {
                let guard = cancel.on_cancel(move || {
                    let _ = cancel_socket.shutdown(Shutdown::Both);
                });
                if cancel.is_cancelled() {
                    return Err(TransportFailure::Cancelled);
                }
                // Once a pooled POST enters write_all, a lost response is ambiguous.
                return self.send_on_stream(
                    stream,
                    &headers,
                    &request.payload,
                    guard,
                    cancel,
                    pool_key,
                    true,
                );
            }
        }

        // 2. Dial a fresh TCP (+ optional proxy tunnel + TLS) connection.
        let (stream, guard) = self
            .dial_fresh_with_proxy(target, proxy, cancel)
            .map_err(TransportFailure::from)?;
        self.send_on_stream(
            stream,
            &headers,
            &request.payload,
            guard,
            cancel,
            pool_key,
            keep_alive,
        )
    }
}

impl StreamingTransportPort for HttpStreamingTransport {
    fn heal_geo_blocked(&self, url: &str) -> bool {
        // An explicitly scoped route can only use its admitted proxy set.
        if self.proxy.is_some()
            || self
                .route_service
                .as_ref()
                .is_none_or(|binding| binding.scope.is_some())
        {
            return false;
        }
        let outcome =
            tofu_core_utils::network_auth::mihomo_healer::heal_geo_blocked_controller_for_url(url);
        match &outcome {
            tofu_core_utils::network_auth::mihomo_healer::HealOutcome::EgressBypassInjected {
                listener_url,
                ..
            } => {
                if let (Ok(target), Ok(parsed_proxy)) =
                    (ParsedHttpUrl::parse(url), ParsedProxy::parse(listener_url))
                {
                    let origin = format!(
                        "{}://{}",
                        match target.scheme {
                            HttpScheme::Http => "http",
                            HttpScheme::Https => "https",
                        },
                        target.host_header()
                    );
                    if let Ok(mut guard) = self.healed_proxies.lock() {
                        guard.insert(origin, parsed_proxy);
                    }
                }
                eprintln!("tofu-engine geo-block auto-heal ({url}): {outcome:?}");
                true
            }
            tofu_core_utils::network_auth::mihomo_healer::HealOutcome::NodeRotated { .. } => {
                eprintln!("tofu-engine geo-block auto-heal ({url}): {outcome:?}");
                true
            }
            _ => false,
        }
    }

    fn open_stream(
        &self,
        request: &SealedRequest,
        trace_id: &str,
        cancel: &CancelToken,
    ) -> Result<StreamingHttpBody, TransportFailure> {
        if cancel.is_cancelled() {
            return Err(TransportFailure::Cancelled);
        }
        let target = ParsedHttpUrl::parse(&request.url)?;
        if let Some(ref proxy) = self.proxy {
            return self.open_stream_with_proxy(&target, request, trace_id, cancel, Some(proxy));
        }
        if self
            .route_service
            .as_ref()
            .is_some_and(|binding| binding.scope.is_none())
        {
            let origin_key = format!(
                "{}://{}",
                match target.scheme {
                    HttpScheme::Http => "http",
                    HttpScheme::Https => "https",
                },
                target.host_header()
            );
            let cached = self
                .healed_proxies
                .lock()
                .ok()
                .and_then(|map| map.get(&origin_key).cloned());
            if let Some(healed_proxy) = cached {
                match self.open_stream_with_proxy(
                    &target,
                    request,
                    trace_id,
                    cancel,
                    Some(&healed_proxy),
                ) {
                    Ok(body) => return Ok(body),
                    Err(TransportFailure::Cancelled) => return Err(TransportFailure::Cancelled),
                    Err(error) => {
                        // Future requests will readmit. This one may already have been written.
                        if let Ok(mut guard) = self.healed_proxies.lock() {
                            guard.remove(&origin_key);
                        }
                        return Err(error);
                    }
                }
            }
        }
        let Some(ref binding) = self.route_service else {
            let proxy = if let Some(environment) = &self.environment {
                let url = url::Url::parse(&request.url)
                    .map_err(|_| TransportFailure::Internal("invalid model destination".into()))?;
                environment
                    .resolve_proxy(&url)
                    .map_err(|err| {
                        TransportFailure::Internal(format!("invalid proxy policy: {err:?}"))
                    })?
                    .map(|url| ParsedProxy::parse(url.as_str()))
                    .transpose()?
            } else {
                None
            };
            return self.open_stream_with_proxy(&target, request, trace_id, cancel, proxy.as_ref());
        };

        let mut route_params = serde_json::Map::new();
        route_params.insert("url".to_owned(), json!(request.url));
        if let Some(scope) = binding.scope {
            route_params.insert("scope".to_owned(), json!(scope));
        }
        let candidates = match binding.service.dispatch(
            binding.owner_id,
            "network.route_candidates",
            &Value::Object(route_params),
        ) {
            Ok(Value::Array(items)) if !items.is_empty() => items,
            Ok(Value::Array(_)) => {
                return Err(route_unavailable(RouteAvailabilityFailure::AllUnhealthy));
            }
            Ok(_) => {
                return Err(route_unavailable(RouteAvailabilityFailure::PolicyFailed(
                    "route candidates reply is not an array".into(),
                )));
            }
            Err(RouteServiceError::Policy(RoutePolicyError::SettingsUnavailable))
                if target_is_loopback(&target.host) =>
            {
                return self.open_stream_with_proxy(&target, request, trace_id, cancel, None);
            }
            Err(RouteServiceError::Policy(RoutePolicyError::SettingsUnavailable)) => {
                return Err(route_unavailable(RouteAvailabilityFailure::NotConfigured));
            }
            Err(RouteServiceError::Policy(err)) => {
                return Err(route_unavailable(RouteAvailabilityFailure::PolicyFailed(
                    format!("{err:?}"),
                )));
            }
            Err(RouteServiceError::RouteUnavailable(reason)) => {
                return Err(route_unavailable(match reason {
                    RouteUnavailableReason::NotConfigured => {
                        RouteAvailabilityFailure::NotConfigured
                    }
                    RouteUnavailableReason::AllUnhealthy => RouteAvailabilityFailure::AllUnhealthy,
                }));
            }
            Err(err) => {
                return Err(route_unavailable(RouteAvailabilityFailure::PolicyFailed(
                    format!("{err:?}"),
                )));
            }
        };

        let mut last_err: Option<TransportFailure> = None;
        for entry in candidates {
            if cancel.is_cancelled() {
                return Err(TransportFailure::Cancelled);
            }
            let started = Instant::now();
            // The signed ticket binds the original URL, route ID and exact proxy.
            // Never log the entry, which may contain vault credentials.
            let report = |failure: Option<&str>| {
                let payload = json!({
                    "url": request.url,
                    "route_id": entry["route_id"],
                    "route": entry,
                    "ok": failure.is_none(),
                    "failure": failure,
                    "latency_ms": started.elapsed().as_secs_f64() * 1000.0,
                });
                if let Err(error) =
                    binding
                        .service
                        .dispatch(binding.owner_id, "network.report", &payload)
                {
                    eprintln!("tofu-engine network report rejected: {error:?}");
                }
            };
            let received = |body: &StreamingHttpBody| {
                let auth_failed = body.status == 407 && entry["mode"] == "proxy";
                report(auth_failed.then_some("proxy_authentication"));
            };
            let proxy = match entry.get("proxy_url").and_then(Value::as_str) {
                Some(raw) if !raw.trim().is_empty() => match ParsedProxy::parse(raw) {
                    Ok(p) => Some(p),
                    Err(err) => {
                        report(Some("network"));
                        last_err = Some(err);
                        continue;
                    }
                },
                _ => None,
            };
            let is_http_proxy = proxy.as_ref().is_some_and(ParsedProxy::is_http);
            let plain_via_http_proxy = target.scheme == HttpScheme::Http && is_http_proxy;
            let request_target = if plain_via_http_proxy {
                request.url.as_str()
            } else {
                target.path.as_str()
            };
            let proxy_authorization = if target.scheme == HttpScheme::Http {
                proxy.as_ref().and_then(ParsedProxy::http_authorization)
            } else {
                None
            };
            let keep_alive = true;
            let headers = encode_http1_post_headers_mode(
                request_target,
                &target.host_header(),
                request,
                trace_id,
                keep_alive,
                proxy_authorization,
                plain_via_http_proxy,
            )?;
            let pool_key = KeepAliveKey {
                scheme: target.scheme,
                host: target.host.clone(),
                port: target.port,
                proxy: proxy.as_ref().map(|p| p.pool_identity),
            };

            // 0. Prefer multiplexed HTTP/2 over ALPN on admitted HTTPS routes (direct
            //    or proxied) before falling back to HTTP/1.1 keep-alive.
            let mut fallback_tls_stream: Option<PooledTransportStream> = None;
            let mut route_failed_advance = false;
            if target.scheme == HttpScheme::Https
                && self.tls.alpn_protocols.iter().any(|p| p == b"h2")
            {
                for attempt in 0..2 {
                    match self.h2_pool.acquire_or_claim_dial(&pool_key, cancel)? {
                        H2Acquire::Http1Only => break,
                        H2Acquire::Ready {
                            conn_id,
                            send,
                            drop_reported,
                        } => {
                            match send_on_h2(
                                send,
                                &target,
                                request,
                                trace_id,
                                cancel,
                                &self.h2_pool,
                                &pool_key,
                                conn_id,
                            ) {
                                Ok(body) => {
                                    received(&body);
                                    return Ok(body);
                                }
                                Err(H2SendError::StaleBeforeSend(_)) => {
                                    self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                    continue;
                                }
                                Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                    self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                    if attempt == 0 {
                                        continue;
                                    }
                                    // Fall back cleanly to HTTP/1.1 on this same
                                    // admitted route without advancing routes or
                                    // penalizing route health.
                                    break;
                                }
                                Err(H2SendError::Cancelled) => {
                                    return Err(TransportFailure::Cancelled);
                                }
                                Err(H2SendError::Dropped(detail)) => {
                                    self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                    // Request body was already uploaded over an
                                    // established H2 tunnel; deduplicate per
                                    // `conn_id` and classify as `midstream` so
                                    // one long-thinking EOF on N multiplexed
                                    // streams never trips global `AllUnhealthy`.
                                    if !drop_reported.swap(true, Ordering::AcqRel) {
                                        report(Some("midstream"));
                                    }
                                    return Err(TransportFailure::response_head_lost(detail));
                                }
                                Err(H2SendError::Internal(detail)) => {
                                    return Err(TransportFailure::Internal(detail));
                                }
                            }
                        }
                        H2Acquire::ClaimedDial(dial_guard) => {
                            let conn_id = dial_guard.dial_id();
                            match self.dial_https_alpn_with_proxy(
                                &target,
                                proxy.as_ref(),
                                &pool_key,
                                conn_id,
                                cancel,
                            ) {
                                Ok(AlpnDialOutcome::H2(send)) => {
                                    let (_conn_id, drop_reported) =
                                        dial_guard.finish_h2(send.clone());
                                    match send_on_h2(
                                        send,
                                        &target,
                                        request,
                                        trace_id,
                                        cancel,
                                        &self.h2_pool,
                                        &pool_key,
                                        conn_id,
                                    ) {
                                        Ok(body) => {
                                            received(&body);
                                            return Ok(body);
                                        }
                                        Err(H2SendError::StaleBeforeSend(detail)) => {
                                            self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                            report(Some("network"));
                                            last_err =
                                                Some(TransportFailure::not_delivered(detail));
                                            route_failed_advance = true;
                                            break;
                                        }
                                        Err(H2SendError::ClosedBeforeBodyComplete(_)) => {
                                            self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                            if attempt == 0 {
                                                continue;
                                            }
                                            // Both H2 attempts closed before body
                                            // completion; fall back to HTTP/1.1 on
                                            // this same admitted route.
                                            break;
                                        }
                                        Err(H2SendError::Cancelled) => {
                                            return Err(TransportFailure::Cancelled);
                                        }
                                        Err(H2SendError::Dropped(detail)) => {
                                            self.h2_pool.evict_if_conn(&pool_key, conn_id);
                                            if !drop_reported.swap(true, Ordering::AcqRel) {
                                                report(Some("midstream"));
                                            }
                                            return Err(TransportFailure::response_head_lost(
                                                detail,
                                            ));
                                        }
                                        Err(H2SendError::Internal(detail)) => {
                                            return Err(TransportFailure::Internal(detail));
                                        }
                                    }
                                }
                                Ok(AlpnDialOutcome::Http1(pooled_tls)) => {
                                    dial_guard.finish_http1();
                                    fallback_tls_stream = Some(pooled_tls);
                                    break;
                                }
                                Err(DialFailure::Cancelled) => {
                                    return Err(TransportFailure::Cancelled);
                                }
                                Err(DialFailure::ProxyAuth(err)) => {
                                    report(Some("proxy_authentication"));
                                    last_err = Some(err);
                                    route_failed_advance = true;
                                    break;
                                }
                                Err(DialFailure::Network(err)) => {
                                    report(Some("network"));
                                    last_err = Some(err);
                                    route_failed_advance = true;
                                    break;
                                }
                                Err(DialFailure::Internal(err)) => return Err(err),
                            }
                        }
                    }
                }
            }
            if route_failed_advance {
                continue;
            }

            // Reuse keep-alive stream for direct and proxied routes keyed by
            // (scheme, host, port, proxy identity). Only redial before writing.
            if fallback_tls_stream.is_none() {
                if let Some(stream) = self.take_idle_http1(&pool_key) {
                    if let Ok(cancel_socket) = stream.socket().try_clone() {
                        let guard = cancel.on_cancel(move || {
                            let _ = cancel_socket.shutdown(Shutdown::Both);
                        });
                        if cancel.is_cancelled() {
                            return Err(TransportFailure::Cancelled);
                        }
                        match self.send_on_stream(
                            stream,
                            &headers,
                            &request.payload,
                            guard,
                            cancel,
                            pool_key.clone(),
                            true,
                        ) {
                            Ok(body) => {
                                received(&body);
                                return Ok(body);
                            }
                            Err(TransportFailure::Cancelled) => {
                                return Err(TransportFailure::Cancelled);
                            }
                            Err(error) => {
                                report(Some("network"));
                                return Err(error);
                            }
                        }
                    }
                }
            }

            // Only proven pre-write connection-setup failures advance to another route.
            let (stream, guard) = if let Some(stream) = fallback_tls_stream {
                let cancel_socket = stream.socket().try_clone().map_err(|err| {
                    TransportFailure::Internal(format!("socket clone failed: {err}"))
                })?;
                let guard = cancel.on_cancel(move || {
                    let _ = cancel_socket.shutdown(Shutdown::Both);
                });
                if cancel.is_cancelled() {
                    return Err(TransportFailure::Cancelled);
                }
                (stream, guard)
            } else {
                match self.dial_fresh_with_proxy(&target, proxy.as_ref(), cancel) {
                    Ok(pair) => pair,
                    Err(DialFailure::Cancelled) => return Err(TransportFailure::Cancelled),
                    Err(DialFailure::ProxyAuth(err)) => {
                        report(Some("proxy_authentication"));
                        last_err = Some(err);
                        continue;
                    }
                    Err(DialFailure::Network(err)) => {
                        report(Some("network"));
                        last_err = Some(err);
                        continue;
                    }
                    Err(DialFailure::Internal(err)) => return Err(err),
                }
            };

            // Once bytes are written on an established stream, never replay on another route.
            match self.send_on_stream(
                stream,
                &headers,
                &request.payload,
                guard,
                cancel,
                pool_key,
                keep_alive,
            ) {
                Ok(body) => {
                    received(&body);
                    return Ok(body);
                }
                Err(TransportFailure::Cancelled) => return Err(TransportFailure::Cancelled),
                Err(err) => {
                    report(Some("network"));
                    return Err(err);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            TransportFailure::not_delivered("all admitted outbound network routes failed".into())
        }))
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

pub(in crate::engine) fn request_path_and_host(
    url: &str,
    fallback_addr: SocketAddr,
) -> (String, String) {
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
        let stream = TcpStream::connect(self.addr)
            .map_err(|err| TransportFailure::not_delivered(format!("connect failed: {err}")))?;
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
        let headers = encode_http1_post_headers(&path, &host, request, trace_id)?;
        write_and_open_http1_stream(stream, &headers, &request.payload, guard, cancel)
    }
}
