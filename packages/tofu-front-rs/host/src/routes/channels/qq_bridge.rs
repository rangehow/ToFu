//! Native Rust QQ 官方机器人 runtime (OAuth token, WebSocket gateway, and OpenAPI sends, C12).
//!
//! Uses routed egress (`egress.rs`) for `getAppAccessToken`, `/gateway`,
//! WebSocket gateway (`op: 10` HELLO, `op: 2` Identify, `op: 6` Resume,
//! `op: 1` Heartbeat, `op: 0` Dispatch), and outbound passive/active replies
//! (`POST /v2/{users|groups}/{peer}/messages` with `qq_passive_allowed` and
//! `qq_msg_seq`).

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Mutex};
use tokio_tungstenite::tungstenite::Message;

use tofu_channels_router::channels::contracts::channels_contract;
use tofu_channels_router::channels::{model, platforms, render};

use crate::routes::{now_seconds, NativeRoutes};

use super::egress::{connect_websocket, http_request as egress_http_request, EgressError};
use super::inbound_delivery::{
    account_binding, ingest_bot_batch, read_vault_secret, set_account_status_if_matches,
    InboundMessage, SendOutcome,
};
use super::store_get_with;

const MAX_RESPONSE_BYTES: usize = 1 << 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);
const FATAL_CLOSE_CODES: &[u16] = &[4914, 4915];
const RESET_SESSION_CLOSE_CODES: &[u16] = &[4006, 4007];

#[derive(Clone, Debug)]
pub struct QQEndpoints {
    pub token_url: String,
    pub api_base: String,
}

impl Default for QQEndpoints {
    fn default() -> Self {
        let cfg = &channels_contract()["x-qq"];
        Self {
            token_url: cfg["tokenUrl"]
                .as_str()
                .unwrap_or("https://bots.qq.com/app/getAppAccessToken")
                .to_owned(),
            api_base: cfg["apiBase"]
                .as_str()
                .unwrap_or("https://api.sgroup.qq.com")
                .trim_end_matches('/')
                .to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QQProbeError {
    AuthFailed(String),
    Unavailable(String),
}

fn token_refresh_lead_s() -> f64 {
    channels_contract()["x-qq"]["tokenRefreshLeadS"]
        .as_f64()
        .unwrap_or(60.0)
}

fn gateway_intents() -> u64 {
    channels_contract()["x-qq"]["intents"]
        .as_u64()
        .unwrap_or(33_554_432)
}

fn send_error_map() -> HashMap<i64, String> {
    let mut map = HashMap::new();
    if let Some(obj) = channels_contract()["x-qq"]["sendErrors"].as_object() {
        for (kind, codes) in obj {
            if let Some(arr) = codes.as_array() {
                for code in arr.iter().filter_map(Value::as_i64) {
                    map.insert(code, kind.clone());
                }
            }
        }
    }
    map
}

/// Live-probe QQ `POST <tokenUrl>` to verify AppID + AppSecret before saving (C12/C14).
pub async fn probe_credentials(
    app_id: &str,
    secret: &str,
    config_dir: Option<&Path>,
    endpoints: Option<&QQEndpoints>,
) -> Result<(String, f64), QQProbeError> {
    let default_ep = QQEndpoints::default();
    let ep = endpoints.unwrap_or(&default_ep);
    let body = serde_json::to_vec(&json!({
        "appId": app_id,
        "clientSecret": secret,
    }))
    .map_err(|e| QQProbeError::Unavailable(e.to_string()))?;
    let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    let response = egress_http_request(
        "POST",
        &ep.token_url,
        &headers,
        Some(&body),
        HTTP_TIMEOUT,
        MAX_RESPONSE_BYTES,
        config_dir,
    )
    .await
    .map_err(|err| {
        QQProbeError::Unavailable(format!("QQ token request failed: {}", err.detail()))
    })?;

    let parsed: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let token = parsed
        .get("access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if matches!(response.status, 400 | 401 | 403) || (response.status == 200 && token.is_empty()) {
        return Err(QQProbeError::AuthFailed(
            "QQ refused the AppID or AppSecret".to_owned(),
        ));
    }
    if response.status != 200 {
        return Err(QQProbeError::Unavailable(format!(
            "QQ token endpoint answered HTTP {}",
            response.status
        )));
    }
    let expires_in = parsed
        .get("expires_in")
        .and_then(|v| {
            v.as_f64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<f64>().ok()))
        })
        .unwrap_or(7200.0);
    Ok((token, expires_in))
}

#[derive(Default)]
struct CachedToken {
    token: Option<String>,
    expires_at_s: f64,
}

/// Per-session QQ OAuth access-token cache (renews only inside `tokenRefreshLeadS`).
#[derive(Clone, Default)]
pub struct QQTokenCache {
    inner: Arc<Mutex<CachedToken>>,
}

impl QQTokenCache {
    pub async fn get_token(
        &self,
        app_id: &str,
        secret: &str,
        config_dir: Option<&Path>,
        endpoints: Option<&QQEndpoints>,
    ) -> Result<String, QQProbeError> {
        let mut guard = self.inner.lock().await;
        let now = now_seconds();
        if let Some(ref tok) = guard.token {
            if now < guard.expires_at_s - token_refresh_lead_s() {
                return Ok(tok.clone());
            }
        }
        let (tok, expires_in) = probe_credentials(app_id, secret, config_dir, endpoints).await?;
        guard.token = Some(tok.clone());
        guard.expires_at_s = now + expires_in;
        Ok(tok)
    }

    pub async fn forget(&self) {
        let mut guard = self.inner.lock().await;
        guard.token = None;
        guard.expires_at_s = 0.0;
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

/// Run one QQ WebSocket gateway session (with automatic in-session Resume on
/// `op: 7` reconnects) until stopped, auth-refused, or permanently closed.
pub async fn run_session(
    routes: Arc<NativeRoutes>,
    owner: i64,
    token_cache: QQTokenCache,
    mut stop_rx: oneshot::Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    endpoints_override: Option<QQEndpoints>,
    heartbeat_override: Option<Duration>,
) {
    let account_key = format!("u{owner}/account/qq");
    let account = match store_get_with(&routes.store, &account_key).await {
        Ok((Some(acc), _)) if account_ready_for_session(&acc) => acc,
        _ => return,
    };
    let binding = account_binding(&account);
    let app_id = account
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

    let endpoints = endpoints_override
        .or_else(|| routes.qq_endpoints_override())
        .unwrap_or_default();
    let config_dir = routes.config_dir();

    set_account_status_if_matches(
        &routes.store,
        &account_key,
        Some(&binding),
        "connecting",
        "",
        false,
    )
    .await;

    let mut session_id: Option<String> = None;
    let mut seq: Option<i64> = None;

    loop {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        let token = tokio::select! {
            biased;
            _ = &mut stop_rx => return,
            res = token_cache.get_token(&app_id, &secret, Some(&config_dir), Some(&endpoints)) => res,
        };
        let token = match token {
            Ok(t) => t,
            Err(QQProbeError::AuthFailed(detail)) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "needs_login",
                    &detail,
                    false,
                )
                .await;
                return;
            }
            Err(QQProbeError::Unavailable(detail)) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &detail,
                    false,
                )
                .await;
                return;
            }
        };

        let gw_url = format!("{}/gateway", endpoints.api_base.trim_end_matches('/'));
        let mut active_token = token;
        let mut gw_resp = None;
        for attempt in 0..2 {
            let gw_headers = vec![("Authorization".to_owned(), format!("QQBot {active_token}"))];
            let res = tokio::select! {
                biased;
                _ = &mut stop_rx => return,
                res = egress_http_request(
                    "GET",
                    &gw_url,
                    &gw_headers,
                    None,
                    HTTP_TIMEOUT,
                    MAX_RESPONSE_BYTES,
                    Some(&config_dir),
                ) => res,
            };
            match res {
                Ok(r) if matches!(r.status, 401 | 403) && attempt == 0 => {
                    // Transparent single OAuth token refresh on stale cached token rejection.
                    token_cache.forget().await;
                    let refreshed = tokio::select! {
                        biased;
                        _ = &mut stop_rx => return,
                        t = token_cache.get_token(&app_id, &secret, Some(&config_dir), Some(&endpoints)) => t,
                    };
                    match refreshed {
                        Ok(fresh) => {
                            active_token = fresh;
                            continue;
                        }
                        Err(QQProbeError::AuthFailed(detail)) => {
                            set_account_status_if_matches(
                                &routes.store,
                                &account_key,
                                Some(&binding),
                                "needs_login",
                                &detail,
                                false,
                            )
                            .await;
                            return;
                        }
                        Err(QQProbeError::Unavailable(detail)) => {
                            set_account_status_if_matches(
                                &routes.store,
                                &account_key,
                                Some(&binding),
                                "disconnected",
                                &detail,
                                false,
                            )
                            .await;
                            return;
                        }
                    }
                }
                Ok(r) => {
                    gw_resp = Some(r);
                    break;
                }
                Err(err) => {
                    set_account_status_if_matches(
                        &routes.store,
                        &account_key,
                        Some(&binding),
                        "disconnected",
                        &format!("QQ gateway lookup failed: {}", err.detail()),
                        false,
                    )
                    .await;
                    return;
                }
            }
        }
        let token = active_token;
        let Some(gw_resp) = gw_resp else {
            return;
        };
        if matches!(gw_resp.status, 401 | 403) {
            token_cache.forget().await;
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "needs_login",
                "QQ refused the bot token",
                false,
            )
            .await;
            return;
        }
        let gw_body: Value = serde_json::from_slice(&gw_resp.body).unwrap_or(Value::Null);
        let Some(ws_url) = gw_body
            .get("url")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                &format!("QQ gateway lookup answered HTTP {}", gw_resp.status),
                false,
            )
            .await;
            return;
        };

        let ws = tokio::select! {
            biased;
            _ = &mut stop_rx => return,
            res = connect_websocket(&ws_url, Some(&config_dir), &[]) => res,
        };
        let mut ws = match ws {
            Ok(w) => w,
            Err(err) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!("QQ gateway connect failed: {}", err.detail()),
                    false,
                )
                .await;
                return;
            }
        };

        // Read op: 10 HELLO frame.
        let hello_msg = tokio::select! {
            biased;
            _ = &mut stop_rx => {
                let _ = ws.close(None).await;
                return;
            }
            next = ws.next() => next,
        };
        let hello_ms = match hello_msg {
            Some(Ok(Message::Text(raw))) => serde_json::from_str::<Value>(&raw)
                .ok()
                .and_then(|v| v.pointer("/d/heartbeat_interval").and_then(Value::as_u64))
                .unwrap_or(30_000),
            _ => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    "QQ gateway closed before HELLO",
                    false,
                )
                .await;
                return;
            }
        };

        // Send Identify (op: 2) or Resume (op: 6).
        let auth_frame = if let Some(ref sid) = session_id {
            json!({
                "op": 6,
                "d": {
                    "token": format!("QQBot {token}"),
                    "session_id": sid,
                    "seq": seq,
                }
            })
        } else {
            json!({
                "op": 2,
                "d": {
                    "token": format!("QQBot {token}"),
                    "intents": gateway_intents(),
                    "shard": [0, 1],
                    "properties": {},
                }
            })
        };
        if ws
            .send(Message::Text(auth_frame.to_string().into()))
            .await
            .is_err()
        {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                "QQ gateway identify failed",
                false,
            )
            .await;
            return;
        }

        let hb_dur =
            heartbeat_override.unwrap_or_else(|| Duration::from_millis(hello_ms.max(1000)));
        let mut heartbeat = tokio::time::interval(hb_dur);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;

        let mut ready = false;
        let mut awaiting_heartbeat_ack = false;
        let mut should_reconnect = false;
        let mut terminal_reported = false;

        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => {
                    let _ = ws.close(None).await;
                    return;
                }
                incoming = ws.next() => {
                    let Some(frame_res) = incoming else {
                        should_reconnect = ready;
                        break;
                    };
                    let msg = match frame_res {
                        Ok(m) => m,
                        Err(_) => {
                            should_reconnect = ready;
                            break;
                        }
                    };
                    match msg {
                        Message::Text(raw) => {
                            let Ok(frame) = serde_json::from_str::<Value>(&raw) else {
                                continue;
                            };
                            if let Some(s) = frame.get("s").and_then(Value::as_i64) {
                                seq = Some(s);
                            }
                            let op = frame.get("op").and_then(Value::as_i64).unwrap_or(-1);
                            match op {
                                0 => {
                                    // Live dispatch proves socket liveness.
                                    awaiting_heartbeat_ack = false;
                                    let event_name = frame.get("t").and_then(Value::as_str).unwrap_or("");
                                    let data = frame.get("d").unwrap_or(&Value::Null);
                                    if event_name == "READY" {
                                        session_id = data
                                            .get("session_id")
                                            .and_then(Value::as_str)
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_owned);
                                        ready = true;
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
                                    } else if event_name == "RESUMED" {
                                        ready = true;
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
                                    } else if data.is_object() {
                                        let normalized = platforms::qq_normalize(event_name, data);
                                        if let Some(inbound) = InboundMessage::from_qq_normalized(&normalized) {
                                            let _ = ingest_bot_batch(
                                                &routes,
                                                owner,
                                                "qq",
                                                &[inbound],
                                                Some(Arc::clone(&stop_flag)),
                                            )
                                            .await;
                                        }
                                    }
                                }
                                7 => {
                                    // Gateway requested reconnect (keep session_id + seq for Resume).
                                    should_reconnect = ready;
                                    break;
                                }
                                9 => {
                                    // Invalid session: reset resume state unless `d: true` indicates resumable.
                                    let resumable = frame
                                        .get("d")
                                        .and_then(Value::as_bool)
                                        .unwrap_or(false);
                                    if !resumable {
                                        session_id = None;
                                        seq = None;
                                    }
                                    should_reconnect = ready;
                                    break;
                                }
                                11 => {
                                    // Heartbeat ACK (`op: 11`).
                                    awaiting_heartbeat_ack = false;
                                }
                                _ => {}
                            }
                        }
                        Message::Ping(data) => {
                            awaiting_heartbeat_ack = false;
                            let _ = ws.send(Message::Pong(data)).await;
                        }
                        Message::Pong(_) => {
                            awaiting_heartbeat_ack = false;
                        }
                        Message::Close(close_frame) => {
                            let code = close_frame.as_ref().map(|c| u16::from(c.code));
                            if let Some(c) = code {
                                if FATAL_CLOSE_CODES.contains(&c) {
                                    set_account_status_if_matches(
                                        &routes.store,
                                        &account_key,
                                        Some(&binding),
                                        "needs_login",
                                        &format!("QQ closed the gateway ({c}): the bot is offline or banned"),
                                        false,
                                    )
                                    .await;
                                    terminal_reported = true;
                                    break;
                                }
                                if RESET_SESSION_CLOSE_CODES.contains(&c) {
                                    session_id = None;
                                    seq = None;
                                }
                            }
                            should_reconnect = ready;
                            break;
                        }
                        _ => {}
                    }
                }
                _ = heartbeat.tick() => {
                    if awaiting_heartbeat_ack {
                        // Missed `op: 11` Heartbeat ACK across a full gateway interval: zombie socket.
                        let _ = ws.close(None).await;
                        should_reconnect = ready;
                        break;
                    }
                    let hb = json!({"op": 1, "d": seq});
                    awaiting_heartbeat_ack = true;
                    if ws.send(Message::Text(hb.to_string().into())).await.is_err() {
                        should_reconnect = ready;
                        break;
                    }
                }
            }
        }

        if terminal_reported || stop_flag.load(Ordering::Acquire) {
            return;
        }
        if !should_reconnect {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                "The platform closed the connection; reconnecting at the next tick",
                false,
            )
            .await;
            return;
        }
    }
}

/// Send one QQ outbox message via `POST /v2/{users|groups}/{peer}/messages`,
/// preferring passive reply within QQ's documented window/count (`qq_passive_allowed`
/// + `qq_msg_seq`) and falling back cleanly to active message on `passiveExpired`.
pub async fn send_outbox_text(
    routes: &NativeRoutes,
    owner: i64,
    account: &Map<String, Value>,
    token_cache: &QQTokenCache,
    thread_key: &str,
    kind: &str,
    peer: &str,
    text: &str,
    item_id: &str,
    endpoints_override: Option<&QQEndpoints>,
) -> SendOutcome {
    let app_id = account.get("appId").and_then(Value::as_str).unwrap_or("");
    let cred_name = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if app_id.is_empty() || cred_name.is_empty() {
        return SendOutcome::AuthFailed {
            detail: "QQ AppID or AppSecret is missing".to_owned(),
        };
    }
    let Some(secret) = read_vault_secret(routes, cred_name).await else {
        return SendOutcome::AuthFailed {
            detail: format!("The credential vault entry {cred_name} is missing"),
        };
    };
    let default_ep = routes.qq_endpoints_override().unwrap_or_default();
    let ep = endpoints_override.unwrap_or(&default_ep);
    let config_dir = routes.config_dir();

    let token = match token_cache
        .get_token(app_id, &secret, Some(&config_dir), Some(ep))
        .await
    {
        Ok(t) => t,
        Err(QQProbeError::AuthFailed(detail)) => return SendOutcome::AuthFailed { detail },
        Err(QQProbeError::Unavailable(detail)) => {
            return SendOutcome::Deferred {
                code: "not_connected".to_owned(),
                retry_after_ms: None,
                detail,
            };
        }
    };

    let mut reply_ctx = store_get_with(&routes.store, &format!("u{owner}/thread/{thread_key}"))
        .await
        .ok()
        .and_then(|(t, _)| t)
        .and_then(|t| t.get("botReply").cloned())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));

    let path = if kind == "uid" {
        format!("/v2/users/{peer}/messages")
    } else {
        format!("/v2/groups/{peer}/messages")
    };
    let url = format!("{}{path}", ep.api_base.trim_end_matches('/'));
    // Render cleanly into plain-structured format so QQ never exposes raw `**` / `###` syntax.
    let formatted_text =
        render::format_outbox_text_for_channel(text, "qq", model::disclosure_label());
    let mut passive = platforms::qq_passive_allowed(kind, &reply_ctx, now_seconds());
    let mut body = json!({"content": formatted_text, "msg_type": 0});
    if passive {
        body["msg_id"] = reply_ctx["msgId"].clone();
        body["msg_seq"] = json!(platforms::qq_msg_seq(item_id));
    }

    let errors = send_error_map();
    let post_with_token = |payload: &Value, tok: &str| {
        let url = url.clone();
        let headers = vec![
            ("Authorization".to_owned(), format!("QQBot {tok}")),
            ("Content-Type".to_owned(), "application/json".to_owned()),
        ];
        let bytes = serde_json::to_vec(payload).unwrap_or_default();
        let cfg = config_dir.clone();
        async move {
            egress_http_request(
                "POST",
                &url,
                &headers,
                Some(&bytes),
                HTTP_TIMEOUT,
                MAX_RESPONSE_BYTES,
                Some(&cfg),
            )
            .await
        }
    };

    let mut active_token = token;
    let mut resp = match post_with_token(&body, &active_token).await {
        Ok(r) if r.status == 401 => {
            // Transparent single OAuth token refresh on stale cached token rejection.
            token_cache.forget().await;
            match token_cache
                .get_token(app_id, &secret, Some(&config_dir), Some(ep))
                .await
            {
                Ok(fresh) => {
                    active_token = fresh;
                    match post_with_token(&body, &active_token).await {
                        Ok(r2) => r2,
                        Err(EgressError::ConnectFailed(detail)) => {
                            return SendOutcome::Deferred {
                                code: "not_connected".to_owned(),
                                retry_after_ms: None,
                                detail,
                            };
                        }
                        Err(err) => {
                            return SendOutcome::Unknown {
                                detail: err.detail().to_owned(),
                            };
                        }
                    }
                }
                Err(QQProbeError::AuthFailed(detail)) => return SendOutcome::AuthFailed { detail },
                Err(QQProbeError::Unavailable(detail)) => {
                    return SendOutcome::Deferred {
                        code: "not_connected".to_owned(),
                        retry_after_ms: None,
                        detail,
                    };
                }
            }
        }
        Ok(r) => r,
        Err(EgressError::ConnectFailed(detail)) => {
            return SendOutcome::Deferred {
                code: "not_connected".to_owned(),
                retry_after_ms: None,
                detail,
            };
        }
        Err(err) => {
            return SendOutcome::Unknown {
                detail: err.detail().to_owned(),
            };
        }
    };
    let mut answer: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    let mut code_kind = answer
        .get("code")
        .and_then(Value::as_i64)
        .and_then(|c| errors.get(&c).cloned());

    if passive && code_kind.as_deref() == Some("passiveExpired") {
        let max_replies = channels_contract()["x-qq"]["passiveReply"][kind]["replies"]
            .as_i64()
            .unwrap_or(4);
        if let Some(obj) = reply_ctx.as_object_mut() {
            obj.insert("used".to_owned(), json!(max_replies));
        }
        passive = false;
        let active_body = json!({"content": formatted_text, "msg_type": 0});
        resp = match post_with_token(&active_body, &active_token).await {
            Ok(r) => r,
            Err(EgressError::ConnectFailed(detail)) => {
                return SendOutcome::Deferred {
                    code: "not_connected".to_owned(),
                    retry_after_ms: None,
                    detail,
                };
            }
            Err(err) => {
                return SendOutcome::Unknown {
                    detail: err.detail().to_owned(),
                };
            }
        };
        answer = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        code_kind = answer
            .get("code")
            .and_then(Value::as_i64)
            .and_then(|c| errors.get(&c).cloned());
    }

    let answer_code = answer.get("code").and_then(Value::as_i64).unwrap_or(0);
    if matches!(resp.status, 200..=202) && answer_code == 0 {
        let updated_reply = if passive {
            let mut next = reply_ctx.as_object().cloned().unwrap_or_default();
            let prev = next.get("used").and_then(Value::as_i64).unwrap_or(0);
            next.insert("used".to_owned(), json!(prev + 1));
            Some(Value::Object(next))
        } else if reply_ctx.get("used").is_some() {
            Some(reply_ctx)
        } else {
            None
        };
        let external_id = answer
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return SendOutcome::Sent {
            external_id,
            updated_reply,
        };
    }

    if code_kind.as_deref() == Some("duplicate") {
        return SendOutcome::Sent {
            external_id: String::new(),
            updated_reply: None,
        };
    }
    if resp.status == 401 {
        token_cache.forget().await;
        return SendOutcome::AuthFailed {
            detail: "QQ rejected the bot token".to_owned(),
        };
    }
    let msg_text = answer.get("message").and_then(Value::as_str).unwrap_or("");
    let detail = format!("{answer_code} {msg_text}").trim().to_owned();
    match code_kind.as_deref() {
        Some("rateLimited") => SendOutcome::Deferred {
            code: "rate_limited".to_owned(),
            retry_after_ms: None,
            detail,
        },
        Some("invalidInput") => SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail,
        },
        Some("forbidden") => SendOutcome::Failed {
            code: "forbidden".to_owned(),
            detail,
        },
        _ => SendOutcome::Unknown {
            detail: format!("HTTP {} {detail}", resp.status).trim().to_owned(),
        },
    }
}
