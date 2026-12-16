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
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use std::sync::Arc;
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
    /// Server-side release: close with 1001.
    Release,
    /// Inbound message over the size limit: close with 1009.
    TooBig,
    /// The peer closed or the transport failed; nothing more to send.
    Gone,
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
    let mut ping_at = Instant::now() + timing.ping_after_idle;
    let mut receive_by = Instant::now() + timing.receive_idle;
    let end = 'outer: loop {
        tokio::select! {
            outgoing = client.next() => match outgoing {
                Outgoing::Text(text) => {
                    if socket.feed(Message::text(text.as_ref())).await.is_err() {
                        break End::Gone;
                    }
                    let mut closed = false;
                    while let Some(more) = client.try_next() {
                        match more {
                            Outgoing::Text(next_text) => {
                                if socket.feed(Message::text(next_text.as_ref())).await.is_err() {
                                    break 'outer End::Gone;
                                }
                            }
                            Outgoing::Closed => {
                                closed = true;
                                break;
                            }
                        }
                    }
                    if socket.flush().await.is_err() {
                        break End::Gone;
                    }
                    ping_at = Instant::now() + timing.ping_after_idle;
                    if closed {
                        break End::Release;
                    }
                }
                Outgoing::Closed => break End::Release,
            },
            _ = sleep_until(ping_at) => {
                if socket.send(Message::text(ping_frame())).await.is_err() {
                    break End::Gone;
                }
                ping_at = Instant::now() + timing.ping_after_idle;
            }
            _ = sleep_until(receive_by) => break End::Release,
            incoming = socket.next() => match incoming {
                Some(Ok(Message::Text(text))) => {
                    receive_by = Instant::now() + timing.receive_idle;
                    if let Received::Release = receive_frame(
                        text.as_bytes(),
                        &handle,
                        &hub,
                        abort_task.as_deref(),
                        build_id.as_ref(),
                        rpc.as_ref(),
                    ) {
                        break End::Release;
                    }
                }
                Some(Ok(Message::Binary(bytes))) => {
                    receive_by = Instant::now() + timing.receive_idle;
                    if let Received::Release = receive_frame(
                        &bytes,
                        &handle,
                        &hub,
                        abort_task.as_deref(),
                        build_id.as_ref(),
                        rpc.as_ref(),
                    ) {
                        break End::Release;
                    }
                }
                Some(Ok(Message::Close(_))) | None => break End::Gone,
                Some(Ok(_)) => {}
                Some(Err(WsError::Capacity(CapacityError::MessageTooLong { .. }))) => break End::TooBig,
                Some(Err(_)) => break End::Gone,
            },
        }
    };
    let code = match end {
        End::Release => Some(CloseCode::from(PUSH_SERVER_RELEASE_CLOSE_CODE)),
        End::TooBig => Some(CloseCode::Size),
        End::Gone => None,
    };
    if let Some(code) = code {
        let _ = socket
            .close(Some(CloseFrame {
                code,
                reason: "".into(),
            }))
            .await;
    }
    rpc.close(&handle);
    client.disconnect();
    let _ = hub.unregister(id);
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
        "subscribe" if !channel.is_empty() => {
            if let Some(task_id) = task_id {
                let _ = hub.subscribe(handle.id, channel, task_id);
            }
        }
        "unsubscribe" if !channel.is_empty() => {
            if let Some(task_id) = task_id {
                let _ = hub.unsubscribe(handle.id, channel, task_id);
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
            pong.insert("t".into(), frame.get("t").cloned().unwrap_or(Value::Null));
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
}
