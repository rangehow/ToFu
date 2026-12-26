//! Native full-duplex WebSocket transport for paired `tofu-node` devices
//! (`/api/desktop/ws`, subprotocol `tofu.desktop.v3`).
//!
//! Eliminates HTTP long-poll round-trip gaps for Skydive-style computer use,
//! continuous delta frame streaming, and remote node CDP execution while
//! reusing the exact `agents:bridge` credential gate, `poll_device` admission,
//! owner/tenant binding, and Home permission ceilings of `POST /api/desktop/poll`.

use std::collections::HashSet;
use std::net::SocketAddr;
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
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role, WebSocketConfig};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

use super::dispatch::CommandBinding;
use crate::auth::AuthContext;
use crate::routes::{now_seconds, require_owner_id, tenant_id_str, NativeRoutes};
use crate::storage_auth::{AuthGate, GateDecision};
use crate::{BoxBody, BoxError};

pub const DESKTOP_WS_PATH: &str = "/api/desktop/ws";
pub const DESKTOP_WS_SUBPROTOCOL: &str = "tofu.desktop.v3";
const MAX_DESKTOP_WS_BYTES: usize = 16 * 1024 * 1024;
const AUTH_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const COMMAND_WAIT_SLICE: Duration = Duration::from_millis(25);
const HEARTBEAT_PUSH_INTERVAL: Duration = Duration::from_secs(4);

/// Authorize a desktop WebSocket bridge secret through the canonical
/// `POST /api/desktop/poll` bridge gate, supporting both `agents:bridge`
/// credentials and the local `process_agent_token` and detecting revocation.
async fn authorize_desktop_ws_secret(auth: &AuthGate, secret: &str) -> GateDecision {
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return GateDecision::Unauthorized;
    }
    let Ok(header_val) = HeaderValue::from_str(trimmed) else {
        return GateDecision::Unauthorized;
    };
    let mut headers = HeaderMap::new();
    headers.insert("x-bridge-secret", header_val);
    let peer = SocketAddr::from(([127, 0, 0, 1], 0));
    auth.authorize(
        &headers,
        "POST",
        "/api/desktop/poll",
        None,
        peer,
        "127.0.0.1",
    )
    .await
}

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

    let pre_auth: Option<(AuthContext, String)> = if let Some(secret) = request
        .headers()
        .get("x-bridge-secret")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        match authorize_desktop_ws_secret(&auth, secret).await {
            GateDecision::Allow(Some(ctx)) => Some((ctx, secret.to_owned())),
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
        serve_desktop_ws(socket, pre_auth, auth, routes).await;
    });
    response
}

fn poll_reply_envelope(
    reply: &super::poll::DevicePollReply,
    now: f64,
    ack_seq: Option<u64>,
    results_acked: Option<usize>,
    is_push: bool,
) -> Value {
    let mut out = json!({
        "protocol_version": 3,
        "server_time": now,
        "commands": reply.commands,
    });
    if is_push {
        out["push"] = Value::Bool(true);
    } else {
        if let Some(seq) = ack_seq {
            out["ack_seq"] = json!(seq);
        }
        if let Some(count) = results_acked {
            out["results_acked"] = json!(count);
        }
    }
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

fn command_binding_for_frame(
    principal: &AuthContext,
    frame: &Map<String, Value>,
) -> Option<CommandBinding> {
    let owner = require_owner_id(Some(principal))?;
    let node_id = frame.get("agent_id").and_then(Value::as_str)?;
    if node_id.trim().is_empty() {
        return None;
    }
    let tenant = tenant_id_str(Some(principal));
    Some(CommandBinding::new(
        owner,
        &tenant,
        node_id,
        &principal.key_id,
    ))
}

async fn credential_still_valid(auth: &AuthGate, secret: &str) -> bool {
    match authorize_desktop_ws_secret(auth, secret).await {
        GateDecision::Allow(Some(_)) => true,
        // Keep connection open across transient storage blips; disconnect on
        // explicit revocation/unauthorized/forbidden decisions.
        GateDecision::Unavailable { .. } => true,
        _ => false,
    }
}

async fn serve_desktop_ws<S>(
    mut socket: WebSocketStream<S>,
    pre_auth: Option<(AuthContext, String)>,
    auth: Arc<AuthGate>,
    routes: Arc<NativeRoutes>,
) where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (principal, auth_secret) = match pre_auth {
        Some(pair) => pair,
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
            match authorize_desktop_ws_secret(&auth, secret).await {
                GateDecision::Allow(Some(ctx)) => {
                    let _ = socket
                        .send(Message::Text(
                            json!({"type": "auth_ok", "ok": true, "protocol_version": 3})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    (ctx, secret.to_owned())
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
            let is_close = matches!(msg, Message::Close(_));
            if ws_tx.send(msg).await.is_err() || is_close {
                break;
            }
        }
    });

    // Event-driven background push pump: checks pure in-memory DesktopEngine
    // pending-command/resync state instead of hammering storage at 40 Hz, and
    // invokes `poll_device` only when commands/resync are pending or on the
    // bounded keepalive interval (also re-checking token revocation).
    let (frame_tx, mut frame_rx) =
        tokio::sync::watch::channel::<Option<(Map<String, Value>, Option<CommandBinding>)>>(None);
    let (revoked_tx, mut revoked_rx) = tokio::sync::watch::channel::<bool>(false);
    let pump_routes = Arc::clone(&routes);
    let pump_auth = Arc::clone(&auth);
    let pump_secret = auth_secret.clone();
    let pump_principal = principal.clone();
    let pump_out = out_tx.clone();
    let mut pump_shutdown = routes.subscribe_shutdown();
    let pump = crate::spawn_task(async move {
        while frame_rx.borrow().is_none() {
            tokio::select! {
                biased;
                _ = pump_shutdown.changed() => {
                    if *pump_shutdown.borrow() {
                        return;
                    }
                }
                res = frame_rx.changed() => {
                    if res.is_err() {
                        return;
                    }
                }
            }
        }
        let mut last_storage_sync = tokio::time::Instant::now();
        let mut agent_set: HashSet<String> = HashSet::with_capacity(1);
        loop {
            if *pump_shutdown.borrow() {
                break;
            }
            tokio::select! {
                biased;
                _ = pump_shutdown.changed() => {
                    if *pump_shutdown.borrow() {
                        break;
                    }
                }
                res = frame_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    // Client just sent a direct frame which ran `poll_device`;
                    // reset the keepalive window so idle nodes do not double-poll.
                    last_storage_sync = tokio::time::Instant::now();
                    continue;
                }
                _ = tokio::time::sleep(COMMAND_WAIT_SLICE) => {}
            }
            let Some((agent_frame, binding_opt)) = frame_rx.borrow().clone() else {
                break;
            };
            let keepalive_due = last_storage_sync.elapsed() >= HEARTBEAT_PUSH_INTERVAL;
            let has_in_memory_work = match binding_opt {
                Some(ref binding) => {
                    agent_set.clear();
                    agent_set.insert(binding.agent_key.clone());
                    let engine = &pump_routes.desktop_commands.engine;
                    engine.pending_commands_for_agents(&binding.owner_scope, &agent_set) > 0
                        || engine
                            .agent_needs_manifest_resync(&binding.agent_key, &binding.owner_scope)
                }
                None => false,
            };
            if !has_in_memory_work && !keepalive_due {
                continue;
            }
            if !credential_still_valid(&pump_auth, &pump_secret).await {
                let _ = pump_out
                    .send(Message::Text(
                        json!({"ok": false, "error": "bridge_auth_required"})
                            .to_string()
                            .into(),
                    ))
                    .await;
                let _ = pump_out
                    .send(Message::Close(Some(CloseFrame {
                        code: CloseCode::Policy,
                        reason: "bridge credential revoked".into(),
                    })))
                    .await;
                let _ = revoked_tx.send(true);
                break;
            }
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
            last_storage_sync = tokio::time::Instant::now();
            let has_commands = reply
                .commands
                .as_array()
                .is_some_and(|rows| !rows.is_empty());
            if has_commands || reply.manifest_resync_required {
                let msg = poll_reply_envelope(&reply, now, None, None, true).to_string();
                if pump_out.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    loop {
        let next_msg = tokio::select! {
            biased;
            _ = revoked_rx.changed() => {
                if *revoked_rx.borrow() {
                    break;
                }
                continue;
            }
            msg = ws_rx.next() => msg,
        };
        let Some(Ok(msg)) = next_msg else {
            break;
        };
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
                if !credential_still_valid(&auth, &auth_secret).await {
                    let _ = out_tx
                        .send(Message::Text(
                            json!({"ok": false, "error": "bridge_auth_required"})
                                .to_string()
                                .into(),
                        ))
                        .await;
                    let _ = out_tx
                        .send(Message::Close(Some(CloseFrame {
                            code: CloseCode::Policy,
                            reason: "bridge credential revoked".into(),
                        })))
                        .await;
                    break;
                }
                let Some(agent) = payload.get("agent").and_then(Value::as_object) else {
                    continue;
                };
                let seq = payload.get("seq").and_then(Value::as_u64);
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
                let binding = command_binding_for_frame(&principal, &template);
                let _ = frame_tx.send(Some((template, binding)));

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
                        let envelope =
                            poll_reply_envelope(&reply, now, seq, Some(results.len()), false);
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
    fn desktop_ws_poll_reply_envelope_preserves_seq_ack_push_resync_and_pending_state() {
        let direct = poll_reply_envelope(
            &super::super::poll::DevicePollReply {
                manifest_resync_required: true,
                commands: json!([{"id": "c1", "type": "desktop_step"}]),
                pending_fingerprint: None,
            },
            1700000000.5,
            Some(42),
            Some(3),
            false,
        );
        assert_eq!(direct["protocol_version"], 3);
        assert_eq!(direct["manifest_resync_required"], true);
        assert_eq!(direct["commands"][0]["id"], "c1");
        assert_eq!(direct["ack_seq"], 42);
        assert_eq!(direct["results_acked"], 3);
        assert!(direct.get("push").is_none());
        assert!(direct.get("node").is_none());

        let push = poll_reply_envelope(
            &super::super::poll::DevicePollReply {
                manifest_resync_required: false,
                commands: json!([{"id": "c2", "type": "desktop_step"}]),
                pending_fingerprint: None,
            },
            1700000000.7,
            None,
            None,
            true,
        );
        assert_eq!(push["push"], true);
        assert!(push.get("ack_seq").is_none());
        assert!(push.get("results_acked").is_none());

        let pending = poll_reply_envelope(
            &super::super::poll::DevicePollReply {
                manifest_resync_required: false,
                commands: json!([]),
                pending_fingerprint: Some("ABCD-1234".into()),
            },
            1700000001.0,
            Some(1),
            Some(0),
            false,
        );
        assert_eq!(pending["node"]["state"], "pending_confirmation");
        assert_eq!(pending["node"]["fingerprint"], "ABCD-1234");
        assert_eq!(pending["ack_seq"], 1);
    }

    #[tokio::test]
    async fn desktop_ws_auth_accepts_process_agent_token_and_detects_revocation() {
        use crate::auth_mode::AuthMode;
        use crate::storage_auth::{AuthError, CredentialValidator};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct RevocableValidator {
            valid: AtomicBool,
        }
        impl CredentialValidator for RevocableValidator {
            fn validate(&self, token: &str) -> Result<Option<AuthContext>, AuthError> {
                if token == "bridge-tok-1" && self.valid.load(Ordering::SeqCst) {
                    Ok(Some(AuthContext {
                        key_id: "k-bridge".into(),
                        name: "bridge".into(),
                        scopes: ["agents:bridge".to_owned()].into_iter().collect(),
                        rate_limit_rpm: 0,
                        rate_limit_tpd: 0,
                        via_open_mode: false,
                        owner_user_id: Some(7),
                        account_user_id: String::new(),
                        tenant_id: None,
                    }))
                } else {
                    Ok(None)
                }
            }
        }

        let validator = Arc::new(RevocableValidator {
            valid: AtomicBool::new(true),
        });
        let auth = AuthGate::with_policy(validator.clone(), AuthMode::Private, false)
            .with_process_agent_token(Some("local-process-agent-secret".to_owned()));

        // Local process_agent_token must be accepted on /api/desktop/ws auth.
        match authorize_desktop_ws_secret(&auth, "local-process-agent-secret").await {
            GateDecision::Allow(Some(ctx)) => assert!(ctx.is_process_agent()),
            other => panic!("expected process agent allow, got {other:?}"),
        }

        // Valid bridge credential succeeds, then immediately fails after revocation.
        assert!(credential_still_valid(&auth, "bridge-tok-1").await);
        validator.valid.store(false, Ordering::SeqCst);
        assert!(!credential_still_valid(&auth, "bridge-tok-1").await);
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
