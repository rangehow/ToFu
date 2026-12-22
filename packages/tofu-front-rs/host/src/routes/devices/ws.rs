//! Native full-duplex WebSocket transport for paired `tofu-node` devices
//! (`/api/desktop/ws`, subprotocol `tofu.desktop.v3`).
//!
//! Eliminates HTTP long-poll round-trip gaps for Skydive-style computer use,
//! continuous delta frame streaming, and remote node CDP execution while
//! reusing the exact `agents:bridge` credential gate, `poll_device` admission,
//! owner/tenant binding, and Home permission ceilings of `POST /api/desktop/poll`.

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::header::{
    CACHE_CONTROL, CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_PROTOCOL, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper_util::rt::TokioIo;
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use crate::auth::AuthContext;
use crate::routes::{now_seconds, NativeRoutes};
use crate::storage_auth::{AuthGate, GateDecision};
use crate::{BoxBody, BoxError};

pub const DESKTOP_WS_PATH: &str = "/api/desktop/ws";
pub const DESKTOP_WS_SUBPROTOCOL: &str = "tofu.desktop.v3";
const MAX_DESKTOP_WS_BYTES: usize = 16 * 1024 * 1024;
const AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_WAIT_SLICE: Duration = Duration::from_millis(25);
const HEARTBEAT_PUSH_INTERVAL: Duration = Duration::from_secs(4);

fn header_has_token(
    request: &Request<Incoming>,
    name: hyper::header::HeaderName,
    token: &str,
) -> bool {
    request
        .headers()
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|item| item.trim().eq_ignore_ascii_case(token))
}

fn empty_response(status: StatusCode) -> Response<BoxBody> {
    let mut response = Response::new(
        Empty::<Bytes>::new()
            .map_err(|never| match never {})
            .map_err(BoxError::from)
            .boxed(),
    );
    *response.status_mut() = status;
    if status != StatusCode::SWITCHING_PROTOCOLS {
        let headers = response.headers_mut();
        headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
        headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    }
    response
}

/// Returns true when `request` is an RFC 6455 WebSocket upgrade for `/api/desktop/ws`.
pub fn accepts(request: &Request<Incoming>) -> bool {
    request.uri().path() == DESKTOP_WS_PATH
        && request.method() == Method::GET
        && header_has_token(request, UPGRADE, "websocket")
        && header_has_token(request, CONNECTION, "upgrade")
        && request.headers().contains_key("sec-websocket-key")
        && request
            .headers()
            .get("sec-websocket-version")
            .is_some_and(|version| version == "13")
}

fn ws_config() -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(MAX_DESKTOP_WS_BYTES))
        .max_frame_size(Some(MAX_DESKTOP_WS_BYTES))
}

/// Upgrade and serve one `/api/desktop/ws` paired-node connection.
pub async fn handle_upgrade(
    mut request: Request<Incoming>,
    auth: Arc<AuthGate>,
    routes: Option<Arc<NativeRoutes>>,
) -> Response<BoxBody> {
    let Some(routes) = routes else {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    };

    let offers_subprotocol = request
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == DESKTOP_WS_SUBPROTOCOL);

    let pre_auth_principal: Option<AuthContext> = if let Some(secret) = request
        .headers()
        .get("x-bridge-secret")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        match auth.authorize_browser_ws_secret(secret).await {
            GateDecision::Allow(Some(ctx)) => Some(ctx),
            GateDecision::Unavailable { .. } => {
                return empty_response(StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => return empty_response(StatusCode::UNAUTHORIZED),
        }
    } else if !offers_subprotocol {
        return empty_response(StatusCode::UNAUTHORIZED);
    } else {
        None
    };

    let key = request
        .headers()
        .get("sec-websocket-key")
        .map(|key| derive_accept_key(key.as_bytes()))
        .unwrap_or_default();
    let mut response = empty_response(StatusCode::SWITCHING_PROTOCOLS);
    let headers = response.headers_mut();
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    if let Ok(accept) = HeaderValue::from_str(&key) {
        headers.insert(SEC_WEBSOCKET_ACCEPT, accept);
    }
    if offers_subprotocol {
        headers.insert(
            SEC_WEBSOCKET_PROTOCOL,
            HeaderValue::from_static(DESKTOP_WS_SUBPROTOCOL),
        );
    }

    let upgrade = hyper::upgrade::on(&mut request);
    crate::spawn_task(async move {
        let Ok(upgraded) = upgrade.await else {
            return;
        };
        let socket = WebSocketStream::from_raw_socket(
            TokioIo::new(upgraded),
            Role::Server,
            Some(ws_config()),
        )
        .await;
        serve_desktop_ws(socket, pre_auth_principal, auth, routes).await;
    });
    response
}

fn poll_reply_envelope(reply: &super::poll::DevicePollReply, now: f64) -> Value {
    let mut out = json!({
        "protocol_version": 3,
        "server_time": now,
        "commands": reply.commands,
    });
    if reply.manifest_resync_required {
        out["manifest_resync_required"] = Value::Bool(true);
    }
    if let Some(ref fp) = reply.pending_fingerprint {
        out["node"] = json!({
            "state": "pending_confirmation",
            "fingerprint": fp,
        });
    }
    out
}

async fn serve_desktop_ws<S>(
    mut socket: WebSocketStream<S>,
    pre_auth: Option<AuthContext>,
    auth: Arc<AuthGate>,
    routes: Arc<NativeRoutes>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let principal = match pre_auth {
        Some(ctx) => ctx,
        None => {
            let first = tokio::time::timeout(AUTH_HANDSHAKE_TIMEOUT, socket.next()).await;
            let Ok(Some(Ok(Message::Text(text)))) = first else {
                let _ = socket
                    .close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "bridge auth timeout".into(),
                    }))
                    .await;
                return;
            };
            let parsed = serde_json::from_str::<Value>(&text).ok();
            let secret = parsed
                .as_ref()
                .filter(|v| v["type"] == "auth")
                .and_then(|v| v["secret"].as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let Some(secret) = secret else {
                let _ = socket
                    .send(Message::Text(
                        json!({"ok": false, "error": "bridge_auth_required"})
                            .to_string()
                            .into(),
                    ))
                    .await;
                let _ = socket.close(None).await;
                return;
            };
            match auth.authorize_browser_ws_secret(secret).await {
                GateDecision::Allow(Some(ctx)) => {
                    let _ = socket
                        .send(Message::Text(
                            json!({"type": "auth_ok", "ok": true, "protocol_version": 3})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    ctx
                }
                _ => {
                    let _ = socket
                        .send(Message::Text(
                            json!({"ok": false, "error": "bridge_auth_required"})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = socket.close(None).await;
                    return;
                }
            }
        }
    };

    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<Message>(64);
    let writer = crate::spawn_task(async move {
        while let Some(msg) = out_rx.recv().await {
            if ws_tx.send(msg).await.is_err() {
                break;
            }
        }
    });

    // Background command push pump: once the node sends its first registration
    // frame, keep its presence warm and immediately push newly queued commands.
    let (frame_tx, mut frame_rx) = tokio::sync::watch::channel::<Option<Map<String, Value>>>(None);
    let pump_routes = Arc::clone(&routes);
    let pump_principal = principal.clone();
    let pump_out = out_tx.clone();
    let pump = crate::spawn_task(async move {
        while frame_rx.borrow().is_none() {
            if frame_rx.changed().await.is_err() {
                return;
            }
        }
        let mut last_keepalive = tokio::time::Instant::now();
        loop {
            tokio::time::sleep(COMMAND_WAIT_SLICE).await;
            let Some(agent_frame) = frame_rx.borrow().clone() else {
                break;
            };
            let now = now_seconds();
            let reply = match super::poll_device(
                &pump_routes,
                &pump_principal,
                &agent_frame,
                Some((&[], &[])),
                now,
            )
            .await
            {
                Ok(r) => r,
                Err(_) => break,
            };
            let has_commands = reply
                .commands
                .as_array()
                .is_some_and(|rows| !rows.is_empty());
            if has_commands || reply.manifest_resync_required {
                let msg = poll_reply_envelope(&reply, now).to_string();
                if pump_out.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
                last_keepalive = tokio::time::Instant::now();
            } else if last_keepalive.elapsed() >= HEARTBEAT_PUSH_INTERVAL {
                last_keepalive = tokio::time::Instant::now();
            }
        }
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if payload["type"] == "ping" {
                    let _ = out_tx
                        .send(Message::Text(
                            json!({"type": "pong", "ok": true, "server_time": now_seconds()})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    continue;
                }
                let Some(agent) = payload.get("agent").and_then(Value::as_object) else {
                    continue;
                };
                let results = payload
                    .get("results")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let streams = payload
                    .get("streams")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut template = agent.clone();
                // Do not replay one-shot manifest/delta fields in background keepalive ticks.
                template.remove("manifest");
                template.remove("manifest_delta");
                let _ = frame_tx.send(Some(template));

                let now = now_seconds();
                match super::poll_device(
                    &routes,
                    &principal,
                    agent,
                    Some((&results, &streams)),
                    now,
                )
                .await
                {
                    Ok(reply) => {
                        let envelope = poll_reply_envelope(&reply, now);
                        let _ = out_tx
                            .send(Message::Text(envelope.to_string().into()))
                            .await;
                    }
                    Err(err) => {
                        let _ = out_tx
                            .send(Message::Text(
                                json!({
                                    "ok": false,
                                    "error": err.code,
                                    "detail": err.message,
                                })
                                .to_string()
                                .into(),
                            ))
                            .await;
                        if err.code == "desktop_node_identity_conflict"
                            || err.code == "desktop_node_unregistered"
                        {
                            break;
                        }
                    }
                }
            }
            Message::Ping(data) => {
                let _ = out_tx.send(Message::Pong(data)).await;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    drop(frame_tx);
    pump.abort();
    drop(out_tx);
    let _ = writer.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_ws_constants_match_contract() {
        assert_eq!(DESKTOP_WS_PATH, "/api/desktop/ws");
        assert_eq!(DESKTOP_WS_SUBPROTOCOL, "tofu.desktop.v3");
    }

    #[test]
    fn desktop_ws_poll_reply_envelope_preserves_resync_and_pending_state() {
        let ready = poll_reply_envelope(
            &super::super::poll::DevicePollReply {
                manifest_resync_required: true,
                commands: json!([{"id": "c1", "type": "desktop_step"}]),
                pending_fingerprint: None,
            },
            1700000000.5,
        );
        assert_eq!(ready["protocol_version"], 3);
        assert_eq!(ready["manifest_resync_required"], true);
        assert_eq!(ready["commands"][0]["id"], "c1");
        assert!(ready.get("node").is_none());

        let pending = poll_reply_envelope(
            &super::super::poll::DevicePollReply {
                manifest_resync_required: false,
                commands: json!([]),
                pending_fingerprint: Some("ABCD-1234".into()),
            },
            1700000001.0,
        );
        assert_eq!(pending["node"]["state"], "pending_confirmation");
        assert_eq!(pending["node"]["fingerprint"], "ABCD-1234");
    }

    #[test]
    fn desktop_ws_empty_response_headers_follow_security_invariants() {
        let unauth = empty_response(StatusCode::UNAUTHORIZED);
        assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            unauth.headers().get(CACHE_CONTROL),
            Some(&HeaderValue::from_static("no-store"))
        );
        assert_eq!(
            unauth.headers().get(X_CONTENT_TYPE_OPTIONS),
            Some(&HeaderValue::from_static("nosniff"))
        );
        let upgrade = empty_response(StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(upgrade.headers().get(CACHE_CONTROL), None);
    }
}
