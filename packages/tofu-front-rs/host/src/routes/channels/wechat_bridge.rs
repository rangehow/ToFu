//! Resident 微信 ClawBot message bridge.
//!
//! The QR login only binds the account. This worker is the session that makes
//! the account useful: it long-polls iLink `getupdates`, keeps each chat's
//! reply context, admits the bound owner's command-chat message as a human
//! Turn in the Global Router conversation, waits for that Turn's final answer
//! and sends it back through `sendmessage` with the chat's `context_token`.
//!
//! Scope is deliberately the owner's command chat. Other chats are recorded on
//! their thread (title, latest reply context, last event time) so a later
//! review/routing owner can use them, but they never inherit the owner's
//! authority. The account's durable `cursor` is written only after a batch has
//! been handled, so a restart resumes at the last acknowledged update.
//!
//! Entry point: [`start`]. Dependencies: the stored bot token (vault), the
//! shared outbound HTTP client, channel account/thread records, and the
//! canonical Turn admission wrapper in `conversations_ext`.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::Notify;

use crate::routes::http_client::request_bytes;
use crate::routes::{now_millis, sha256_hex, NativeRoutes, RouteStore};

use super::wechat::{channel_version, configured_base, long_poll_secs, post_headers};
use super::{store_get_with, store_put_with};

const MAX_RESPONSE_BYTES: usize = 1 << 20;
const BRIDGE_RETRY: Duration = Duration::from_secs(1);
const TURN_POLL: Duration = Duration::from_millis(500);

/// Start the owner's resident bridge. One task per process; it waits for the
/// account to become enabled and then keeps its iLink session alive.
pub fn start(routes: Arc<NativeRoutes>, owner: u64) {
    tokio::spawn(async move {
        let owner = match i64::try_from(owner) {
            Ok(owner) if owner > 0 => owner,
            _ => return,
        };
        run(routes, owner).await;
    });
}

async fn run(routes: Arc<NativeRoutes>, owner: i64) {
    let wake = routes.wechat_bridge_wake();
    loop {
        let account_key = format!("u{owner}/account/wechat");
        let account = match store_get_with(&routes.store, &account_key).await {
            Ok((Some(account), _)) => account,
            _ => {
                wait(&wake).await;
                continue;
            }
        };
        if !account_enabled(&account) || account_credential(&account).is_none() {
            wait(&wake).await;
            continue;
        }
        let token = match read_token(&routes, &account).await {
            Some(token) => token,
            None => {
                set_status(
                    &routes.store,
                    &account_key,
                    "needs_login",
                    "The 微信 bot token is missing; scan a new login code in Settings",
                )
                .await;
                wait(&wake).await;
                continue;
            }
        };
        let outcome = poll(&routes, owner, &account_key, &account, &token).await;
        match outcome {
            PollOutcome::Stopped => {}
            PollOutcome::NeedsLogin(detail) => {
                set_status(&routes.store, &account_key, "needs_login", &detail).await;
                wait(&wake).await;
            }
            PollOutcome::Transient => {
                tokio::select! {
                    _ = wake.notified() => {}
                    _ = tokio::time::sleep(BRIDGE_RETRY) => {}
                }
            }
        }
    }
}

async fn wait(wake: &Notify) {
    wake.notified().await;
}

enum PollOutcome {
    Stopped,
    NeedsLogin(String),
    Transient,
}

fn account_enabled(account: &Map<String, Value>) -> bool {
    account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && account.get("login").map(Value::is_null).unwrap_or(true)
}

fn account_credential(account: &Map<String, Value>) -> Option<String> {
    account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|credential| credential.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

async fn read_token(routes: &NativeRoutes, account: &Map<String, Value>) -> Option<String> {
    let name = account_credential(account)?;
    let config_dir = routes.config_dir();
    tokio::task::spawn_blocking(move || crate::routes::fernet::vault_get_entry(&config_dir, &name))
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
        .filter(|token| !token.is_empty())
}

async fn poll(
    routes: &NativeRoutes,
    owner: i64,
    account_key: &str,
    account: &Map<String, Value>,
    token: &str,
) -> PollOutcome {
    let base = configured_base();
    let mut cursor = account
        .get("cursor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    loop {
        let current = match store_get_with(&routes.store, account_key).await {
            Ok((Some(current), _)) if account_enabled(&current) => current,
            Ok(_) => return PollOutcome::Stopped,
            Err(_) => return PollOutcome::Transient,
        };
        let reply = match get_updates(&base, token, &cursor).await {
            Ok(reply) => reply,
            Err(_) => return PollOutcome::Transient,
        };
        if matches!(reply.status, 401 | 403) {
            return PollOutcome::NeedsLogin(
                "微信 refused the bot token; scan a new login code in Settings".to_owned(),
            );
        }
        if reply.status != 200 {
            return PollOutcome::Transient;
        }
        let body = reply.body;
        let ret = body
            .get("ret")
            .or_else(|| body.get("errcode"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if ret == -14 {
            return PollOutcome::NeedsLogin(
                "微信 ended the bot session; scan a new login code in Settings".to_owned(),
            );
        }
        if ret != 0 {
            return PollOutcome::Transient;
        }
        if current
            .get("status")
            .and_then(|status| status.get("state"))
            .and_then(Value::as_str)
            != Some("connected")
        {
            set_status(&routes.store, account_key, "connected", "").await;
        }
        let messages = body
            .get("msgs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let next_cursor = body
            .get("get_updates_buf")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        for message in &messages {
            if !handle_message(routes, owner, &current, token, message).await {
                return PollOutcome::Stopped;
            }
        }
        if !next_cursor.is_empty() && next_cursor != cursor {
            if !persist_cursor(&routes.store, account_key, &next_cursor).await {
                return PollOutcome::Stopped;
            }
            cursor = next_cursor;
        }
    }
}

struct Reply {
    status: u16,
    body: Value,
}

async fn get_updates(base: &str, token: &str, cursor: &str) -> Result<Reply, String> {
    let url = format!("{}/ilink/bot/getupdates", base.trim_end_matches('/'));
    let body = json!({
        "get_updates_buf": cursor,
        "base_info": {
            "channel_version": channel_version(),
            "bot_agent": "Tofu/1.0",
        }
    });
    let encoded = serde_json::to_vec(&body).map_err(|error| error.to_string())?;
    let response = request_bytes(
        "POST",
        &url,
        &post_headers(token),
        Some(encoded),
        long_poll_secs(),
        false,
        MAX_RESPONSE_BYTES,
    )
    .await
    .map_err(|error| error.detail)?;
    Ok(Reply {
        status: response.status,
        body: serde_json::from_slice(&response.body).unwrap_or(Value::Null),
    })
}

/// Handle one provider message. Returns false when the account was disabled
/// or replaced while the message was being processed.
async fn handle_message(
    routes: &NativeRoutes,
    owner: i64,
    account: &Map<String, Value>,
    token: &str,
    message: &Value,
) -> bool {
    let normalized =
        tofu_channels_router::channels::platforms::wechat_normalize_inbound(message, &Value::Null);
    if normalized.is_null() {
        return true;
    }
    let sender = normalized["sender"].as_str().unwrap_or("");
    let peer = normalized["peer"].as_str().unwrap_or("");
    let kind = normalized["kind"].as_str().unwrap_or("uid");
    let text = normalized["text"].as_str().unwrap_or("");
    let message_id = normalized["message_id"].as_str().unwrap_or("");
    let reply = normalized["reply"].clone();
    if sender.is_empty() || peer.is_empty() {
        return true;
    }
    let Ok(encoded) = tofu_channels_router::channels::model::bot_encode(peer) else {
        return true;
    };
    let thread = format!("wechat:{kind}:{encoded}");
    let command_chat = account
        .get("commandChat")
        .and_then(Value::as_str)
        .unwrap_or("");
    remember_thread(
        routes,
        owner,
        &thread,
        &reply,
        message,
        thread == command_chat,
    )
    .await;
    let owner_uid = account
        .get("identity")
        .and_then(Value::as_object)
        .and_then(|identity| identity.get("uid"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if kind != "uid" || thread != command_chat || sender != owner_uid || text.trim().is_empty() {
        return true;
    }
    let Some(router) = crate::routes::router::global_router_conversation_id(routes, owner).await
    else {
        return true;
    };
    let command_id = format!(
        "wechat-{}",
        sha256_hex(format!("{owner}\n{thread}\n{message_id}").as_bytes())
    );
    let submitted = match crate::routes::conversations_ext::submit_channel_text(
        routes,
        owner,
        &router,
        text,
        &command_id,
    )
    .await
    {
        Ok(value) => value,
        Err(_) => {
            let context = reply
                .get("contextToken")
                .and_then(Value::as_str)
                .unwrap_or("");
            if !context.is_empty() {
                let client_id = format!(
                    "tofu-{}",
                    sha256_hex(format!("{owner}\n{thread}\n{message_id}\nbusy").as_bytes(),)
                );
                let _ = send_text(
                    &configured_base(),
                    token,
                    peer,
                    context,
                    "总负责人暂时无法接收这条消息，请稍后重试。",
                    &client_id,
                )
                .await;
            }
            return true;
        }
    };
    let Some(turn_id) = submitted
        .pointer("/attempt/turnId")
        .and_then(Value::as_str)
        .or_else(|| submitted.pointer("/turn/turnId").and_then(Value::as_str))
    else {
        return true;
    };
    let context = reply
        .get("contextToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !context.is_empty() {
        let ack_id = format!(
            "tofu-{}",
            sha256_hex(format!("{owner}\n{thread}\n{message_id}\nack").as_bytes())
        );
        let _ = send_text(
            &configured_base(),
            token,
            peer,
            context,
            "收到，总负责人正在处理。",
            &ack_id,
        )
        .await;
    }
    let Some((status, content)) = wait_for_turn(routes, owner, &router, turn_id).await else {
        return true;
    };
    let answer = if content.trim().is_empty() {
        if matches!(status.as_str(), "completed" | "truncated") {
            "（总负责人没有返回文本，请到 Tofu 查看详情。）".to_owned()
        } else {
            "总负责人处理失败，请重新发送或到 Tofu 查看详情。".to_owned()
        }
    } else {
        content
    };
    let context = reply
        .get("contextToken")
        .and_then(Value::as_str)
        .unwrap_or("");
    if context.is_empty() {
        return true;
    }
    let client_id = format!(
        "tofu-{}",
        sha256_hex(format!("{owner}\n{thread}\n{message_id}\nreply").as_bytes())
    );
    let _ = send_text(
        &configured_base(),
        token,
        peer,
        context,
        &answer,
        &client_id,
    )
    .await;
    true
}

async fn remember_thread(
    routes: &NativeRoutes,
    owner: i64,
    thread: &str,
    reply: &Value,
    message: &Value,
    command_chat: bool,
) {
    let key = format!("u{owner}/thread/{thread}");
    let sent_at_ms = message
        .get("create_time_ms")
        .and_then(Value::as_i64)
        .unwrap_or_else(now_millis);
    for _ in 0..4 {
        let (current, version) = match store_get_with(&routes.store, &key).await {
            Ok(pair) => pair,
            Err(_) => return,
        };
        let mut record = current.clone().unwrap_or_else(|| {
            tofu_channels_router::channels::runtime::dispatch(
                "channels.store.default_thread",
                &json!({"key": thread, "kind": thread.split(':').nth(1).unwrap_or("uid")}),
            )
            .ok()
            .and_then(|value| value.get("thread").and_then(Value::as_object).cloned())
            .unwrap_or_default()
        });
        record.insert("key".to_owned(), json!(thread));
        if record
            .get("title")
            .and_then(Value::as_str)
            .filter(|title| !title.is_empty())
            .is_none()
        {
            record.insert("title".to_owned(), json!("微信"));
        }
        if reply.is_object() && !reply.as_object().is_some_and(Map::is_empty) {
            record.insert("botReply".to_owned(), reply.clone());
        }
        record.insert(
            "lastEventAtMs".to_owned(),
            json!(record
                .get("lastEventAtMs")
                .and_then(Value::as_i64)
                .unwrap_or_default()
                .max(sent_at_ms)),
        );
        match store_put_with(&routes.store, &key, record, version).await {
            Ok(_) => break,
            Err(error) if error.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
    if command_chat {
        if let Some(context) = reply.get("contextToken").and_then(Value::as_str) {
            let value = json!({
                "contextToken": context,
                "to": message
                    .get("from_user_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            });
            let config_dir = routes.config_dir();
            let name = format!("channel.u{owner}.wechat.reply");
            let note = format!("微信 command-chat reply context (Tofu owner {owner})");
            let encoded = serde_json::to_string(&value).unwrap_or_default();
            let _ = tokio::task::spawn_blocking(move || {
                let _ = crate::routes::fernet::vault_set_entry(
                    &config_dir,
                    &name,
                    &encoded,
                    Some(&note),
                );
            })
            .await;
        }
    }
}

async fn wait_for_turn(
    routes: &NativeRoutes,
    owner: i64,
    conversation: &str,
    turn_id: &str,
) -> Option<(String, String)> {
    loop {
        let payload = json!({
            "conversation_id": conversation,
            "turn_id": turn_id,
            "user_id": owner,
        });
        let value = routes
            .store
            .query("turn.get", payload.as_object().cloned().unwrap_or_default())
            .await
            .ok()?;
        let turn = value.get("turn").unwrap_or(&value);
        let status = turn.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "completed" | "failed" | "interrupted" | "truncated") {
            return Some((
                status.to_owned(),
                turn.pointer("/projection/content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ));
        }
        tokio::time::sleep(TURN_POLL).await;
    }
}

async fn send_text(
    base: &str,
    token: &str,
    to: &str,
    context: &str,
    text: &str,
    client_id: &str,
) -> Result<(), String> {
    let url = format!("{}/ilink/bot/sendmessage", base.trim_end_matches('/'));
    let body = json!({
        "msg": {
            "from_user_id": "",
            "to_user_id": to,
            "client_id": client_id,
            "message_type": 2,
            "message_state": 2,
            "context_token": context,
            "item_list": [{"type": 1, "text_item": {"text": text}}],
        },
        "base_info": {
            "channel_version": channel_version(),
            "bot_agent": "Tofu/1.0",
        }
    });
    let encoded = serde_json::to_vec(&body).map_err(|error| error.to_string())?;
    let response = request_bytes(
        "POST",
        &url,
        &post_headers(token),
        Some(encoded),
        long_poll_secs(),
        false,
        MAX_RESPONSE_BYTES,
    )
    .await
    .map_err(|error| error.detail)?;
    if response.status != 200 {
        return Err(format!("sendmessage HTTP {}", response.status));
    }
    let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let ret = value
        .get("ret")
        .or_else(|| value.get("errcode"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if ret != 0 {
        return Err(format!("sendmessage returned {ret}"));
    }
    Ok(())
}

async fn persist_cursor(store: &RouteStore, account_key: &str, cursor: &str) -> bool {
    for _ in 0..4 {
        let (current, version) = match store_get_with(store, account_key).await {
            Ok((Some(current), version)) => (current, version),
            _ => return false,
        };
        if !account_enabled(&current) {
            return false;
        }
        let mut next = current;
        next.insert("cursor".to_owned(), json!(cursor));
        match store_put_with(store, account_key, next, version).await {
            Ok(_) => return true,
            Err(error) if error.code == "database_conflict" => continue,
            Err(_) => return false,
        }
    }
    false
}

async fn set_status(store: &RouteStore, account_key: &str, state: &str, detail: &str) {
    for _ in 0..4 {
        let (current, version) = match store_get_with(store, account_key).await {
            Ok((Some(current), version)) => (current, version),
            _ => return,
        };
        let mut next = current;
        let mut status = next
            .get("status")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        status.insert("state".to_owned(), json!(state));
        status.insert("detail".to_owned(), json!(detail));
        status.insert("updatedAtMs".to_owned(), json!(now_millis()));
        if state == "connected" {
            status.insert("connectedAtMs".to_owned(), json!(now_millis()));
        } else {
            status
                .entry("connectedAtMs".to_owned())
                .or_insert(Value::Null);
        }
        next.insert("status".to_owned(), Value::Object(status));
        match store_put_with(store, account_key, next, version).await {
            Ok(_) => return,
            Err(error) if error.code == "database_conflict" => continue,
            Err(_) => return,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_requires_enabled_and_no_pending_login() {
        let mut account = json!({"enabled": true, "login": null});
        assert!(account_enabled(account.as_object().unwrap()));
        account["login"] = json!({"state": "waiting"});
        assert!(!account_enabled(account.as_object().unwrap()));
        account["login"] = Value::Null;
        account["enabled"] = json!(false);
        assert!(!account_enabled(account.as_object().unwrap()));
    }

    #[test]
    fn thread_key_uses_unpadded_lowercase_base32() {
        let encoded = tofu_channels_router::channels::model::bot_encode(
            "o9cq800TW5Z0v2k0is1ACdg3I02I@im.wechat",
        )
        .unwrap();
        assert_eq!(
            format!("wechat:uid:{encoded}"),
            "wechat:uid:n44wg4jygayfivzvliyhmmtlgbuxgmkbinsgom2jgazesqdjnuxhozldnbqxi"
        );
    }
}
