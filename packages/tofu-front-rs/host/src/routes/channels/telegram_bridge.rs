//! First-class native Rust Telegram Bot API channel runtime.
//!
//! - Credential live-probe via `GET /bot{token}/getMe` (automatically populates
//!   the bot's `@username` as `appId`).
//! - Resilient `getUpdates` long-poll with C1 cursor ordering (persisting
//!   `offset = max(update_id) + 1` ONLY after `ingest_bot_batch` commits).
//! - Outbound `POST /bot{token}/sendMessage` with `parse_mode: "HTML"` rendered
//!   by `render::format_outbox_text_for_channel(..., "telegram", ...)`, graceful
//!   plain-text fallback on 400 parse errors, and truthful 429 `retry_after`
//!   deferral & 401 `needs_login` classification.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use tofu_channels_router::channels::contracts::channels_contract;
use tofu_channels_router::channels::{model, platforms, render};

use crate::routes::{NativeRoutes, RouteStore};

use super::bridge_common;
use super::egress::{http_request as egress_http_request, EgressError};
use super::inbound_delivery::{
    account_binding, ingest_bot_batch, read_vault_secret, set_account_status_if_matches,
    InboundMessage, SendOutcome,
};
use super::{store_get_with, store_put_with};

const MAX_RESPONSE_BYTES: usize = 1 << 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug)]
pub struct TelegramEndpoints {
    pub api_base: String,
}

impl Default for TelegramEndpoints {
    fn default() -> Self {
        let base = channels_contract()["x-telegram"]["apiBase"]
            .as_str()
            .unwrap_or("https://api.telegram.org")
            .trim_end_matches('/')
            .to_owned();
        Self { api_base: base }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TelegramProbeError {
    AuthFailed(String),
    Unavailable(String),
}

fn long_poll_secs() -> u64 {
    channels_contract()["x-telegram"]["longPollS"]
        .as_u64()
        .unwrap_or(30)
}

fn scrub_bot_token(detail: &str, token: &str) -> String {
    if token.is_empty() {
        detail.to_owned()
    } else {
        detail.replace(token, "[redacted]")
    }
}

/// Live-probe Telegram `GET /bot{token}/getMe` and return the bot's handle (`@username` or numeric id).
pub async fn probe_credentials(
    token: &str,
    config_dir: Option<&Path>,
    endpoints: Option<&TelegramEndpoints>,
) -> Result<String, TelegramProbeError> {
    let default_ep = TelegramEndpoints::default();
    let ep = endpoints.unwrap_or(&default_ep);
    let url = format!("{}/bot{token}/getMe", ep.api_base);
    let resp = egress_http_request(
        "GET",
        &url,
        &[],
        None,
        HTTP_TIMEOUT,
        MAX_RESPONSE_BYTES,
        config_dir,
    )
    .await
    .map_err(|err| {
        TelegramProbeError::Unavailable(format!(
            "Telegram getMe failed: {}",
            scrub_bot_token(err.detail(), token)
        ))
    })?;

    if !matches!(resp.status, 200 | 401 | 404) {
        return Err(TelegramProbeError::Unavailable(format!(
            "Telegram getMe answered HTTP {}",
            resp.status
        )));
    }
    let parsed = bridge_common::parse_upstream_json(&resp.body, resp.status, "Telegram getMe")
        .map_err(|err| match err {
            bridge_common::BridgeProbeError::AuthFailed(m) => {
                TelegramProbeError::AuthFailed(scrub_bot_token(&m, token))
            }
            bridge_common::BridgeProbeError::Unavailable(m) => {
                TelegramProbeError::Unavailable(scrub_bot_token(&m, token))
            }
        })?;
    let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if matches!(resp.status, 401 | 404) || (resp.status == 200 && !ok) {
        let desc = parsed
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("Telegram refused the bot token");
        return Err(TelegramProbeError::AuthFailed(scrub_bot_token(desc, token)));
    }
    let username = parsed
        .pointer("/result/username")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(|u| format!("@{u}"))
        .or_else(|| {
            parsed
                .pointer("/result/id")
                .and_then(Value::as_i64)
                .map(|id| id.to_string())
        })
        .unwrap_or_else(|| "telegram-bot".to_owned());
    Ok(username)
}

pub fn account_ready_for_session(account: &Map<String, Value>) -> bool {
    bridge_common::account_ready_for_session(account, false)
}

/// Run one Telegram `getUpdates` long-poll session until stopped, auth-refused, or disconnected.
pub async fn run_session(
    routes: Arc<NativeRoutes>,
    owner: i64,
    mut stop_rx: oneshot::Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    endpoints_override: Option<TelegramEndpoints>,
) {
    let account_key = format!("u{owner}/account/telegram");
    let account = match store_get_with(&routes.store, &account_key).await {
        Ok((Some(acc), _)) if account_ready_for_session(&acc) => acc,
        _ => return,
    };
    let binding = account_binding(&account);
    let cred_name = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let Some(token) = read_vault_secret(&routes, &cred_name).await else {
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

    let ep = endpoints_override.unwrap_or_default();
    let config_dir = routes.config_dir();
    let mut offset: i64 = account
        .get("cursor")
        .and_then(|v| {
            v.as_i64()
                .or_else(|| v.as_str().and_then(|s| s.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let poll_s = long_poll_secs();
    let mut connected = false;

    loop {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        let url = format!("{}/bot{token}/getUpdates", ep.api_base);
        let mut req_body = json!({
            "timeout": poll_s,
            "allowed_updates": ["message", "edited_message"],
        });
        if offset > 0 {
            req_body["offset"] = json!(offset);
        }
        let Ok(encoded) = serde_json::to_vec(&req_body) else {
            return;
        };
        let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
        let timeout = Duration::from_secs(poll_s.saturating_add(10));

        let reply = tokio::select! {
            biased;
            _ = &mut stop_rx => return,
            res = egress_http_request(
                "POST",
                &url,
                &headers,
                Some(&encoded),
                timeout,
                MAX_RESPONSE_BYTES,
                Some(&config_dir),
            ) => res,
        };
        if stop_flag.load(Ordering::Acquire) {
            return;
        }

        let resp = match reply {
            Ok(r) => r,
            Err(EgressError::ReadTimeout(_)) => continue,
            Err(err) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!(
                        "Telegram getUpdates failed: {}",
                        scrub_bot_token(err.detail(), &token)
                    ),
                    false,
                )
                .await;
                return;
            }
        };

        if matches!(resp.status, 401 | 404) {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "needs_login",
                "Telegram refused the bot token; update it in Settings",
                false,
            )
            .await;
            return;
        }
        if resp.status == 409 {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "kicked",
                "Another Telegram consumer (webhook or getUpdates) is active for this bot token",
                false,
            )
            .await;
            return;
        }
        if resp.status != 200 {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                &format!("Telegram getUpdates answered HTTP {}", resp.status),
                false,
            )
            .await;
            return;
        }

        let parsed: Value = crate::routes::parse_upstream_json_lossy(&resp.body, "telegram_bridge");
        if parsed.get("ok").and_then(Value::as_bool) != Some(true) {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                parsed
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("Telegram getUpdates returned ok=false"),
                false,
            )
            .await;
            return;
        }

        if !connected {
            connected = true;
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
        }

        let updates = parsed
            .get("result")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut max_update_id = offset.saturating_sub(1);
        let mut batch = Vec::with_capacity(updates.len());
        for upd in &updates {
            if let Some(uid) = upd.get("update_id").and_then(Value::as_i64) {
                if uid > max_update_id {
                    max_update_id = uid;
                }
            }
            let normalized = platforms::telegram_normalize_update(upd);
            if let Some(inbound) = InboundMessage::from_bot_normalized("telegram", &normalized) {
                batch.push(inbound);
            }
        }

        if !batch.is_empty() {
            if let Err(err) = ingest_bot_batch(
                &routes,
                owner,
                "telegram",
                &batch,
                Some(Arc::clone(&stop_flag)),
            )
            .await
            {
                // Do not advance offset on ingest failure so replay recovers (C1).
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!("Telegram inbound ingest failed: {err}"),
                    false,
                )
                .await;
                return;
            }
        }

        let next_offset = max_update_id.saturating_add(1);
        if !updates.is_empty() && next_offset > offset {
            if !persist_cursor(&routes.store, &account_key, &binding, next_offset).await {
                return;
            }
            offset = next_offset;
        }
    }
}

/// Send one Telegram outbox message formatted as Telegram HTML (`parse_mode: "HTML"`),
/// falling back cleanly to plain-structured text if Telegram rejects HTML entities.
pub async fn send_outbox_text(
    routes: &NativeRoutes,
    account: &Map<String, Value>,
    peer: &str,
    text: &str,
    endpoints_override: Option<&TelegramEndpoints>,
) -> SendOutcome {
    let cred_name = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if cred_name.is_empty() {
        return SendOutcome::AuthFailed {
            detail: "Telegram bot token is missing".to_owned(),
        };
    }
    let Some(token) = read_vault_secret(routes, cred_name).await else {
        return SendOutcome::AuthFailed {
            detail: format!("The credential vault entry {cred_name} is missing"),
        };
    };

    let default_ep = TelegramEndpoints::default();
    let ep = endpoints_override.unwrap_or(&default_ep);
    let url = format!("{}/bot{token}/sendMessage", ep.api_base);
    let config_dir = routes.config_dir();

    let html_text =
        render::format_outbox_text_for_channel(text, "telegram", model::disclosure_label());
    let plain_fallback =
        render::format_outbox_text_for_channel(text, "wechat", model::disclosure_label());

    let mut use_html = true;
    loop {
        let mut payload = json!({
            "chat_id": peer,
            "text": if use_html { &html_text } else { &plain_fallback },
            "disable_web_page_preview": true,
        });
        if use_html {
            payload["parse_mode"] = json!("HTML");
        }
        let Ok(bytes) = serde_json::to_vec(&payload) else {
            return SendOutcome::Failed {
                code: "invalid_input".to_owned(),
                detail: "Failed encoding Telegram sendMessage payload".to_owned(),
            };
        };
        let headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
        let resp = match egress_http_request(
            "POST",
            &url,
            &headers,
            Some(&bytes),
            HTTP_TIMEOUT,
            MAX_RESPONSE_BYTES,
            Some(&config_dir),
        )
        .await
        {
            Ok(r) => r,
            Err(EgressError::ConnectFailed(detail)) => {
                return SendOutcome::Deferred {
                    code: "not_connected".to_owned(),
                    retry_after_ms: None,
                    detail: scrub_bot_token(&detail, &token),
                };
            }
            Err(err) => {
                return SendOutcome::Unknown {
                    detail: scrub_bot_token(err.detail(), &token),
                };
            }
        };

        let parsed: Value = crate::routes::parse_upstream_json_lossy(&resp.body, "telegram_bridge");
        let ok = parsed.get("ok").and_then(Value::as_bool).unwrap_or(false);
        if resp.status == 200 && ok {
            let ext = parsed
                .pointer("/result/message_id")
                .and_then(|v| {
                    v.as_i64()
                        .map(|n| n.to_string())
                        .or_else(|| v.as_str().map(str::to_owned))
                })
                .unwrap_or_default();
            return SendOutcome::Sent {
                external_id: ext,
                updated_reply: None,
            };
        }

        let desc = parsed
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("");
        if use_html
            && resp.status == 400
            && desc.to_ascii_lowercase().contains("can't parse entities")
        {
            use_html = false;
            continue;
        }

        let (kind_code, detail) = platforms::telegram_classify_api_error(resp.status, desc);
        return match kind_code {
            "auth_failed" => SendOutcome::AuthFailed { detail },
            "rate_limited" => {
                let retry_s = parsed
                    .pointer("/parameters/retry_after")
                    .and_then(Value::as_i64)
                    .unwrap_or(1);
                SendOutcome::Deferred {
                    code: "rate_limited".to_owned(),
                    retry_after_ms: Some(retry_s.saturating_mul(1000).max(1000)),
                    detail,
                }
            }
            "forbidden" => SendOutcome::Failed {
                code: "forbidden".to_owned(),
                detail,
            },
            "invalid_input" => SendOutcome::Failed {
                code: "invalid_input".to_owned(),
                detail,
            },
            _ => SendOutcome::Unknown { detail },
        };
    }
}

async fn persist_cursor(
    store: &RouteStore,
    account_key: &str,
    expected_binding: &Value,
    offset: i64,
) -> bool {
    for _ in 0..4 {
        let (current, version) = match store_get_with(store, account_key).await {
            Ok((Some(current), version)) => (current, version),
            _ => return false,
        };
        if !account_ready_for_session(&current) || &account_binding(&current) != expected_binding {
            return false;
        }
        let mut next = current;
        next.insert("cursor".to_owned(), json!(offset.to_string()));
        match store_put_with(store, account_key, next, version).await {
            Ok(_) => return true,
            Err(error) if error.code == "database_conflict" => continue,
            Err(_) => return false,
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::channels::egress::tests::{setup_test_routes, TestChannelStore};
    use crate::routes::fernet::vault_set_entry;

    #[tokio::test]
    async fn failing_telegram_requests_never_persist_or_return_bot_token() {
        let token = "123456789:TG_SECRET_TOKEN_XYZ";
        let store = TestChannelStore::new();
        let (_dir, routes) = setup_test_routes(Arc::clone(&store));
        vault_set_entry(&routes.config_dir(), "tg_secret", token, None)
            .ok()
            .expect("vault_set_entry failed");

        let account = json!({
            "channel": "telegram",
            "enabled": true,
            "appId": "@secret_bot",
            "credential": { "name": "tg_secret", "managed": true },
            "status": { "state": "connecting", "detail": "" },
        });
        store.seed("u1/account/telegram", account.clone());
        let account_map = account.as_object().cloned().unwrap();

        let closed = tokio::net::TcpSocket::new_v4().unwrap();
        closed.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let closed_port = closed.local_addr().unwrap().port();
        let endpoints = TelegramEndpoints {
            api_base: format!("http://127.0.0.1:{closed_port}"),
        };

        // 1. Failing probe_credentials
        let probe_err = probe_credentials(token, Some(&routes.config_dir()), Some(&endpoints))
            .await
            .unwrap_err();
        let TelegramProbeError::Unavailable(probe_detail) = probe_err else {
            panic!("expected Unavailable probe error");
        };
        assert!(
            !probe_detail.contains(token),
            "probe_credentials leaked token: {probe_detail}"
        );

        // 2. Failing getUpdates inside run_session must not persist token in durable account status
        let (_stop_tx, stop_rx) = oneshot::channel();
        let stop_flag = Arc::new(AtomicBool::new(false));
        tokio::time::timeout(
            Duration::from_secs(5),
            run_session(
                Arc::clone(&routes),
                1,
                stop_rx,
                stop_flag,
                Some(endpoints.clone()),
            ),
        )
        .await
        .expect("telegram run_session timed out");
        let saved = store.get("u1/account/telegram").unwrap();
        assert_eq!(saved["status"]["state"], "disconnected");
        let saved_detail = saved["status"]["detail"].as_str().unwrap_or("");
        assert!(
            !saved_detail.contains(token),
            "telegram getUpdates status leaked token: {saved_detail}"
        );

        // 3. Failing sendMessage (both connect failure and malformed api_base)
        for bad_base in [
            format!("http://127.0.0.1:{closed_port}"),
            "ftp://user:PROXYPASS@bad.example".to_owned(),
            "http://user:PROXYPASS@bad.example:99999".to_owned(),
        ] {
            let ep = TelegramEndpoints { api_base: bad_base };
            let outcome =
                send_outbox_text(&routes, &account_map, "55501", "hello", Some(&ep)).await;
            let detail = match outcome {
                SendOutcome::Deferred { detail, .. }
                | SendOutcome::Unknown { detail }
                | SendOutcome::Failed { detail, .. }
                | SendOutcome::AuthFailed { detail } => detail,
                SendOutcome::Sent { .. } => panic!("expected send failure"),
            };
            assert!(
                !detail.contains(token) && !detail.contains("PROXYPASS"),
                "telegram sendMessage leaked secret: {detail}"
            );
        }
    }
}
