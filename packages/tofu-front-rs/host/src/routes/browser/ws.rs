//! Native WebSocket transport upgrade for the ToFu Browser Extension Bridge
//! (`/api/browser/ws`).
//!
//! Eliminates repeated HTTP headers and inter-poll latency gaps by streaming
//! `BrowserBridge` commands over a single full-duplex RFC 6455 socket while
//! preserving the exact `agents:bridge` authorization, owner isolation,
//! protocol-version check, and single-use command receipt semantics of
//! `POST /api/browser/poll`.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{SinkExt, StreamExt};
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode};
use http_body_util::{BodyExt, Empty};
use hyper::body::Incoming;
use hyper::header::{
    CACHE_CONTROL, CONNECTION, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_PROTOCOL, UPGRADE,
    X_CONTENT_TYPE_OPTIONS,
};
use hyper_util::rt::TokioIo;
use serde_json::{json, Value};
use tokio::sync::{mpsc, Notify};
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use tofu_browser::bridge::{BridgePort, PollError, MAX_POLL_BODY_BYTES};
use tofu_browser::protocol::PROTOCOL_VERSION;

use crate::storage_auth::{AuthGate, GateDecision};
use crate::{BoxBody, BoxError};

pub const BROWSER_WS_PATH: &str = "/api/browser/ws";
pub const BROWSER_WS_SUBPROTOCOL: &str = "tofu.browser.v2";
const AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

fn header_has_token(
    request: &Request<Incoming>,
    name: hyper::header::HeaderName,
    token: &str,
) -> bool {
    crate::routes::header_has_token(request.headers(), name, token)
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

fn origin_permitted(headers: &HeaderMap, host: &str) -> bool {
    let Some(origin) = headers
        .get(http::header::ORIGIN)
        .and_then(|v| v.to_str().ok())
    else {
        return true;
    };
    let trimmed = origin.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("chrome-extension://")
        || trimmed.starts_with("moz-extension://")
        || trimmed.starts_with("safari-web-extension://")
    {
        return true;
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return false;
    };
    let Some(origin_host) = parsed.host_str() else {
        return false;
    };
    let host_only = host
        .parse::<http::uri::Authority>()
        .ok()
        .map(|a| a.host().to_ascii_lowercase())
        .unwrap_or_default();
    !host_only.is_empty() && origin_host.eq_ignore_ascii_case(&host_only)
}

/// Returns true when `request` is an RFC 6455 WebSocket upgrade for `/api/browser/ws`.
pub fn accepts(request: &Request<Incoming>) -> bool {
    request.uri().path() == BROWSER_WS_PATH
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
        .max_message_size(Some(MAX_POLL_BODY_BYTES))
        .max_frame_size(Some(MAX_POLL_BODY_BYTES))
}

fn poll_error_json(err: PollError, batch_id: Option<&Value>) -> Value {
    let mut out = json!({
        "ok": false,
        "error": err.code(),
        "requiredProtocolVersion": PROTOCOL_VERSION,
    });
    if let Some(bid) = batch_id.filter(|v| !v.is_null()) {
        out["batchId"] = bid.clone();
    }
    out
}

fn attach_ws_ack(value: &mut Value, batch_id: Option<&Value>, results_acked: usize) {
    if let Some(obj) = value.as_object_mut() {
        obj.insert("ack".into(), Value::Bool(true));
        obj.insert("resultsAcked".into(), json!(results_acked));
        if let Some(bid) = batch_id.filter(|v| !v.is_null()) {
            obj.insert("batchId".into(), bid.clone());
        }
    }
}

struct InboundPollGuard {
    active_inbound: Arc<AtomicUsize>,
    pump_resume: Arc<Notify>,
}

impl InboundPollGuard {
    fn acquire(active_inbound: &Arc<AtomicUsize>, pump_resume: &Arc<Notify>) -> Self {
        active_inbound.fetch_add(1, Ordering::AcqRel);
        Self {
            active_inbound: Arc::clone(active_inbound),
            pump_resume: Arc::clone(pump_resume),
        }
    }
}

impl Drop for InboundPollGuard {
    fn drop(&mut self) {
        if self.active_inbound.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.pump_resume.notify_one();
        }
    }
}

/// Upgrade and serve one `/api/browser/ws` connection.
pub async fn handle_upgrade(
    mut request: Request<Incoming>,
    auth: Arc<AuthGate>,
    bridge: Option<Arc<dyn BridgePort>>,
) -> Response<BoxBody> {
    let Some(bridge) = bridge else {
        return empty_response(StatusCode::SERVICE_UNAVAILABLE);
    };
    let host = request
        .headers()
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    if !origin_permitted(request.headers(), &host) {
        return empty_response(StatusCode::FORBIDDEN);
    }

    let offers_subprotocol = request
        .headers()
        .get_all(SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|p| p.trim() == BROWSER_WS_SUBPROTOCOL);

    // Pre-upgrade header authentication (native clients / tests).
    let pre_auth_owner: Option<u64> = if let Some(secret) = request
        .headers()
        .get("x-bridge-secret")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        match auth.authorize_browser_ws_secret(secret).await {
            GateDecision::Allow(Some(ctx)) => {
                match ctx.owner_user_id.and_then(|id| u64::try_from(id).ok()) {
                    Some(owner) => Some(owner),
                    None => return empty_response(StatusCode::UNAUTHORIZED),
                }
            }
            GateDecision::Unavailable { .. } => {
                return empty_response(StatusCode::SERVICE_UNAVAILABLE)
            }
            _ => return empty_response(StatusCode::UNAUTHORIZED),
        }
    } else if !offers_subprotocol {
        // Without an explicit header secret, require the `tofu.browser.v2`
        // subprotocol so Chrome MV3 workers perform first-frame auth.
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
            HeaderValue::from_static(BROWSER_WS_SUBPROTOCOL),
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
        serve_browser_ws(socket, pre_auth_owner, auth, bridge).await;
    });
    response
}

async fn serve_browser_ws<S>(
    mut socket: WebSocketStream<S>,
    pre_auth_owner: Option<u64>,
    auth: Arc<AuthGate>,
    bridge: Arc<dyn BridgePort>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let owner = match pre_auth_owner {
        Some(owner) => owner,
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
                let _ = socket
                    .close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "bridge_auth_required".into(),
                    }))
                    .await;
                return;
            };
            match auth.authorize_browser_ws_secret(secret).await {
                GateDecision::Allow(Some(ctx)) => {
                    let Some(owner) = ctx.owner_user_id.and_then(|id| u64::try_from(id).ok())
                    else {
                        let _ = socket.close(None).await;
                        return;
                    };
                    let _ = socket
                        .send(Message::Text(
                            json!({"type": "auth_ok", "ok": true, "protocolVersion": PROTOCOL_VERSION})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    owner
                }
                _ => {
                    let _ = socket
                        .send(Message::Text(
                            json!({"ok": false, "error": "bridge_auth_required"})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = socket
                        .close(Some(CloseFrame {
                            code: CloseCode::Policy,
                            reason: "bridge_auth_required".into(),
                        }))
                        .await;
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

    // Single-owner poll coordination eliminating dual concurrent `bridge.poll()`
    // Condvar ping-pong:
    // - Pure registration / heartbeat frames (empty `results` and no `batchId`)
    //   only update `template_tx` so the single background `pump` handles them.
    // - Frames carrying `results` or an explicit `batchId` hold an RAII
    //   `InboundPollGuard` which pauses `pump` until the inbound settlement
    //   finishes, then sends an explicit `ack`/`batchId`/`resultsAcked` frame
    //   and resumes `pump` cleanly.
    let (template_tx, mut template_rx) = tokio::sync::watch::channel::<Option<Value>>(None);
    let active_inbound = Arc::new(AtomicUsize::new(0));
    let pump_resume = Arc::new(Notify::new());
    let pump_bridge = Arc::clone(&bridge);
    let pump_out = out_tx.clone();
    let pump_inbound = Arc::clone(&active_inbound);
    let pump_resume_rx = Arc::clone(&pump_resume);
    let pump = crate::spawn_task(async move {
        // Wait for the first valid frame template from the extension.
        while template_rx.borrow().is_none() {
            if template_rx.changed().await.is_err() {
                return;
            }
        }
        loop {
            while pump_inbound.load(Ordering::Acquire) > 0 {
                let notified = pump_resume_rx.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if pump_inbound.load(Ordering::Acquire) == 0 {
                    break;
                }
                tokio::select! {
                    biased;
                    _ = pump_out.closed() => return,
                    _ = notified => {}
                }
            }
            if pump_out.is_closed() {
                break;
            }
            let Some(mut poll_body) = template_rx.borrow().clone() else {
                break;
            };
            if let Some(obj) = poll_body.as_object_mut() {
                obj.insert("results".into(), Value::Array(Vec::new()));
                obj.remove("batchId");
            }
            let b = Arc::clone(&pump_bridge);
            let res = crate::spawn_blocking(move || b.poll(owner, &poll_body)).await;
            match res {
                Ok(Ok(mut value)) => {
                    let has_commands = value["commands"]
                        .as_array()
                        .is_some_and(|rows| !rows.is_empty());
                    if has_commands {
                        if let Some(obj) = value.as_object_mut() {
                            obj.insert("push".into(), Value::Bool(true));
                        }
                        if pump_out
                            .send(Message::Text(value.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
                Ok(Err(PollError::Unavailable)) | Err(_) => break,
                Ok(Err(err)) => {
                    let _ = pump_out
                        .send(Message::Text(poll_error_json(err, None).to_string().into()))
                        .await;
                    break;
                }
            }
        }
    });

    while let Some(Ok(msg)) = ws_rx.next().await {
        match msg {
            Message::Text(text) => {
                let Ok(frame) = serde_json::from_str::<Value>(&text) else {
                    let _ = out_tx
                        .send(Message::Text(
                            poll_error_json(PollError::Invalid, None).to_string().into(),
                        ))
                        .await;
                    continue;
                };
                if frame["type"] == "ping" {
                    let _ = out_tx
                        .send(Message::Text(
                            json!({"type": "pong", "ok": true}).to_string().into(),
                        ))
                        .await;
                    continue;
                }
                let batch_id = frame.get("batchId").filter(|v| !v.is_null()).cloned();
                let results_count = frame
                    .get("results")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                let has_explicit_payload = results_count > 0 || batch_id.is_some();

                // Acquire the inbound pause guard BEFORE updating `template_tx`
                // so a first frame that also carries `results`/`batchId` does
                // not simultaneously launch a competing `pump` poll.
                let inbound_guard = if has_explicit_payload {
                    Some(InboundPollGuard::acquire(&active_inbound, &pump_resume))
                } else {
                    None
                };

                // Update heartbeat template for the background command-push pump.
                if frame.get("clientId").is_some() {
                    let mut clean_template = frame.clone();
                    if let Some(obj) = clean_template.as_object_mut() {
                        obj.insert("results".into(), Value::Array(Vec::new()));
                        obj.remove("batchId");
                    }
                    let _ = template_tx.send(Some(clean_template));
                }

                // Pure registration / keepalive frames with no results and no
                // `batchId` are served directly by the single `pump` loop.
                let Some(guard) = inbound_guard else {
                    continue;
                };

                let b = Arc::clone(&bridge);
                let out = out_tx.clone();
                crate::spawn_task(async move {
                    let _guard = guard;
                    let res = crate::spawn_blocking(move || b.poll(owner, &frame)).await;
                    if let Ok(Ok(mut value)) = res {
                        attach_ws_ack(&mut value, batch_id.as_ref(), results_count);
                        let _ = out.send(Message::Text(value.to_string().into())).await;
                    } else if let Ok(Err(err)) = res {
                        let _ = out
                            .send(Message::Text(
                                poll_error_json(err, batch_id.as_ref()).to_string().into(),
                            ))
                            .await;
                    }
                });
            }
            Message::Ping(payload) => {
                let _ = out_tx.send(Message::Pong(payload)).await;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    drop(template_tx);
    pump.abort();
    drop(out_tx);
    let _ = writer.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_ws_ack_stamps_batch_id_and_results_acked() {
        let mut reply = json!({"ok": true, "commands": []});
        attach_ws_ack(&mut reply, Some(&json!("batch-7")), 2);
        assert_eq!(reply["ack"], true);
        assert_eq!(reply["batchId"], "batch-7");
        assert_eq!(reply["resultsAcked"], 2);

        let err = poll_error_json(PollError::Invalid, Some(&json!("batch-8")));
        assert_eq!(err["ok"], false);
        assert_eq!(err["batchId"], "batch-8");
    }

    #[test]
    fn inbound_poll_guard_pauses_and_resumes_pump_via_raii() {
        let active = Arc::new(AtomicUsize::new(0));
        let resume = Arc::new(Notify::new());
        let g1 = InboundPollGuard::acquire(&active, &resume);
        assert_eq!(active.load(Ordering::Acquire), 1);
        let g2 = InboundPollGuard::acquire(&active, &resume);
        assert_eq!(active.load(Ordering::Acquire), 2);
        drop(g1);
        assert_eq!(active.load(Ordering::Acquire), 1);
        drop(g2);
        assert_eq!(active.load(Ordering::Acquire), 0);
    }

    #[test]
    fn origin_policy_allows_extension_and_same_host_but_blocks_foreign_sites() {
        let mut ext = HeaderMap::new();
        ext.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("chrome-extension://abcdefghijklmnop"),
        );
        assert!(origin_permitted(&ext, "127.0.0.1:15000"));

        let mut same = HeaderMap::new();
        same.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("http://127.0.0.1:15000"),
        );
        assert!(origin_permitted(&same, "127.0.0.1:15000"));

        let mut evil = HeaderMap::new();
        evil.insert(
            http::header::ORIGIN,
            HeaderValue::from_static("https://evil.example"),
        );
        assert!(!origin_permitted(&evil, "127.0.0.1:15000"));

        let absent = HeaderMap::new();
        assert!(origin_permitted(&absent, "127.0.0.1:15000"));
    }

    #[test]
    fn empty_response_sets_no_store_and_nosniff_except_switching_protocols() {
        for status in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            let resp = empty_response(status);
            assert_eq!(resp.status(), status);
            assert_eq!(
                resp.headers().get(CACHE_CONTROL),
                Some(&HeaderValue::from_static("no-store")),
                "status {status}"
            );
            assert_eq!(
                resp.headers().get(X_CONTENT_TYPE_OPTIONS),
                Some(&HeaderValue::from_static("nosniff")),
                "status {status}"
            );
        }

        let upgrade = empty_response(StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(upgrade.status(), StatusCode::SWITCHING_PROTOCOLS);
        assert_eq!(upgrade.headers().get(CACHE_CONTROL), None);
        assert_eq!(upgrade.headers().get(X_CONTENT_TYPE_OPTIONS), None);
    }
}
