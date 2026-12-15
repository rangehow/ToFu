//! First-class native Rust 飞书 / Lark (Feishu) channel runtime.
//!
//! Promotes Feishu from the legacy `server_config.json` read-only status stub to
//! a full `channels.v1` first-class channel:
//! - Tenant access token exchange & caching (`POST /auth/v3/tenant_access_token/internal`)
//!   with transparent single refresh on HTTP 401 or Feishu token-expired codes
//!   (`99991663` / `99991661` / `99991668`).
//! - Interactive Card Schema 2.0 outbound rendering (`render::render_markdown_for_channel`)
//!   with native server-side idempotency (`uuid = item_id`), graceful plain-text
//!   fallback when card JSON is rejected, and `GET /im/v1/messages/{id}` history lookup.
//! - Inbound webhook challenge (`url_verification`) and `im.message.receive_v1`
//!   ingestion into the canonical non-blocking `inbound_delivery` pipeline.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use http::HeaderMap;
use serde_json::{json, Map, Value};
use tokio::sync::{oneshot, Mutex};

use tofu_channels_router::channels::contracts::channels_contract;
use tofu_channels_router::channels::{model, platforms, protocol_host, render};

use crate::routes::{now_seconds, NativeRoutes};

use super::egress::{http_request as egress_http_request, EgressError};
use super::inbound_delivery::{
    account_binding, ingest_bot_batch, read_vault_secret, set_account_status_if_matches,
    InboundMessage, SendOutcome,
};
use super::supervisor::parse_account_key;
use super::{store_get_with, store_scan_keys_with};

const MAX_RESPONSE_BYTES: usize = 1 << 20;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Clone, Debug)]
pub struct FeishuEndpoints {
    pub api_base: String,
}

impl Default for FeishuEndpoints {
    fn default() -> Self {
        let base = channels_contract()["x-feishu"]["apiBase"]
            .as_str()
            .unwrap_or("https://open.feishu.cn/open-apis")
            .trim_end_matches('/')
            .to_owned();
        Self { api_base: base }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FeishuProbeError {
    AuthFailed(String),
    Unavailable(String),
}

fn token_refresh_lead_s() -> f64 {
    channels_contract()["x-feishu"]["tokenRefreshLeadS"]
        .as_f64()
        .unwrap_or(300.0)
}

/// Live-probe Feishu `POST /auth/v3/tenant_access_token/internal` to verify
/// App ID + App Secret before saving credentials.
pub async fn probe_credentials(
    app_id: &str,
    secret: &str,
    config_dir: Option<&Path>,
    endpoints: Option<&FeishuEndpoints>,
) -> Result<(String, f64), FeishuProbeError> {
    let default_ep = FeishuEndpoints::default();
    let ep = endpoints.unwrap_or(&default_ep);
    let url = format!("{}/auth/v3/tenant_access_token/internal", ep.api_base);
    let body = serde_json::to_vec(&json!({
        "app_id": app_id,
        "app_secret": secret,
    }))
    .map_err(|e| FeishuProbeError::Unavailable(e.to_string()))?;
    let headers = vec![(
        "Content-Type".to_owned(),
        "application/json; charset=utf-8".to_owned(),
    )];
    let resp = egress_http_request(
        "POST",
        &url,
        &headers,
        Some(&body),
        HTTP_TIMEOUT,
        MAX_RESPONSE_BYTES,
        config_dir,
    )
    .await
    .map_err(|err| {
        FeishuProbeError::Unavailable(format!("飞书 token request failed: {}", err.detail()))
    })?;

    let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
    let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(-1);
    let token = parsed
        .get("tenant_access_token")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let msg = parsed
        .get("msg")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();

    if matches!(resp.status, 400 | 401 | 403)
        || (resp.status == 200 && (code != 0 || token.is_empty()))
    {
        let detail = if msg.is_empty() {
            "飞书 refused the App ID or App Secret".to_owned()
        } else {
            format!("飞书 refused credentials ({code}): {msg}")
        };
        return Err(FeishuProbeError::AuthFailed(detail));
    }
    if resp.status != 200 {
        return Err(FeishuProbeError::Unavailable(format!(
            "飞书 token endpoint answered HTTP {}",
            resp.status
        )));
    }
    let expires_in = parsed
        .get("expire")
        .and_then(Value::as_f64)
        .unwrap_or(7200.0);
    Ok((token, expires_in))
}

#[derive(Default)]
struct CachedToken {
    token: Option<String>,
    expires_at_s: f64,
}

/// Per-owner Feishu `tenant_access_token` cache.
#[derive(Clone, Default)]
pub struct FeishuTokenCache {
    inner: Arc<Mutex<CachedToken>>,
}

impl FeishuTokenCache {
    pub async fn get_token(
        &self,
        app_id: &str,
        secret: &str,
        config_dir: Option<&Path>,
        endpoints: Option<&FeishuEndpoints>,
    ) -> Result<String, FeishuProbeError> {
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

/// Maintain an active Feishu session: verifies tenant token liveness on start,
/// marks account `connected`, and refreshes token before `tokenRefreshLeadS`.
pub async fn run_session(
    routes: Arc<NativeRoutes>,
    owner: i64,
    token_cache: FeishuTokenCache,
    mut stop_rx: oneshot::Receiver<()>,
    stop_flag: Arc<AtomicBool>,
    endpoints_override: Option<FeishuEndpoints>,
) {
    let account_key = format!("u{owner}/account/feishu");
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

    let endpoints = endpoints_override.unwrap_or_default();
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

    let refresh_cadence = Duration::from_secs((token_refresh_lead_s() as u64).max(30));
    let mut connected = false;
    loop {
        if stop_flag.load(Ordering::Acquire) {
            return;
        }
        let res = tokio::select! {
            biased;
            _ = &mut stop_rx => return,
            r = token_cache.get_token(&app_id, &secret, Some(&config_dir), Some(&endpoints)) => r,
        };
        match res {
            Ok(_) => {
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
            }
            Err(FeishuProbeError::AuthFailed(detail)) => {
                token_cache.forget().await;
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
            Err(FeishuProbeError::Unavailable(detail)) => {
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
        tokio::select! {
            biased;
            _ = &mut stop_rx => return,
            _ = tokio::time::sleep(refresh_cadence) => {}
        }
    }
}

/// Send one Feishu outbox message using Interactive Card Schema 2.0 (`msg_type: "interactive"`)
/// with `uuid = item_id` server-side idempotency, single transparent token refresh on
/// expiry, and automatic fallback to clean plain-structured text if card JSON is rejected.
#[allow(clippy::too_many_arguments)]
pub async fn send_outbox_message(
    routes: &NativeRoutes,
    account: &Map<String, Value>,
    token_cache: &FeishuTokenCache,
    kind: &str,
    peer: &str,
    text: &str,
    item_id: &str,
    endpoints_override: Option<&FeishuEndpoints>,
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
            detail: "飞书 App ID or App Secret is missing".to_owned(),
        };
    }
    let Some(secret) = read_vault_secret(routes, cred_name).await else {
        return SendOutcome::AuthFailed {
            detail: format!("The credential vault entry {cred_name} is missing"),
        };
    };

    let default_ep = FeishuEndpoints::default();
    let ep = endpoints_override.unwrap_or(&default_ep);
    let config_dir = routes.config_dir();

    let mut active_token = match token_cache
        .get_token(app_id, &secret, Some(&config_dir), Some(ep))
        .await
    {
        Ok(t) => t,
        Err(FeishuProbeError::AuthFailed(detail)) => return SendOutcome::AuthFailed { detail },
        Err(FeishuProbeError::Unavailable(detail)) => {
            return SendOutcome::Deferred {
                code: "not_connected".to_owned(),
                retry_after_ms: None,
                detail,
            };
        }
    };

    let receive_id_type = if kind == "gid" { "chat_id" } else { "open_id" };
    let url = format!(
        "{}/im/v1/messages?receive_id_type={receive_id_type}",
        ep.api_base
    );

    let rendered = render::render_markdown_for_channel(text, "feishu");
    let card_content = rendered
        .card_json
        .as_ref()
        .map(|c| c.to_string())
        .unwrap_or_else(|| json!({"text": rendered.fallback_text}).to_string());
    let primary_msg_type = if rendered.card_json.is_some() {
        "interactive"
    } else {
        "text"
    };

    let build_payload = |msg_type: &str, content: &str| {
        let mut body = json!({
            "receive_id": peer,
            "msg_type": msg_type,
            "content": content,
        });
        if !item_id.is_empty() {
            // Feishu enforces <= 50 chars on `uuid` for server-side idempotency.
            let uuid: String = item_id.chars().take(50).collect();
            body["uuid"] = json!(uuid);
        }
        serde_json::to_vec(&body).unwrap_or_default()
    };

    let mut payload_bytes = build_payload(primary_msg_type, &card_content);
    let mut tried_fallback = primary_msg_type == "text";
    let mut refreshed_once = false;

    loop {
        let headers = vec![
            ("Authorization".to_owned(), format!("Bearer {active_token}")),
            (
                "Content-Type".to_owned(),
                "application/json; charset=utf-8".to_owned(),
            ),
        ];
        let resp = match egress_http_request(
            "POST",
            &url,
            &headers,
            Some(&payload_bytes),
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
                    detail,
                };
            }
            Err(err) => {
                return SendOutcome::Unknown {
                    detail: err.detail().to_owned(),
                };
            }
        };

        let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(0);
        let msg = parsed.get("msg").and_then(Value::as_str).unwrap_or("");

        if matches!(resp.status, 200..=202) && code == 0 {
            let ext = parsed
                .pointer("/data/message_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            return SendOutcome::Sent {
                external_id: ext,
                updated_reply: None,
            };
        }

        // Transparent single token refresh on HTTP 401 or Feishu token-expired code.
        if !refreshed_once && (resp.status == 401 || platforms::feishu_is_token_expired_code(code))
        {
            refreshed_once = true;
            token_cache.forget().await;
            match token_cache
                .get_token(app_id, &secret, Some(&config_dir), Some(ep))
                .await
            {
                Ok(fresh) => {
                    active_token = fresh;
                    continue;
                }
                Err(FeishuProbeError::AuthFailed(detail)) => {
                    return SendOutcome::AuthFailed { detail };
                }
                Err(FeishuProbeError::Unavailable(detail)) => {
                    return SendOutcome::Deferred {
                        code: "not_connected".to_owned(),
                        retry_after_ms: None,
                        detail,
                    };
                }
            }
        }

        let (kind_code, detail) = platforms::feishu_classify_api_error(resp.status, code, msg);

        // Graceful fallback: if Feishu rejected interactive card syntax, retry once as clean text.
        if !tried_fallback && kind_code == "invalid_input" {
            tried_fallback = true;
            let plain =
                render::format_outbox_text_for_channel(text, "wechat", model::disclosure_label());
            payload_bytes = build_payload("text", &json!({"text": plain}).to_string());
            continue;
        }

        return match kind_code {
            "auth_failed" => {
                token_cache.forget().await;
                SendOutcome::AuthFailed { detail }
            }
            "rate_limited" => SendOutcome::Deferred {
                code: "rate_limited".to_owned(),
                retry_after_ms: Some(1_000),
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

async fn resolve_feishu_candidates(
    routes: &NativeRoutes,
    owner_hint: Option<i64>,
    payload_app_id: Option<&str>,
) -> Result<Vec<(i64, Map<String, Value>)>, (u16, String)> {
    let mut candidates = Vec::new();
    if let Some(owner) = owner_hint {
        let account_key = format!("u{owner}/account/feishu");
        match store_get_with(&routes.store, &account_key).await {
            Ok((Some(acc), _)) => candidates.push((owner, acc)),
            Ok((None, _)) => {}
            Err(err) => return Err((500, err.message)),
        }
    } else {
        let keys = store_scan_keys_with(&routes.store, "u")
            .await
            .map_err(|err| (500, err.message))?;
        for key in keys {
            let Some((owner, channel)) = parse_account_key(&key) else {
                continue;
            };
            if channel != "feishu" {
                continue;
            }
            if let Ok((Some(acc), _)) = store_get_with(&routes.store, &key).await {
                candidates.push((owner, acc));
            }
        }
    }
    if let Some(app_id) = payload_app_id.filter(|s| !s.is_empty()) {
        let matched: Vec<_> = candidates
            .into_iter()
            .filter(|(_, acc)| acc.get("appId").and_then(Value::as_str) == Some(app_id))
            .collect();
        return Ok(matched);
    }
    Ok(candidates)
}

async fn read_account_vault_secret(
    routes: &NativeRoutes,
    account: &Map<String, Value>,
    field: &str,
) -> Option<String> {
    let name = account
        .get(field)
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    read_vault_secret(routes, name).await
}

/// Fail-closed verification and ingestion of an inbound Feishu HTTP event
/// callback (`url_verification` challenge or `im.message.receive_v1`).
///
/// Authenticates strictly in constant time against the owner's configured
/// Feishu vault secret(s):
/// - When `X-Lark-Signature` is present (or a dedicated `encryptKeyCredential`
///   is configured), verifies `SHA-256(timestamp || nonce || key || raw_body)`.
///   A forged signature header NEVER falls back to verification-token checks.
/// - Otherwise verifies `header.token` / `token` in constant time against the
///   configured verification token (or channel vault secret).
/// - Fails closed with HTTP 403 when no secret is configured and HTTP 401 when
///   authentication fails.
pub async fn handle_inbound_event(
    routes: &NativeRoutes,
    owner_hint: Option<i64>,
    headers: &HeaderMap,
    raw_body: &[u8],
) -> Result<Option<String>, (u16, String)> {
    let payload: Value = match serde_json::from_slice::<Value>(raw_body) {
        Ok(val) if val.is_object() => val,
        _ => {
            return Err((
                400,
                "Feishu inbound payload must be a JSON object".to_owned(),
            ));
        }
    };
    let payload_app_id = payload
        .pointer("/header/app_id")
        .or_else(|| payload.get("app_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let candidates = resolve_feishu_candidates(routes, owner_hint, payload_app_id).await?;
    if candidates.is_empty() {
        return Err((
            403,
            "Feishu inbound callback authentication is not configured".to_owned(),
        ));
    }

    let sig_header_present = headers.contains_key("x-lark-signature");
    let provided_sig = headers
        .get("x-lark-signature")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let provided_ts = headers
        .get("x-lark-request-timestamp")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let provided_nonce = headers
        .get("x-lark-request-nonce")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let provided_token = payload
        .pointer("/header/token")
        .or_else(|| payload.get("token"))
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut any_configured_secret = false;
    let mut matched_owners = Vec::new();
    for (owner, account) in &candidates {
        let encrypt_key = read_account_vault_secret(routes, account, "encryptKeyCredential").await;
        let verify_token =
            read_account_vault_secret(routes, account, "verificationTokenCredential").await;
        let primary_secret = read_account_vault_secret(routes, account, "credential").await;

        let signing_key = encrypt_key.as_deref().or(primary_secret.as_deref());
        let token_secret = verify_token.as_deref().or(primary_secret.as_deref());
        if signing_key.is_none() && token_secret.is_none() {
            continue;
        }
        any_configured_secret = true;

        let authenticated = if sig_header_present || encrypt_key.is_some() {
            // Never allow downgrade to token-only verification when a signature
            // header was sent or a dedicated encrypt key is configured.
            signing_key.is_some_and(|key| {
                protocol_host::verify_feishu_signature(
                    key,
                    provided_ts,
                    provided_nonce,
                    raw_body,
                    provided_sig,
                )
            })
        } else {
            token_secret.is_some_and(|expected| {
                protocol_host::verify_feishu_verification_token(expected, provided_token)
            })
        };

        if authenticated {
            matched_owners.push(*owner);
        }
    }

    if !any_configured_secret {
        return Err((
            403,
            "Feishu inbound callback authentication secret is not configured".to_owned(),
        ));
    }
    if matched_owners.is_empty() {
        return Err((
            401,
            "Invalid or missing Feishu callback signature or verification token".to_owned(),
        ));
    }
    if matched_owners.len() > 1 {
        return Err((
            403,
            "Ambiguous Feishu inbound owner; specify owner_id or unique app_id".to_owned(),
        ));
    }

    let owner = matched_owners[0];
    if payload.get("type").and_then(Value::as_str) == Some("url_verification") {
        let challenge = payload
            .get("challenge")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        return Ok(Some(challenge));
    }
    let normalized = platforms::feishu_normalize_event(&payload);
    if let Some(inbound) = InboundMessage::from_bot_normalized("feishu", &normalized) {
        let _ = ingest_bot_batch(routes, owner, "feishu", &[inbound], None)
            .await
            .map_err(|err| (500, err))?;
    }
    Ok(None)
}
