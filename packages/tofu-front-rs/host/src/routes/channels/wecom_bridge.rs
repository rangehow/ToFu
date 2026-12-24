//! Native Rust 企业微信 (WeCom) 智能机器人 WebSocket long-connection runtime (C12).
//!
//! Connects to `wss://openws.work.weixin.qq.com` via routed egress (`egress.rs`),
//! subscribes with `aibot_subscribe`, maintains `ping` heartbeats every
//! `heartbeatIntervalS` (30s), normalizes `aibot_msg_callback` via
//! `platforms::wecom_normalize`, transitions `disconnected_event` to `kicked`,
//! and sends markdown outbox replies over `aibot_send_msg` awaiting matching
//! `req_id` acks classified by `platforms::wecom_classify_send_frame`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

use tofu_channels_router::channels::contracts::channels_contract;
use tofu_channels_router::channels::{model, platforms, render};

use crate::routes::{random_hex, NativeRoutes};

use super::egress::{connect_websocket, ws_close_bounded, ws_send_bounded};
use super::inbound_delivery::{
    account_binding, ingest_bot_batch, read_vault_secret, set_account_status_if_matches,
    InboundMessage, SendOutcome,
};
use super::store_get_with;

/// Shortest documented rate-limit window for WeCom (`sendsPerChatPerMinute`, C12/P4).
const WECOM_RATE_LIMIT_RETRY_MS: i64 = 60_000;

pub(crate) struct OutboundCmd {
    kind: String,
    peer: String,
    text: String,
    marker: String,
    reply_tx: oneshot::Sender<SendOutcome>,
}

/// Active handle to a running WeCom WebSocket session for outbox sending.
#[derive(Clone)]
pub struct WeComHandle {
    tx: mpsc::UnboundedSender<OutboundCmd>,
    subscribed: Arc<AtomicBool>,
}

impl WeComHandle {
    pub fn is_connected(&self) -> bool {
        self.subscribed.load(Ordering::Acquire) && !self.tx.is_closed()
    }

    pub async fn send_markdown(&self, kind: &str, peer: &str, text: &str) -> SendOutcome {
        self.send_markdown_with_marker(kind, peer, text, "").await
    }

    pub async fn send_markdown_with_marker(
        &self,
        kind: &str,
        peer: &str,
        text: &str,
        marker: &str,
    ) -> SendOutcome {
        if !self.is_connected() {
            return SendOutcome::Deferred {
                code: "not_connected".to_owned(),
                retry_after_ms: None,
                detail: "The 企业微信 connection is not up".to_owned(),
            };
        }
        let formatted =
            render::format_outbox_text_for_channel(text, "wecom", model::disclosure_label());
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .tx
            .send(OutboundCmd {
                kind: kind.to_owned(),
                peer: peer.to_owned(),
                text: formatted,
                marker: marker.to_owned(),
                reply_tx,
            })
            .is_err()
        {
            return SendOutcome::Deferred {
                code: "not_connected".to_owned(),
                retry_after_ms: None,
                detail: "The 企业微信 connection closed before sending".to_owned(),
            };
        }
        match reply_rx.await {
            Ok(outcome) => outcome,
            Err(_) => SendOutcome::Unknown {
                detail: "The 企业微信 connection ended before answering".to_owned(),
            },
        }
    }
}

pub fn configured_ws_url() -> String {
    channels_contract()["x-wecom"]["wsUrl"]
        .as_str()
        .unwrap_or("wss://openws.work.weixin.qq.com")
        .to_owned()
}

pub fn configured_heartbeat_secs() -> u64 {
    channels_contract()["x-wecom"]["heartbeatIntervalS"]
        .as_u64()
        .unwrap_or(30)
}

pub fn max_markdown_bytes() -> usize {
    channels_contract()["x-wecom"]["markdownBytes"]
        .as_u64()
        .unwrap_or(20_480) as usize
}

fn new_req_id() -> String {
    random_hex(16).unwrap_or_else(|_| format!("wc-{}", crate::routes::now_millis()))
}

fn sweep_closed_pending_answers(
    pending_answers: &mut HashMap<String, oneshot::Sender<SendOutcome>>,
) {
    pending_answers.retain(|_, tx| !tx.is_closed());
}

fn classify_frame_to_outcome(frame: Option<&Value>) -> SendOutcome {
    let classified = platforms::wecom_classify_send_frame(frame);
    if classified.get("ok").and_then(Value::as_bool) == Some(true) {
        return SendOutcome::Sent {
            external_id: classified
                .get("externalId")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned(),
            updated_reply: None,
        };
    }
    let code = classified
        .pointer("/error/code")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let detail = classified
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("企业微信 send failed")
        .to_owned();
    match code {
        "auth_failed" => SendOutcome::AuthFailed { detail },
        "rate_limited" => SendOutcome::Deferred {
            code: "rate_limited".to_owned(),
            retry_after_ms: Some(WECOM_RATE_LIMIT_RETRY_MS),
            detail,
        },
        "invalid_input" => SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail,
        },
        _ => SendOutcome::Unknown { detail },
    }
}

pub fn account_ready_for_session(account: &Map<String, Value>) -> bool {
    let enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_app_id = account
        .get("appId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    let has_cred = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    enabled && has_app_id && has_cred
}

/// Create a paired `(WeComHandle, outbound_rx)` so the supervisor can register
/// the handle immediately and hand `outbound_rx` to [`run_session`].
pub(crate) fn create_handle_channel() -> (WeComHandle, mpsc::UnboundedReceiver<OutboundCmd>) {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = WeComHandle {
        tx,
        subscribed: Arc::new(AtomicBool::new(false)),
    };
    (handle, rx)
}

/// Run one WeCom WebSocket session until stopped, kicked, auth-refused, or closed.
pub(crate) async fn run_session(
    routes: Arc<NativeRoutes>,
    owner: i64,
    handle: WeComHandle,
    mut outbound_rx: mpsc::UnboundedReceiver<OutboundCmd>,
    mut stop_rx: oneshot::Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    ws_url_override: Option<String>,
    heartbeat_override: Option<Duration>,
) {
    let account_key = format!("u{owner}/account/wecom");
    let account = match store_get_with(&routes.store, &account_key).await {
        Ok((Some(acc), _)) if account_ready_for_session(&acc) => acc,
        _ => return,
    };
    let binding = account_binding(&account);
    let bot_id = account
        .get("appId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let cred_name = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let Some(secret) = read_vault_secret(&routes, &cred_name).await else {
        set_account_status_if_matches(
            &routes.store,
            &account_key,
            Some(&binding),
            "needs_login",
            &format!("The credential vault entry {cred_name} is missing"),
            false,
        )
        .await;
        return;
    };

    set_account_status_if_matches(
        &routes.store,
        &account_key,
        Some(&binding),
        "connecting",
        "",
        false,
    )
    .await;

    let ws_url = ws_url_override.unwrap_or_else(configured_ws_url);
    let config_dir = routes.config_dir();
    let ws = tokio::select! {
        biased;
        _ = &mut stop_rx => return,
        res = connect_websocket(&ws_url, Some(&config_dir), &[]) => res,
    };
    let mut ws = match ws {
        Ok(ws) => ws,
        Err(err) => {
            if !stop_flag.load(Ordering::Acquire) {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!("企业微信 connect failed: {}", err.detail()),
                    false,
                )
                .await;
            }
            return;
        }
    };

    if stop_flag.load(Ordering::Acquire) {
        ws_close_bounded(&mut ws).await;
        return;
    }

    let subscribe_id = new_req_id();
    let sub_frame = json!({
        "cmd": "aibot_subscribe",
        "headers": {"req_id": subscribe_id},
        "body": {"bot_id": bot_id, "secret": secret},
    });
    if let Err(err) = ws_send_bounded(&mut ws, Message::Text(sub_frame.to_string().into())).await {
        set_account_status_if_matches(
            &routes.store,
            &account_key,
            Some(&binding),
            "disconnected",
            &format!("企业微信 subscribe send failed: {err}"),
            false,
        )
        .await;
        return;
    }

    let hb_dur =
        heartbeat_override.unwrap_or_else(|| Duration::from_secs(configured_heartbeat_secs()));
    let mut heartbeat = tokio::time::interval(hb_dur);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Skip immediate first tick so first ping (or subscribe timeout) fires after hb_dur.
    heartbeat.tick().await;

    let mut pending_answers: HashMap<String, oneshot::Sender<SendOutcome>> = HashMap::new();
    let mut pending_ping_id: Option<String> = None;
    let mut disconnect_reason =
        "The platform closed the connection; reconnecting at the next tick".to_owned();
    let mut terminal_reported = false;

    loop {
        let is_subscribed = handle.subscribed.load(Ordering::Acquire);
        tokio::select! {
            biased;
            _ = &mut stop_rx => {
                ws_close_bounded(&mut ws).await;
                terminal_reported = true;
                break;
            }
            incoming = ws.next() => {
                let Some(frame_res) = incoming else {
                    break;
                };
                let msg = match frame_res {
                    Ok(m) => m,
                    Err(_) => break,
                };
                match msg {
                    Message::Text(raw) => {
                        let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                            continue;
                        };
                        // Any live server frame proves the WebSocket transport is alive.
                        pending_ping_id = None;
                        let cmd = frame.get("cmd").and_then(Value::as_str).unwrap_or("");
                        let req_id = frame
                            .pointer("/headers/req_id")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if cmd.is_empty() || cmd == "pong" {
                            if req_id == subscribe_id {
                                let errcode = frame.get("errcode").and_then(Value::as_i64).unwrap_or(-1);
                                if errcode != 0 {
                                    let errmsg = frame.get("errmsg").and_then(Value::as_str).unwrap_or("");
                                    let detail = format!(
                                        "企业微信 refused the BotID or Secret ({errcode} {errmsg})"
                                    )
                                    .trim()
                                    .to_owned();
                                    set_account_status_if_matches(
                                        &routes.store,
                                        &account_key,
                                        Some(&binding),
                                        "needs_login",
                                        &detail,
                                        false,
                                    )
                                    .await;
                                    terminal_reported = true;
                                    break;
                                }
                                handle.subscribed.store(true, Ordering::Release);
                                heartbeat.reset();
                                set_account_status_if_matches(
                                    &routes.store,
                                    &account_key,
                                    Some(&binding),
                                    "connected",
                                    "",
                                    true,
                                )
                                .await;
                                routes.channel_outbox_wake().notify_one();
                            } else {
                                sweep_closed_pending_answers(&mut pending_answers);
                                if let Some(tx) = pending_answers.remove(req_id) {
                                    let _ = tx.send(classify_frame_to_outcome(Some(&frame)));
                                }
                            }
                        } else if cmd == "aibot_msg_callback" {
                            let body = frame.get("body").unwrap_or(&Value::Null);
                            let normalized = platforms::wecom_normalize(body);
                            if let Some(inbound) = InboundMessage::from_wecom_normalized(&normalized) {
                                if let Err(err) = ingest_bot_batch(
                                    &routes,
                                    owner,
                                    "wecom",
                                    &[inbound],
                                    Some(Arc::clone(&stop_flag)),
                                )
                                .await
                                {
                                    disconnect_reason =
                                        format!("企业微信 inbound ingest failed: {err}");
                                    eprintln!("[wecom_bridge] owner={owner} {disconnect_reason}");
                                    ws_close_bounded(&mut ws).await;
                                    break;
                                }
                            }
                        } else if cmd == "aibot_event_callback"
                            && frame
                                .pointer("/body/event/eventtype")
                                .and_then(Value::as_str)
                                == Some("disconnected_event")
                        {
                            set_account_status_if_matches(
                                &routes.store,
                                &account_key,
                                Some(&binding),
                                "kicked",
                                "Another connection of this 企业微信 bot took over; enable the account again to take it back",
                                false,
                            )
                            .await;
                            terminal_reported = true;
                            break;
                        }
                    }
                    Message::Ping(data) => {
                        pending_ping_id = None;
                        if ws_send_bounded(&mut ws, Message::Pong(data)).await.is_err() {
                            break;
                        }
                    }
                    Message::Pong(_) => {
                        pending_ping_id = None;
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            maybe_cmd = outbound_rx.recv(), if is_subscribed => {
                let Some(cmd) = maybe_cmd else {
                    break;
                };
                sweep_closed_pending_answers(&mut pending_answers);
                if cmd.reply_tx.is_closed() {
                    continue;
                }
                let req_id = if !cmd.marker.is_empty() && !pending_answers.contains_key(&cmd.marker) {
                    cmd.marker.clone()
                } else {
                    new_req_id()
                };
                let chat_type = if cmd.kind == "uid" { 1 } else { 2 };
                let frame = json!({
                    "cmd": "aibot_send_msg",
                    "headers": {"req_id": req_id},
                    "body": {
                        "chatid": cmd.peer,
                        "chat_type": chat_type,
                        "msgtype": "markdown",
                        "markdown": {"content": cmd.text},
                    }
                });
                pending_answers.insert(req_id.clone(), cmd.reply_tx);
                if let Err(err) = ws_send_bounded(&mut ws, Message::Text(frame.to_string().into())).await {
                    if let Some(tx) = pending_answers.remove(&req_id) {
                        let outcome = match err {
                            tokio_tungstenite::tungstenite::Error::ConnectionClosed
                            | tokio_tungstenite::tungstenite::Error::AlreadyClosed => {
                                SendOutcome::Deferred {
                                    code: "not_connected".to_owned(),
                                    retry_after_ms: None,
                                    detail: format!("WebSocket closed before write: {err}"),
                                }
                            }
                            other => SendOutcome::Unknown {
                                detail: format!("WebSocket send failed: {other}"),
                            },
                        };
                        let _ = tx.send(outcome);
                    }
                    break;
                }
            }
            _ = heartbeat.tick() => {
                sweep_closed_pending_answers(&mut pending_answers);
                if !is_subscribed {
                    // Subscribe handshake timed out within one platform heartbeat window.
                    disconnect_reason = "企业微信 subscribe handshake timed out; reconnecting".to_owned();
                    ws_close_bounded(&mut ws).await;
                    break;
                }
                if pending_ping_id.is_some() {
                    // Previous ping was never acknowledged within `heartbeatIntervalS`: zombie socket.
                    disconnect_reason = "企业微信 heartbeat ping timed out; reconnecting".to_owned();
                    ws_close_bounded(&mut ws).await;
                    break;
                }
                let ping_id = new_req_id();
                let ping = json!({"cmd": "ping", "headers": {"req_id": ping_id}});
                pending_ping_id = Some(ping_id);
                if ws_send_bounded(&mut ws, Message::Text(ping.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
    }

    handle.subscribed.store(false, Ordering::Release);
    for (_, tx) in pending_answers.drain() {
        let _ = tx.send(classify_frame_to_outcome(None));
    }
    if !terminal_reported && !stop_flag.load(Ordering::Acquire) {
        set_account_status_if_matches(
            &routes.store,
            &account_key,
            Some(&binding),
            "disconnected",
            &disconnect_reason,
            false,
        )
        .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::channels::egress::tests::{
        setup_test_routes, wait_status_until, TestChannelStore,
    };
    use crate::routes::fernet::vault_set_entry;
    use futures_util::SinkExt;
    use tokio::net::TcpListener;

    fn seed_wecom_account(store: &TestChannelStore, routes: &NativeRoutes) {
        vault_set_entry(&routes.config_dir(), "wc_sec", "wc-secret-val", None)
            .ok()
            .expect("vault_set_entry failed");
        store.seed(
            "u1/account/wecom",
            json!({
                "channel": "wecom",
                "enabled": true,
                "appId": "aib-1",
                "credential": { "name": "wc_sec", "managed": true },
                "status": { "state": "disconnected", "detail": "" },
            }),
        );
    }

    #[tokio::test]
    async fn pending_answers_sweeps_closed_receivers_and_allows_marker_reuse() {
        let store = TestChannelStore::new();
        let (_dir, routes) = setup_test_routes(Arc::clone(&store));
        seed_wecom_account(&store, &routes);

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();
        let (seen_tx, mut seen_rx) = mpsc::unbounded_channel::<String>();

        let ws_task = crate::spawn_task(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let sub_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let sub: Value = serde_json::from_str(&sub_raw).unwrap();
            let sub_id = sub["headers"]["req_id"].as_str().unwrap();
            ws.send(Message::Text(
                json!({"headers": {"req_id": sub_id}, "errcode": 0, "errmsg": "ok"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();

            let mut send_count = 0usize;
            while let Some(Ok(Message::Text(raw))) = ws.next().await {
                let frame: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
                let cmd = frame["cmd"].as_str().unwrap_or("");
                let rid = frame
                    .pointer("/headers/req_id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                if cmd == "ping" {
                    let _ = ws
                        .send(Message::Text(
                            json!({"cmd": "pong", "headers": {"req_id": rid}, "errcode": 0})
                                .to_string()
                                .into(),
                        ))
                        .await;
                } else if cmd == "aibot_send_msg" {
                    send_count += 1;
                    let _ = seen_tx.send(rid.clone());
                    // Leave the first send unacked so the caller can drop its receiver;
                    // ack subsequent sends immediately.
                    if send_count >= 2 {
                        let _ = ws
                            .send(Message::Text(
                                json!({"headers": {"req_id": rid}, "errcode": 0, "errmsg": "ok"})
                                    .to_string()
                                    .into(),
                            ))
                            .await;
                    }
                }
            }
        });

        let (handle, outbound_rx) = create_handle_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let session = crate::spawn_task(run_session(
            Arc::clone(&routes),
            1,
            handle.clone(),
            outbound_rx,
            stop_rx,
            Arc::clone(&stop_flag),
            Some(format!("ws://127.0.0.1:{ws_port}")),
            Some(Duration::from_millis(50)),
        ));

        wait_status_until(&store.changed, Duration::from_secs(5), || {
            handle.is_connected()
        })
        .await;

        // 1. Send with marker "idem-1"; while live, a concurrent send with the same marker
        //    must pick a fresh req_id instead of colliding with the active waiter.
        let handle_first = handle.clone();
        let first_task = crate::spawn_task(async move {
            handle_first
                .send_markdown_with_marker("uid", "alice", "first", "idem-1")
                .await
        });
        let first_req_id = tokio::time::timeout(Duration::from_secs(5), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_req_id, "idem-1");

        let live_dup = tokio::time::timeout(
            Duration::from_secs(5),
            handle.send_markdown_with_marker("uid", "alice", "concurrent", "idem-1"),
        )
        .await
        .expect("concurrent wecom send timed out");
        assert!(matches!(live_dup, SendOutcome::Sent { .. }));
        let live_dup_req_id = tokio::time::timeout(Duration::from_secs(5), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_ne!(
            live_dup_req_id, "idem-1",
            "live pending_answers entry must not be clobbered"
        );

        // Cancel/drop the awaiting first future before any ack arrives.
        first_task.abort();
        let _ = first_task.await;

        // 2. Retry with the same marker "idem-1": closed receiver must be swept so marker is reused.
        let outcome = tokio::time::timeout(
            Duration::from_secs(5),
            handle.send_markdown_with_marker("uid", "alice", "second", "idem-1"),
        )
        .await
        .expect("second wecom send timed out");
        assert!(matches!(outcome, SendOutcome::Sent { .. }));
        let second_req_id = tokio::time::timeout(Duration::from_secs(5), seen_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            second_req_id, "idem-1",
            "expected cmd.marker reuse after prior receiver dropped"
        );

        stop_flag.store(true, Ordering::Release);
        let _ = stop_tx.send(());
        let _ = tokio::time::timeout(Duration::from_secs(5), session).await;
        ws_task.abort();
    }

    #[tokio::test]
    async fn inbound_ingest_error_surfaces_disconnected_instead_of_silent_drop() {
        let store = TestChannelStore::new();
        let (_dir, routes) = setup_test_routes(Arc::clone(&store));
        seed_wecom_account(&store, &routes);
        store.set_fail_get_contains(Some("/thread/"));

        let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_port = ws_listener.local_addr().unwrap().port();
        let ws_task = crate::spawn_task(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let sub_raw = ws.next().await.unwrap().unwrap().into_text().unwrap();
            let sub: Value = serde_json::from_str(&sub_raw).unwrap();
            let sub_id = sub["headers"]["req_id"].as_str().unwrap();
            ws.send(Message::Text(
                json!({"headers": {"req_id": sub_id}, "errcode": 0, "errmsg": "ok"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            ws.send(Message::Text(
                json!({
                    "cmd": "aibot_msg_callback",
                    "body": {
                        "msgid": "wc-fail-1",
                        "chattype": "single",
                        "from": { "userid": "alice" },
                        "msgtype": "text",
                        "text": { "content": "hello" }
                    }
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let _ = ws.next().await;
        });

        let (handle, outbound_rx) = create_handle_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let session = crate::spawn_task(run_session(
            Arc::clone(&routes),
            1,
            handle.clone(),
            outbound_rx,
            stop_rx,
            Arc::clone(&stop_flag),
            Some(format!("ws://127.0.0.1:{ws_port}")),
            Some(Duration::from_secs(30)),
        ));

        wait_status_until(&store.changed, Duration::from_secs(5), || {
            store.get("u1/account/wecom").is_some_and(|v| {
                v["status"]["state"] == "disconnected"
                    && v["status"]["detail"]
                        .as_str()
                        .unwrap_or("")
                        .contains("simulated thread read failure")
            })
        })
        .await;
        tokio::time::timeout(Duration::from_secs(5), session)
            .await
            .expect("wecom_bridge did not exit after ingest error")
            .unwrap();
        drop(stop_tx);
        assert!(!handle.is_connected());
        ws_task.abort();
    }

    #[test]
    fn sweep_closed_pending_answers_drops_only_closed_entries() {
        let mut pending = HashMap::new();
        let (closed_tx, closed_rx) = oneshot::channel();
        let (open_tx, _open_rx) = oneshot::channel();
        drop(closed_rx);
        pending.insert("closed".to_owned(), closed_tx);
        pending.insert("open".to_owned(), open_tx);
        sweep_closed_pending_answers(&mut pending);
        assert!(!pending.contains_key("closed"));
        assert!(pending.contains_key("open"));
    }
}
