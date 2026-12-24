//! Native Rust 微信 ClawBot (iLink) message bridge.
//!
//! Long-polls iLink `getupdates` through routed egress (`egress.rs`), honors
//! persisted `account.apiBaseUrl`, supports inbound text, images, files, and
//! quote replies, feeds every message through the non-blocking canonical
//! `inbound_delivery` pipeline (NEVER blocking on `wait_for_turn`), and
//! exposes truthful outbox sending with iLink `-14` (`auth_failed`) and
//! `-2 prepare failed` (`context_expired`) classification.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::oneshot;

use tofu_channels_router::channels::{attachments, model, platforms, render, runtime};

use crate::routes::database_panel::{read_regular_nofollow_bounded, BoundedReadError};
use crate::routes::{guess_mime_type, NativeRoutes, RouteStore};

use super::egress::{http_request as egress_http_request, EgressError};
use super::inbound_delivery::{
    account_binding, ingest_bot_batch, read_vault_secret, set_account_status_if_matches,
    InboundMessage, SendOutcome,
};
use super::wechat::{channel_version, configured_base, long_poll_secs, try_post_headers};
use super::{store_get_with, store_put_with};

const MAX_RESPONSE_BYTES: usize = 1 << 20;

fn header_prep_failed(detail: String) -> SendOutcome {
    SendOutcome::Failed {
        code: "not_delivered".to_owned(),
        detail: format!("Failed preparing iLink request headers: {detail}"),
    }
}

/// Legacy compatibility entry point (cited by `route_registry.rs`).
/// Delegates to the unified multi-owner channel supervisor.
pub fn start(routes: Arc<NativeRoutes>, _owner: u64) {
    let _ = super::supervisor::start(routes);
}

/// Resolve the trusted iLink API base URL for this account.
/// Honors persisted `account.apiBaseUrl` (saved by QR login) when trusted,
/// falling back to the contract default (`https://ilinkai.weixin.qq.com`).
pub(crate) fn resolved_api_base(
    account: &Map<String, Value>,
    override_base: Option<&str>,
) -> String {
    if let Some(base) = override_base.filter(|s| !s.trim().is_empty()) {
        return base.trim_end_matches('/').to_owned();
    }
    let configured = configured_base();
    account
        .get("apiBaseUrl")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .and_then(|raw| platforms::wechat_trusted_base(raw, &configured))
        .unwrap_or(configured)
}

pub(crate) fn account_credential_name(account: &Map<String, Value>) -> Option<String> {
    account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|credential| credential.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
}

pub(crate) fn account_ready_for_session(account: &Map<String, Value>) -> bool {
    account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && account.get("login").map(Value::is_null).unwrap_or(true)
        && account_credential_name(account).is_some()
}

/// Build the `file_mimes` map expected by `platforms::wechat_normalize_inbound`.
pub(crate) fn collect_file_mimes(items: Option<&Value>) -> Value {
    let mut map = Map::new();
    let Some(list) = items.and_then(Value::as_array) else {
        return Value::Object(map);
    };
    for item in list {
        let quoted_item = item
            .get("ref_msg")
            .and_then(Value::as_object)
            .and_then(|rm| rm.get("message_item"));
        for candidate in [Some(item), quoted_item].into_iter().flatten() {
            if candidate.get("type").and_then(Value::as_i64) == Some(4) {
                let raw_name = candidate
                    .get("file_item")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("file_name"));
                let safe = runtime::safe_media_name(raw_name, "attachment");
                let mime = guess_mime_type(&safe);
                map.insert(safe, json!(mime));
            }
        }
    }
    Value::Object(map)
}

/// Run one WeChat iLink long-poll session until stopped, auth-expired, or
/// connection-broken. Never blocks on Turn completion.
pub async fn run_session(
    routes: Arc<NativeRoutes>,
    owner: i64,
    mut stop_rx: oneshot::Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    api_base_override: Option<String>,
) {
    let account_key = format!("u{owner}/account/wechat");
    let account = match store_get_with(&routes.store, &account_key).await {
        Ok((Some(acc), _)) if account_ready_for_session(&acc) => acc,
        _ => return,
    };
    let binding = account_binding(&account);
    let Some(cred_name) = account_credential_name(&account) else {
        return;
    };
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

    let mut base = resolved_api_base(&account, api_base_override.as_deref());
    let configured_default = configured_base();
    let config_dir = routes.config_dir();
    let mut cursor = account
        .get("cursor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let mut hold_ms: u64 = long_poll_secs().saturating_mul(1000);
    let mut connected = false;

    loop {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        let current = match store_get_with(&routes.store, &account_key).await {
            Ok((Some(acc), _))
                if account_ready_for_session(&acc)
                    && account_binding(&acc) == binding
                    && !matches!(
                        acc.get("status")
                            .and_then(|s| s.get("state"))
                            .and_then(Value::as_str),
                        Some("needs_login" | "kicked")
                    ) =>
            {
                acc
            }
            Ok(_) => return,
            Err(_) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    "Storage read failed while polling 微信",
                    false,
                )
                .await;
                return;
            }
        };

        let url = format!("{base}/ilink/bot/getupdates");
        let body = json!({
            "get_updates_buf": cursor,
            "base_info": {
                "channel_version": channel_version(),
                "bot_agent": "Tofu/1.0",
            }
        });
        let encoded = match serde_json::to_vec(&body) {
            Ok(b) => b,
            Err(_) => return,
        };
        let headers = match try_post_headers(&token) {
            Ok(headers) => headers,
            Err(detail) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!("微信 getupdates failed: {detail}"),
                    false,
                )
                .await;
                return;
            }
        };
        let timeout = Duration::from_millis(hold_ms.max(1000));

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

        let response = match reply {
            Ok(resp) => resp,
            Err(EgressError::ReadTimeout(_)) => {
                // Response-read timeout on iLink long poll is an empty poll (C12).
                continue;
            }
            Err(err) => {
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!("微信 getupdates failed: {}", err.detail()),
                    false,
                )
                .await;
                return;
            }
        };

        if matches!(response.status, 401 | 403) {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "needs_login",
                "微信 refused the bot token; scan a new login code in Settings",
                false,
            )
            .await;
            return;
        }
        if response.status != 200 {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                &format!("iLink getupdates answered HTTP {}", response.status),
                false,
            )
            .await;
            return;
        }

        let parsed: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        let ret = parsed
            .get("ret")
            .or_else(|| parsed.get("errcode"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let expired_code = tofu_channels_router::channels::contracts::channels_contract()
            ["x-wechat"]["sessionExpiredCode"]
            .as_i64()
            .unwrap_or(-14);
        if ret == expired_code {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "needs_login",
                "微信 ended the bot session; scan a new login code in Settings",
                false,
            )
            .await;
            return;
        }
        if ret != 0 {
            set_account_status_if_matches(
                &routes.store,
                &account_key,
                Some(&binding),
                "disconnected",
                &format!("iLink getupdates returned {ret}"),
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
        let _ = &current;

        if let Some(next_hold) = parsed
            .get("longpolling_timeout_ms")
            .and_then(Value::as_u64)
            .filter(|&ms| ms > 0)
        {
            hold_ms = next_hold;
        }
        if api_base_override.is_none() {
            if let Some(redirect) = parsed
                .get("baseurl")
                .or_else(|| parsed.get("redirect_host"))
                .and_then(Value::as_str)
                .and_then(|raw| platforms::wechat_trusted_base(raw, &configured_default))
            {
                if redirect != base {
                    base = redirect;
                }
            }
        }

        let raw_msgs = parsed
            .get("msgs")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut batch = Vec::with_capacity(raw_msgs.len());
        for raw_msg in &raw_msgs {
            let file_mimes = collect_file_mimes(raw_msg.get("item_list"));
            let normalized = platforms::wechat_normalize_inbound(raw_msg, &file_mimes);
            if let Some(inbound) = InboundMessage::from_wechat_normalized(&normalized) {
                batch.push(inbound);
            }
        }

        if !batch.is_empty() {
            if let Err(err) = ingest_bot_batch(
                &routes,
                owner,
                "wechat",
                &batch,
                Some(Arc::clone(&stop_flag)),
            )
            .await
            {
                // Do not advance cursor on ingest failure so replay recovers (C1).
                set_account_status_if_matches(
                    &routes.store,
                    &account_key,
                    Some(&binding),
                    "disconnected",
                    &format!("微信 inbound ingest failed: {err}"),
                    false,
                )
                .await;
                return;
            }
        }

        let next_cursor = parsed
            .get("get_updates_buf")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !next_cursor.is_empty() && next_cursor != cursor {
            if !persist_cursor(&routes.store, &account_key, &binding, &next_cursor).await {
                return;
            }
            cursor = next_cursor;
        }
    }
}

/// Resolve the chat's latest `context_token` from its thread record, falling
/// back to the mirrored reserved vault entry for the command chat.
async fn resolve_context_token(
    routes: &NativeRoutes,
    owner: i64,
    account: &Map<String, Value>,
    thread_key: &str,
    peer: &str,
) -> Option<String> {
    if let Ok((Some(thread), _)) =
        store_get_with(&routes.store, &format!("u{owner}/thread/{thread_key}")).await
    {
        if let Some(ctx) = thread
            .get("botReply")
            .and_then(Value::as_object)
            .and_then(|r| r.get("contextToken"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            return Some(ctx.to_owned());
        }
    }

    let command_chat = account
        .get("commandChat")
        .and_then(Value::as_str)
        .unwrap_or("");
    if command_chat == thread_key {
        let vault_key = format!("channel.u{owner}.wechat.reply");
        if let Some(raw) = read_vault_secret(routes, &vault_key).await {
            if let Ok(parsed) = serde_json::from_str::<Value>(&raw) {
                let to = parsed.get("to").and_then(Value::as_str).unwrap_or("");
                let ctx = parsed
                    .get("contextToken")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !ctx.is_empty() && (to.is_empty() || to == peer) {
                    return Some(ctx.to_owned());
                }
            }
        }
    }
    None
}

/// Send one outbox text message via iLink `sendmessage` through `egress.rs`,
/// returning a truthful [`SendOutcome`] (never discarding errors).
pub async fn send_outbox_text(
    routes: &NativeRoutes,
    owner: i64,
    account: &Map<String, Value>,
    thread_key: &str,
    kind: &str,
    peer: &str,
    text: &str,
    client_id: &str,
    api_base_override: Option<&str>,
) -> SendOutcome {
    if kind != "uid" {
        return SendOutcome::Failed {
            code: "unsupported_target".to_owned(),
            detail: "微信 replies only to private chats".to_owned(),
        };
    }
    let Some(context) = resolve_context_token(routes, owner, account, thread_key, peer).await
    else {
        return SendOutcome::Failed {
            code: "unsupported_target".to_owned(),
            detail: "微信 replies only to a chat that wrote to the bot".to_owned(),
        };
    };
    let Some(cred_name) = account_credential_name(account) else {
        return SendOutcome::AuthFailed {
            detail: "微信 bot token unavailable".to_owned(),
        };
    };
    let Some(token) = read_vault_secret(routes, &cred_name).await else {
        return SendOutcome::AuthFailed {
            detail: format!("The credential vault entry {cred_name} is missing"),
        };
    };
    let base = resolved_api_base(account, api_base_override);
    let url = format!("{base}/ilink/bot/sendmessage");
    // Render into clean plain-structured layout (zero raw `**` / `###` / ``` syntax).
    let formatted_text =
        render::format_outbox_text_for_channel(text, "wechat", model::disclosure_label());
    let body = json!({
        "msg": {
            "from_user_id": "",
            "to_user_id": peer,
            "client_id": client_id,
            "message_type": 2,
            "message_state": 2,
            "context_token": context,
            "item_list": [{"type": 1, "text_item": {"text": formatted_text}}],
        },
        "base_info": {
            "channel_version": channel_version(),
            "bot_agent": "Tofu/1.0",
        }
    });
    let Ok(encoded) = serde_json::to_vec(&body) else {
        return SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail: "Failed encoding iLink sendmessage payload".to_owned(),
        };
    };
    let headers = match try_post_headers(&token) {
        Ok(headers) => headers,
        Err(detail) => return header_prep_failed(detail),
    };
    let config_dir = routes.config_dir();
    let response = match egress_http_request(
        "POST",
        &url,
        &headers,
        Some(&encoded),
        Duration::from_secs(long_poll_secs()),
        MAX_RESPONSE_BYTES,
        Some(&config_dir),
    )
    .await
    {
        Ok(resp) => resp,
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

    let value: Value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
    let errmsg = value
        .get("errmsg")
        .or_else(|| value.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if matches!(response.status, 401 | 403) {
        let detail = if errmsg.is_empty() {
            format!("HTTP {}", response.status)
        } else {
            format!("HTTP {}: {errmsg}", response.status)
        };
        return SendOutcome::AuthFailed { detail };
    }
    if response.status != 200 {
        let detail = if errmsg.is_empty() {
            format!("HTTP {}", response.status)
        } else {
            format!("HTTP {}: {errmsg}", response.status)
        };
        return SendOutcome::Unknown { detail };
    }

    let code_val = value.get("ret").or_else(|| value.get("errcode"));
    let detail_val = value.get("errmsg").or_else(|| value.get("message"));
    if let Some((code, raw_detail)) = platforms::wechat_send_refusal(code_val, detail_val) {
        if code == "auth_failed" {
            return SendOutcome::AuthFailed { detail: raw_detail };
        }
        return SendOutcome::Failed {
            code,
            detail: raw_detail,
        };
    }

    let external_id = value
        .get("message_id")
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default();
    SendOutcome::Sent {
        external_id,
        updated_reply: None,
    }
}

/// Fault-tolerant multimedia attachment upload & send helper for WeChat iLink.
/// Verifies file readability and SHA-256 integrity before touching the network,
/// validates upload URLs against trusted iLink origins, and maps transport/auth/
/// refusal states truthfully so failed media never corrupts outbox state.
#[allow(clippy::too_many_arguments)]
pub async fn send_outbox_attachment(
    routes: &NativeRoutes,
    owner: i64,
    account: &Map<String, Value>,
    thread_key: &str,
    kind: &str,
    peer: &str,
    file_path: &std::path::Path,
    expected_sha256: &str,
    file_name: &str,
    is_image: bool,
    client_id: &str,
    api_base_override: Option<&str>,
) -> SendOutcome {
    if kind != "uid" {
        return SendOutcome::Failed {
            code: "unsupported_target".to_owned(),
            detail: "微信 file sends are supported only in private chats".to_owned(),
        };
    }
    let Some(max_bytes) = usize::try_from(attachments::size_below_bytes())
        .ok()
        .and_then(|limit| limit.checked_sub(1))
    else {
        return SendOutcome::Failed {
            code: "attachment_unavailable".to_owned(),
            detail: format!("Cannot read attachment '{file_name}': invalid attachment size limit"),
        };
    };
    let path_buf = file_path.to_path_buf();
    let read_res = crate::spawn_blocking(move || {
        let bytes = read_regular_nofollow_bounded(&path_buf, max_bytes)?;
        let sha256 = crate::routes::sha256_hex(&bytes);
        Ok::<_, BoundedReadError>((bytes, sha256))
    })
    .await;
    let (bytes, actual_sha256) = match read_res {
        Ok(Ok(pair)) => pair,
        Ok(Err(err)) => {
            return SendOutcome::Failed {
                code: "attachment_unavailable".to_owned(),
                detail: format!("Cannot read attachment '{file_name}': {err}"),
            };
        }
        Err(err) => {
            return SendOutcome::Failed {
                code: "attachment_unavailable".to_owned(),
                detail: format!("Cannot read attachment '{file_name}': {err}"),
            };
        }
    };
    if !expected_sha256.is_empty() && !actual_sha256.eq_ignore_ascii_case(expected_sha256) {
        return SendOutcome::Failed {
            code: "attachment_changed".to_owned(),
            detail: format!("Attachment '{file_name}' changed on disk after queuing"),
        };
    }
    let Some(context) = resolve_context_token(routes, owner, account, thread_key, peer).await
    else {
        return SendOutcome::Failed {
            code: "unsupported_target".to_owned(),
            detail: "微信 replies only to a chat that wrote to the bot".to_owned(),
        };
    };
    let Some(cred_name) = account_credential_name(account) else {
        return SendOutcome::AuthFailed {
            detail: "微信 bot token unavailable".to_owned(),
        };
    };
    let Some(token) = read_vault_secret(routes, &cred_name).await else {
        return SendOutcome::AuthFailed {
            detail: format!("The credential vault entry {cred_name} is missing"),
        };
    };

    let base = resolved_api_base(account, api_base_override);
    let prep_url = format!("{base}/ilink/bot/getuploadurl");
    let media_type = if is_image { 1 } else { 3 };
    let prep_body = json!({
        "filekey": client_id,
        "media_type": media_type,
        "to_user_id": peer,
        "rawsize": bytes.len(),
        "rawfilemd5": actual_sha256
            .get(..32)
            .unwrap_or(actual_sha256.as_str())
            .to_owned(),
        "filesize": bytes.len(),
        "no_need_thumb": true,
        "base_info": {
            "channel_version": channel_version(),
            "bot_agent": "Tofu/1.0",
        }
    });
    let Ok(prep_bytes) = serde_json::to_vec(&prep_body) else {
        return SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail: "Failed encoding iLink getuploadurl payload".to_owned(),
        };
    };
    let prep_headers = match try_post_headers(&token) {
        Ok(headers) => headers,
        Err(detail) => return header_prep_failed(detail),
    };
    let config_dir = routes.config_dir();
    let prep_resp = match egress_http_request(
        "POST",
        &prep_url,
        &prep_headers,
        Some(&prep_bytes),
        Duration::from_secs(long_poll_secs()),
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
                detail,
            };
        }
        Err(err) => {
            return SendOutcome::Unknown {
                detail: err.detail().to_owned(),
            };
        }
    };
    if matches!(prep_resp.status, 401 | 403) {
        return SendOutcome::AuthFailed {
            detail: format!("iLink getuploadurl answered HTTP {}", prep_resp.status),
        };
    }
    let prep_val: Value = serde_json::from_slice(&prep_resp.body).unwrap_or(Value::Null);
    if let Some((code, detail)) = platforms::wechat_send_refusal(
        prep_val.get("ret").or_else(|| prep_val.get("errcode")),
        prep_val.get("errmsg").or_else(|| prep_val.get("message")),
    ) {
        return if code == "auth_failed" {
            SendOutcome::AuthFailed { detail }
        } else {
            SendOutcome::Failed {
                code: "attachment_rejected".to_owned(),
                detail,
            }
        };
    }
    let upload_param = prep_val
        .get("upload_param")
        .and_then(Value::as_str)
        .unwrap_or("");
    let upload_url = match platforms::wechat_cdn_url(
        prep_val.get("upload_full_url"),
        "upload",
        &[("encrypted_query_param".to_owned(), upload_param.to_owned())],
    ) {
        Ok(u) => u,
        Err(err) => {
            return SendOutcome::Failed {
                code: "attachment_rejected".to_owned(),
                detail: format!("Untrusted 微信 upload URL: {}", err.message),
            };
        }
    };
    let upload_headers = vec![(
        "Content-Type".to_owned(),
        "application/octet-stream".to_owned(),
    )];
    let upload_resp = match egress_http_request(
        "POST",
        &upload_url,
        &upload_headers,
        Some(&bytes),
        Duration::from_secs(long_poll_secs()),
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
                detail,
            };
        }
        Err(err) => {
            return SendOutcome::Unknown {
                detail: format!("微信 CDN upload interrupted: {}", err.detail()),
            };
        }
    };
    if !matches!(upload_resp.status, 200..=204) {
        return SendOutcome::Failed {
            code: "attachment_rejected".to_owned(),
            detail: format!("微信 CDN upload answered HTTP {}", upload_resp.status),
        };
    }
    let encrypted_param = upload_resp
        .headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("x-encrypted-param"))
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| upload_param.to_owned());

    let item_entry = if is_image {
        json!({
            "type": 2,
            "image_item": {
                "media": {
                    "encrypt_query_param": encrypted_param,
                    "encrypt_type": 1,
                }
            }
        })
    } else {
        json!({
            "type": 4,
            "file_item": {
                "file_name": file_name,
                "len": bytes.len().to_string(),
                "media": {
                    "encrypt_query_param": encrypted_param,
                    "encrypt_type": 1,
                }
            }
        })
    };
    let send_url = format!("{base}/ilink/bot/sendmessage");
    let send_body = json!({
        "msg": {
            "from_user_id": "",
            "to_user_id": peer,
            "client_id": client_id,
            "message_type": 2,
            "message_state": 2,
            "context_token": context,
            "item_list": [item_entry],
        },
        "base_info": {
            "channel_version": channel_version(),
            "bot_agent": "Tofu/1.0",
        }
    });
    let Ok(encoded) = serde_json::to_vec(&send_body) else {
        return SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail: "Failed encoding iLink attachment message".to_owned(),
        };
    };
    let send_headers = match try_post_headers(&token) {
        Ok(headers) => headers,
        Err(detail) => return header_prep_failed(detail),
    };
    let resp = match egress_http_request(
        "POST",
        &send_url,
        &send_headers,
        Some(&encoded),
        Duration::from_secs(long_poll_secs()),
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
                detail,
            };
        }
        Err(err) => {
            return SendOutcome::Unknown {
                detail: err.detail().to_owned(),
            };
        }
    };
    let value: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    if matches!(resp.status, 401 | 403) {
        return SendOutcome::AuthFailed {
            detail: format!("HTTP {}", resp.status),
        };
    }
    if resp.status != 200 {
        return SendOutcome::Unknown {
            detail: format!("HTTP {}", resp.status),
        };
    }
    if let Some((code, detail)) = platforms::wechat_send_refusal(
        value.get("ret").or_else(|| value.get("errcode")),
        value.get("errmsg").or_else(|| value.get("message")),
    ) {
        return if code == "auth_failed" {
            SendOutcome::AuthFailed { detail }
        } else {
            SendOutcome::Failed {
                code: "attachment_rejected".to_owned(),
                detail,
            }
        };
    }
    let external_id = value
        .get("message_id")
        .and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_i64().map(|n| n.to_string()))
        })
        .unwrap_or_default();
    SendOutcome::Sent {
        external_id,
        updated_reply: None,
    }
}

async fn persist_cursor(
    store: &RouteStore,
    account_key: &str,
    expected_binding: &Value,
    cursor: &str,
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
        next.insert("cursor".to_owned(), json!(cursor));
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

    #[test]
    fn account_ready_requires_enabled_no_login_and_credential() {
        let mut account = json!({
            "enabled": true,
            "login": null,
            "credential": {"name": "channel.u1.wechat.token.abc", "managed": true}
        });
        assert!(account_ready_for_session(account.as_object().unwrap()));
        account["login"] = json!({"state": "waiting"});
        assert!(!account_ready_for_session(account.as_object().unwrap()));
        account["login"] = Value::Null;
        account["enabled"] = json!(false);
        assert!(!account_ready_for_session(account.as_object().unwrap()));
    }

    #[test]
    fn resolved_api_base_honors_trusted_persisted_base_and_rejects_untrusted() {
        let trusted = json!({"apiBaseUrl": "https://sz.ilinkai.weixin.qq.com"});
        assert_eq!(
            resolved_api_base(trusted.as_object().unwrap(), None),
            "https://sz.ilinkai.weixin.qq.com"
        );
        let evil = json!({"apiBaseUrl": "https://evil.example.com"});
        assert_eq!(
            resolved_api_base(evil.as_object().unwrap(), None),
            "https://ilinkai.weixin.qq.com"
        );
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

    #[tokio::test]
    async fn send_outbox_attachment_rejects_symlinks_and_oversized_sparse_files() {
        use crate::routes::{ApiStoragePort, RouteStorageError};

        struct DummyStore;
        impl ApiStoragePort for DummyStore {
            fn query(&self, _: &str, _: &Map<String, Value>) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }
            fn command(
                &self,
                _: &str,
                _: &Map<String, Value>,
                _: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let routes = NativeRoutes::with_store(Arc::new(DummyStore)).with_data_dir(tmp.path());
        let account = Map::new();

        let real = outside.path().join("note.txt");
        std::fs::write(&real, b"hello").unwrap();
        let real_sha = crate::routes::sha256_hex(b"hello");

        #[cfg(unix)]
        {
            let link = tmp.path().join("link.txt");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            let outcome = send_outbox_attachment(
                &routes,
                1,
                &account,
                "wechat:uid:abc",
                "uid",
                "peer",
                &link,
                &real_sha,
                "link.txt",
                false,
                "cid-1",
                None,
            )
            .await;
            match outcome {
                SendOutcome::Failed { code, detail } => {
                    assert_eq!(code, "attachment_unavailable", "detail={detail}");
                    assert!(detail.contains("symlink"), "detail={detail}");
                }
                other => panic!("expected attachment_unavailable for symlink, got {other:?}"),
            }
        }

        let limit =
            u64::try_from(tofu_channels_router::channels::attachments::size_below_bytes()).unwrap();
        let sparse = tmp.path().join("sparse.bin");
        std::fs::File::create(&sparse)
            .unwrap()
            .set_len(limit)
            .unwrap();
        let outcome = send_outbox_attachment(
            &routes,
            1,
            &account,
            "wechat:uid:abc",
            "uid",
            "peer",
            &sparse,
            "0000",
            "sparse.bin",
            false,
            "cid-2",
            None,
        )
        .await;
        match outcome {
            SendOutcome::Failed { code, detail } => {
                assert_eq!(code, "attachment_unavailable", "detail={detail}");
                assert!(detail.contains("exceeds"), "detail={detail}");
            }
            other => panic!("expected attachment_unavailable for oversized file, got {other:?}"),
        }

        // Valid small regular file still passes read + SHA-256 check (reaches missing context token).
        let ok_file = tmp.path().join("ok.txt");
        std::fs::write(&ok_file, b"hello").unwrap();
        let outcome = send_outbox_attachment(
            &routes,
            1,
            &account,
            "wechat:uid:abc",
            "uid",
            "peer",
            &ok_file,
            &real_sha,
            "ok.txt",
            false,
            "cid-3",
            None,
        )
        .await;
        assert!(
            matches!(outcome, SendOutcome::Failed { ref code, .. } if code == "unsupported_target"),
            "expected valid file to pass read+sha256 check, got {outcome:?}"
        );

        // Missing file -> attachment_unavailable; wrong SHA-256 -> attachment_changed.
        let missing = tmp.path().join("missing.txt");
        let outcome = send_outbox_attachment(
            &routes,
            1,
            &account,
            "wechat:uid:abc",
            "uid",
            "peer",
            &missing,
            "",
            "missing.txt",
            false,
            "cid-4",
            None,
        )
        .await;
        assert!(
            matches!(
                outcome,
                SendOutcome::Failed { ref code, ref detail }
                    if code == "attachment_unavailable" && detail.contains("not found")
            ),
            "expected attachment_unavailable for missing file, got {outcome:?}"
        );

        let outcome = send_outbox_attachment(
            &routes,
            1,
            &account,
            "wechat:uid:abc",
            "uid",
            "peer",
            &ok_file,
            "deadbeef",
            "ok.txt",
            false,
            "cid-5",
            None,
        )
        .await;
        assert!(
            matches!(outcome, SendOutcome::Failed { ref code, .. } if code == "attachment_changed"),
            "expected attachment_changed for digest mismatch, got {outcome:?}"
        );
    }
}
