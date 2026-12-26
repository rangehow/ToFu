//! One `/api/push` socket: handshake and the sender/receiver halves.
//!
//! - Sender: lane priority from [`PushClient`]; after
//!   [`PUSH_DRAIN_PING_SECONDS`] without an outbound frame it sends the
//!   `{"channel":"system","type":"ping"}` keepalive.
//! - Receiver: [`PUSH_RECEIVE_IDLE_TIMEOUT_SECONDS`] without an inbound data
//!   message releases the socket; malformed JSON releases it; a message over
//!   [`WEBSOCKET_MAX_MESSAGE_BYTES`] closes with 1009.
//! - Either half ending ends the socket. A server-side release closes with
//!   1001 ([`PUSH_SERVER_RELEASE_CLOSE_CODE`]); a peer close is answered by
//!   the protocol layer only.

use crate::push::client::{Outgoing, PushClient};
use crate::push::hub::{PushHub, SocketId};
use crate::push::rpc::{RpcLane, SocketHandle};
use futures_util::{FutureExt, SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::future::poll_fn;
use std::sync::Arc;
use std::task::{ready, Context, Poll};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::{sleep_until, Instant};
use tokio_tungstenite::tungstenite::error::CapacityError;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_tungstenite::WebSocketStream;

/// Receive idle timeout in seconds before server releases the socket.
pub const PUSH_RECEIVE_IDLE_TIMEOUT_SECONDS: u64 = 180;
/// Outbound idle window in seconds before sending a keepalive ping frame.
pub const PUSH_DRAIN_PING_SECONDS: u64 = 30;
/// Fixed protocol bound on flushing a WebSocket Close handshake on teardown so
/// a non-reading peer never holds socket shutdown for the full 180s idle window.
const PUSH_CLOSE_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum echoed string length for ping `t` correlation tokens.
const MAX_PING_ECHO_BYTES: usize = 128;
/// Maximum validated length for subscription channel/taskId strings.
const MAX_SUBSCRIBE_CHANNEL_BYTES: usize = 64;
const MAX_SUBSCRIBE_TASK_ID_BYTES: usize = 256;
/// RFC 6455 "going away" close code for server-side release.
pub const PUSH_SERVER_RELEASE_CLOSE_CODE: u16 = 1001;
/// Maximum WebSocket message / frame size in bytes.
pub const WEBSOCKET_MAX_MESSAGE_BYTES: usize = 64 * 1024;
/// WebSocket endpoint path.
pub const PUSH_PATH: &str = "/api/push";
/// Negotiated WebSocket subprotocol for `/api/push`.
pub const PUSH_SUBPROTOCOL: &str = "tofu.push.v1";
/// Subprotocol prefix carrying the session-bound same-origin proof (never echoed).
pub const PUSH_ORIGIN_PROOF_PREFIX: &str = "tofu.origin-proof.";

/// Select the negotiated `/api/push` subprotocol from `Sec-WebSocket-Protocol`.
/// Echoes only [`PUSH_SUBPROTOCOL`], never any `tofu.origin-proof.*` entry.
pub fn select_push_subprotocol(headers: &http::HeaderMap) -> Option<String> {
    headers
        .get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|value| value.trim() == PUSH_SUBPROTOCOL)
        .then(|| PUSH_SUBPROTOCOL.to_owned())
}

/// Extract a hex-encoded `tofu.origin-proof.<hex>` token from `Sec-WebSocket-Protocol`.
pub fn extract_push_origin_proof(headers: &http::HeaderMap) -> Option<&str> {
    headers
        .get_all(http::header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .map(str::trim)
        .find_map(|token| {
            let proof = token.strip_prefix(PUSH_ORIGIN_PROOF_PREFIX)?;
            if proof.len() == 64 && proof.bytes().all(|b| b.is_ascii_hexdigit()) {
                Some(proof)
            } else {
                None
            }
        })
}

#[derive(Debug, Clone, Copy)]
pub struct PushTiming {
    pub ping_after_idle: Duration,
    pub receive_idle: Duration,
}

impl Default for PushTiming {
    fn default() -> Self {
        Self {
            ping_after_idle: Duration::from_secs(PUSH_DRAIN_PING_SECONDS),
            receive_idle: Duration::from_secs(PUSH_RECEIVE_IDLE_TIMEOUT_SECONDS),
        }
    }
}

pub fn websocket_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(WEBSOCKET_MAX_MESSAGE_BYTES))
        .max_frame_size(Some(WEBSOCKET_MAX_MESSAGE_BYTES))
}

pub const PING_FRAME: &str = r#"{"channel":"system","type":"ping"}"#;

pub fn ping_frame() -> &'static str {
    PING_FRAME
}

pub type AbortTask = Box<dyn Fn(&str) + Send + Sync>;
pub type BuildIdProvider = Arc<dyn Fn() -> Option<String> + Send + Sync>;

pub struct Admitted {
    pub id: SocketId,
    pub client: Arc<PushClient>,
    pub abort_task: Option<AbortTask>,
    pub build_id: Option<BuildIdProvider>,
    pub subprotocol: Option<String>,
}

enum End {
    Release,
    TooBig,
    PeerClose,
    Gone,
}

/// One accepted frame belongs to tungstenite until flush completes. Retain
/// only the next unsent frame across reads, never resubmit an accepted one.
enum Batch {
    Idle,
    Feed(Arc<str>),
    Flush,
}

impl Batch {
    fn poll_write<S: futures_util::Sink<Message> + Unpin>(
        &mut self,
        socket: &mut S,
        client: &PushClient,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), End>> {
        while let Self::Feed(text) = self {
            ready!(socket.poll_ready_unpin(cx)).map_err(|_| End::Gone)?;
            socket
                .start_send_unpin(Message::text(text.as_ref()))
                .map_err(|_| End::Gone)?;
            *self = match client.try_next() {
                Some(Outgoing::Text(next)) => Self::Feed(next),
                Some(Outgoing::Closed) => return Poll::Ready(Err(End::Release)),
                None => Self::Flush,
            };
        }
        if matches!(self, Self::Idle) {
            return Poll::Pending;
        }
        socket.poll_flush_unpin(cx).map_err(|_| End::Gone)
    }
}

enum Progress {
    Sent(Result<(), End>),
    Received(Option<Result<Message, WsError>>),
}

struct Registration<'a> {
    client: &'a PushClient,
    handle: &'a SocketHandle,
    hub: &'a PushHub,
    rpc: &'a dyn RpcLane,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.client.disconnect();
        self.hub.unregister_local(self.handle.id);
        self.rpc.close(self.handle);
    }
}

/// Serve an upgraded socket until either half ends, then unregister it.
pub async fn serve_socket<S>(
    mut socket: WebSocketStream<S>,
    admitted: Admitted,
    hub: Arc<PushHub>,
    rpc: Arc<dyn RpcLane>,
    timing: PushTiming,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let Admitted {
        id,
        client,
        abort_task,
        build_id,
        ..
    } = admitted;
    let handle = SocketHandle::new(id, Arc::clone(&client));
    let registration = Registration {
        client: &client,
        handle: &handle,
        hub: &hub,
        rpc: rpc.as_ref(),
    };
    let mut ping_at = Instant::now() + timing.ping_after_idle;
    let mut receive_by = Instant::now() + timing.receive_idle;
    let mut batch = Batch::Idle;
    let end = loop {
        let idle = matches!(batch, Batch::Idle);
        let progress = tokio::select! {
            outgoing = client.next(), if idle => {
                match outgoing {
                    Outgoing::Text(text) => batch = Batch::Feed(text),
                    Outgoing::Closed => break End::Release,
                }
                continue;
            }
            _ = client.disconnected(), if !idle => break End::Release,
            _ = sleep_until(ping_at), if idle => {
                batch = Batch::Feed(Arc::from(ping_frame()));
                continue;
            }
            _ = sleep_until(receive_by) => break End::Release,
            // One socket, one task. Keep polling reads during a stalled write
            // so peer Close/EOF is observed immediately rather than waiting for
            // the 180s receive idle deadline; outbound backpressure is enforced
            // by PushClient's unified capacity/byte bounds and by not renewing
            // `receive_by` while write-stalled.
            progress = poll_fn(|cx| {
                if let Poll::Ready(result) = batch.poll_write(&mut socket, &client, cx) {
                    return Poll::Ready(Progress::Sent(result));
                }
                socket.poll_next_unpin(cx).map(Progress::Received)
            }) => progress,
        };
        let incoming = match progress {
            Progress::Sent(Ok(())) => {
                batch = Batch::Idle;
                ping_at = Instant::now() + timing.ping_after_idle;
                continue;
            }
            Progress::Sent(Err(end)) => break end,
            Progress::Received(incoming) => incoming,
        };
        let message = match incoming {
            Some(Ok(msg @ (Message::Text(_) | Message::Binary(_)))) => msg,
            Some(Ok(Message::Close(_))) => break End::PeerClose,
            Some(Ok(Message::Ping(_))) => {
                // Tungstenite queues the matching Pong internally; transition
                // out of Idle so `poll_flush_unpin` actively drives it out even
                // under partial writes.
                if matches!(batch, Batch::Idle) {
                    batch = Batch::Flush;
                }
                continue;
            }
            Some(Ok(_)) => continue,
            Some(Err(WsError::Capacity(CapacityError::MessageTooLong { .. }))) => {
                break End::TooBig
            }
            Some(Err(_)) | None => break End::Gone,
        };
        if !client.is_connected() {
            break End::Release;
        }
        // Only renew the idle receive deadline when the peer is draining its
        // outbound buffer; a non-reading peer cannot keep a stalled socket
        // alive indefinitely by sending pings.
        if idle {
            receive_by = Instant::now() + timing.receive_idle;
        }
        if let Received::Release = receive_frame(
            message.into_data().as_ref(),
            &handle,
            &hub,
            abort_task.as_deref(),
            build_id.as_ref(),
            rpc.as_ref(),
        ) {
            break End::Release;
        }
    };

    // Releasing the slot never depends on the peer draining its socket.
    let can_wait = !hub.is_draining() && client.is_connected() && matches!(batch, Batch::Idle);
    drop(registration);
    let close = tokio::task::unconstrained(async {
        let code = match end {
            End::Release => CloseCode::from(PUSH_SERVER_RELEASE_CLOSE_CODE),
            End::TooBig => CloseCode::Size,
            // Tungstenite already queued the exact reply to the peer's Close.
            End::PeerClose => return socket.flush().await,
            End::Gone => return Ok(()),
        };
        socket
            .close(Some(CloseFrame {
                code,
                reason: "".into(),
            }))
            .await
    });
    if can_wait {
        let close_deadline = receive_by.min(Instant::now() + PUSH_CLOSE_HANDSHAKE_TIMEOUT);
        let _ = tokio::time::timeout_at(close_deadline, close).await;
    } else {
        // Try the normal close even at shutdown, but never park on a stalled write.
        let _ = close.now_or_never();
    }
}

enum Received {
    Done,
    /// Malformed JSON releases the socket.
    Release,
}

fn receive_frame(
    bytes: &[u8],
    handle: &SocketHandle,
    hub: &PushHub,
    abort_task: Option<&(dyn Fn(&str) + Send + Sync)>,
    build_id: Option<&BuildIdProvider>,
    rpc: &dyn RpcLane,
) -> Received {
    let Ok(raw) = serde_json::from_slice::<Value>(bytes) else {
        return Received::Release;
    };
    if rpc.receive(handle, &raw) {
        return Received::Done;
    }
    if let Value::Object(frame) = &raw {
        handle_client_frame(frame, handle, hub, abort_task, build_id);
    }
    Received::Done
}

fn valid_subscription_token(value: &str, max_bytes: usize) -> bool {
    !value.is_empty() && value.len() <= max_bytes && !value.bytes().any(|b| b.is_ascii_control())
}

fn bounded_ping_echo(value: Option<&Value>) -> Value {
    match value {
        None | Some(Value::Null) => Value::Null,
        Some(v @ (Value::Bool(_) | Value::Number(_))) => v.clone(),
        Some(Value::String(s)) if s.len() <= MAX_PING_ECHO_BYTES => Value::String(s.clone()),
        Some(_) => Value::Null,
    }
}

fn handle_client_frame(
    frame: &Map<String, Value>,
    handle: &SocketHandle,
    hub: &PushHub,
    abort_task: Option<&(dyn Fn(&str) + Send + Sync)>,
    build_id: Option<&BuildIdProvider>,
) {
    if frame.is_empty() {
        return;
    }
    let action = frame.get("action").and_then(Value::as_str).unwrap_or("");
    let channel = frame.get("channel").and_then(Value::as_str).unwrap_or("");
    let task_id = match frame.get("taskId") {
        None => Some("*"),
        Some(Value::String(task)) => Some(task.as_str()),
        Some(_) => None,
    };
    match action {
        "subscribe" if valid_subscription_token(channel, MAX_SUBSCRIBE_CHANNEL_BYTES) => {
            if let Some(task_id) =
                task_id.filter(|id| valid_subscription_token(id, MAX_SUBSCRIBE_TASK_ID_BYTES))
            {
                hub.subscribe_local(handle.id, channel, task_id);
            }
        }
        "unsubscribe" if valid_subscription_token(channel, MAX_SUBSCRIBE_CHANNEL_BYTES) => {
            if let Some(task_id) =
                task_id.filter(|id| valid_subscription_token(id, MAX_SUBSCRIBE_TASK_ID_BYTES))
            {
                hub.unsubscribe_local(handle.id, channel, task_id);
            }
        }
        "abort" if channel == "chat" && frame.get("taskId").is_some() && task_id != Some("*") => {
            if let (Some(abort), Some(task_id)) = (abort_task, task_id) {
                abort(task_id);
            }
        }
        "ping" => {
            let mut pong = Map::new();
            pong.insert("channel".into(), json!("system"));
            pong.insert("type".into(), json!("pong"));
            pong.insert("t".into(), bounded_ping_echo(frame.get("t")));
            if let Some(current_build) = build_id.and_then(|provider| provider()) {
                pong.insert("buildId".into(), Value::String(current_build));
            }
            handle.enqueue_control(Arc::from(Value::Object(pong).to_string()));
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::header::HeaderValue;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{duplex, DuplexStream};
    use tokio_tungstenite::tungstenite::protocol::Role;

    #[derive(Default)]
    struct TestRpc(AtomicUsize);

    impl RpcLane for TestRpc {
        fn receive(&self, _: &SocketHandle, _: &Value) -> bool {
            false
        }

        fn close(&self, _: &SocketHandle) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn admit(hub: &PushHub) -> Admitted {
        let client = Arc::new(PushClient::new("1".into(), "".into(), 1));
        let id = hub.register(client.clone(), hub.generation()).unwrap();
        hub.subscribe(id, "chat", "task");
        Admitted {
            id,
            client,
            abort_task: None,
            build_id: None,
            subprotocol: None,
        }
    }

    async fn sockets() -> (WebSocketStream<DuplexStream>, WebSocketStream<DuplexStream>) {
        let (server, peer) = duplex(64);
        (
            WebSocketStream::from_raw_socket(server, Role::Server, Some(websocket_config())).await,
            WebSocketStream::from_raw_socket(peer, Role::Client, None).await,
        )
    }

    #[tokio::test]
    async fn stalled_write_releases_socket_on_shutdown_overflow_or_peer_close() {
        for exit in ["shutdown", "overflow", "peer", "abort"] {
            let (socket, mut peer) = sockets().await;
            let hub = Arc::new(PushHub::new());
            let rpc = Arc::new(TestRpc::default());
            let admitted = admit(&hub);
            let client = admitted.client.clone();
            let mut serving = Box::pin(serve_socket(
                socket,
                admitted,
                hub.clone(),
                rpc.clone(),
                PushTiming::default(),
            ));
            // The server dequeues the frame, but it cannot flush into 64 bytes.
            assert_eq!(
                hub.deliver("chat", "task", "1", None, "x".repeat(256).into()),
                1
            );
            assert!(serving.as_mut().now_or_never().is_none());
            assert_eq!(client.queued_events(), 0);
            match exit {
                "shutdown" => assert_eq!(hub.close_for_shutdown(), 1),
                "overflow" => {
                    for text in ["queued", "overflow"] {
                        hub.deliver("chat", "task", "1", None, text.into());
                    }
                    assert!(!client.is_connected());
                }
                "peer" => peer.close(None).await.unwrap(),
                "abort" => {}
                _ => unreachable!(),
            }
            if exit != "abort" {
                assert!(serving.as_mut().now_or_never().is_some(), "held by {exit}");
            }
            drop(serving);
            assert_eq!(rpc.0.load(Ordering::SeqCst), 1);
            assert!(!client.is_connected());
            assert_eq!(hub.client_count(), 0);
            assert_eq!(hub.subscription_buckets(), 0);
            assert!(!hub.has_subscriber("chat", "task", "1"));
            if exit == "overflow" {
                let next = admit(&hub);
                assert_eq!(next.client.try_next(), None);
                assert_eq!(hub.deliver("chat", "task", "1", None, "fresh".into()), 1);
                assert_eq!(next.client.try_next(), Some(Outgoing::Text("fresh".into())));
                hub.unregister(next.id);
            }
        }
    }

    #[tokio::test]
    async fn stalled_flush_resumes_once_and_preserves_control_priority() {
        let (socket, mut peer) = sockets().await;
        let hub = Arc::new(PushHub::new());
        let admitted = admit(&hub);
        let mut serving = Box::pin(serve_socket(
            socket,
            admitted,
            hub.clone(),
            Arc::new(TestRpc::default()),
            PushTiming::default(),
        ));
        let first = "x".repeat(256);
        hub.deliver("chat", "task", "1", None, first.clone().into());
        assert!(serving.as_mut().now_or_never().is_none());
        peer.send(Message::text(r#"{"action":"ping","t":27}"#))
            .await
            .unwrap();
        assert!(serving.as_mut().now_or_never().is_none());
        hub.deliver("chat", "task", "1", None, "last".into());
        let receive = async {
            assert_eq!(peer.next().await.unwrap().unwrap(), Message::text(first));
            let pong = peer.next().await.unwrap().unwrap().into_data();
            assert_eq!(
                serde_json::from_slice::<Value>(&pong).unwrap(),
                json!({"channel":"system","type":"pong","t":27})
            );
            assert_eq!(peer.next().await.unwrap().unwrap(), Message::text("last"));
        };
        tokio::select! {
            _ = &mut serving => panic!("released a healthy reader"),
            _ = receive => {}
        }
        hub.close_for_shutdown();
        assert!(serving.as_mut().now_or_never().is_some());
        assert!(
            matches!(peer.next().await, Some(Ok(Message::Close(Some(frame)))) if frame.code == CloseCode::Away)
        );
    }

    #[tokio::test]
    async fn writable_peer_receives_queued_frame_ping_and_close_ack_once() {
        let (socket, mut peer) = sockets().await;
        let hub = Arc::new(PushHub::new());
        let admitted = admit(&hub);
        let mut serving = Box::pin(serve_socket(
            socket,
            admitted,
            hub.clone(),
            Arc::new(TestRpc::default()),
            PushTiming::default(),
        ));
        hub.deliver("chat", "task", "1", None, "first".into());
        assert!(serving.as_mut().now_or_never().is_none());
        assert_eq!(peer.next().await.unwrap().unwrap(), Message::text("first"));
        peer.send(Message::Ping(b"id".to_vec().into()))
            .await
            .unwrap();
        assert!(serving.as_mut().now_or_never().is_none());
        assert_eq!(
            peer.next().await.unwrap().unwrap(),
            Message::Pong(b"id".to_vec().into())
        );
        let close = CloseFrame {
            code: CloseCode::Normal,
            reason: "finished".into(),
        };
        peer.close(Some(close.clone())).await.unwrap();
        assert!(serving.as_mut().now_or_never().is_some());
        assert_eq!(
            peer.next().await.unwrap().unwrap(),
            Message::Close(Some(close))
        );
        assert!(peer.next().await.is_none());
    }

    #[test]
    fn select_subprotocol_echoes_only_push_v1_never_origin_proof() {
        let proof = "a".repeat(64);
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&format!(
                "{PUSH_SUBPROTOCOL}, {PUSH_ORIGIN_PROOF_PREFIX}{proof}"
            ))
            .unwrap(),
        );
        assert_eq!(
            select_push_subprotocol(&headers).as_deref(),
            Some(PUSH_SUBPROTOCOL)
        );
        assert_eq!(extract_push_origin_proof(&headers), Some(proof.as_str()));

        let mut proof_only = http::HeaderMap::new();
        proof_only.insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_str(&format!("{PUSH_ORIGIN_PROOF_PREFIX}{proof}")).unwrap(),
        );
        assert_eq!(select_push_subprotocol(&proof_only), None);
        assert_eq!(extract_push_origin_proof(&proof_only), Some(proof.as_str()));
    }

    #[test]
    fn extract_origin_proof_rejects_malformed_tokens() {
        let mut headers = http::HeaderMap::new();
        headers.insert(
            http::header::SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static("tofu.push.v1, tofu.origin-proof.not-hex"),
        );
        assert_eq!(extract_push_origin_proof(&headers), None);
    }

    #[tokio::test]
    async fn peer_close_after_inbound_ping_during_stalled_write_exits_immediately() {
        let (socket, mut peer) = sockets().await;
        let hub = Arc::new(PushHub::new());
        let admitted = admit(&hub);
        let mut serving = Box::pin(serve_socket(
            socket,
            admitted,
            hub.clone(),
            Arc::new(TestRpc::default()),
            PushTiming::default(),
        ));
        // Stall outbound flush into 64-byte duplex buffer.
        assert_eq!(
            hub.deliver("chat", "task", "1", None, "x".repeat(256).into()),
            1
        );
        assert!(serving.as_mut().now_or_never().is_none());
        // First inbound frame while write-stalled (previously tripped read_during_write).
        peer.send(Message::text(r#"{"action":"ping","t":1}"#))
            .await
            .unwrap();
        assert!(serving.as_mut().now_or_never().is_none());
        // Peer now closes without reading the stalled frame; server must observe Close immediately.
        peer.close(None).await.unwrap();
        assert!(
            serving.as_mut().now_or_never().is_some(),
            "peer Close after inbound frame during stalled write must release socket immediately"
        );
        assert_eq!(hub.client_count(), 0);
    }
}
