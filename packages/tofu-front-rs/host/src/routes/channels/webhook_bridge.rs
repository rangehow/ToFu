//! First-class Generic Webhook channel adapter (`webhook`).
//!
//! - Outbound delivery sends a canonical `webhook_json` structured envelope
//!   carrying markdown, plain-structured text, and metadata signed with
//!   constant-time RFC 2104 HMAC-SHA256 (`X-Tofu-Signature-256: sha256=...`) and
//!   `X-Tofu-Idempotency-Key`.
//! - Inbound delivery (`POST /api/v4/channels/webhook/inbound`) verifies
//!   `X-Tofu-Signature-256` against the owner's configured vault secret before
//!   normalizing and ingesting into `inbound_delivery::ingest_bot_batch`.

use std::time::Duration;

use http::HeaderMap;
use serde_json::{json, Map, Value};

use tofu_channels_router::channels::{model, platforms, protocol_host, render};

use crate::routes::http_client::validate_public_fetch_url_async;
use crate::routes::NativeRoutes;

use super::egress::{http_request as egress_http_request, EgressError};
use super::inbound_delivery::{ingest_bot_batch, read_vault_secret, InboundMessage, SendOutcome};
use super::supervisor::parse_account_key;
use super::{store_get_with, store_scan_keys_with};

const MAX_RESPONSE_BYTES: usize = 256 * 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(20);

pub fn account_ready_for_delivery(account: &Map<String, Value>) -> bool {
    let enabled = account
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let has_url = account
        .get("appId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty());
    enabled && has_url
}

/// Send one structured JSON webhook payload signed with `X-Tofu-Signature-256`
/// and carrying `X-Tofu-Idempotency-Key`.
#[allow(clippy::too_many_arguments)]
pub async fn send_outbox_message(
    routes: &NativeRoutes,
    account: &Map<String, Value>,
    thread_key: &str,
    peer: &str,
    text: &str,
    marker: &str,
    target_url_override: Option<&str>,
) -> SendOutcome {
    let raw_target = target_url_override
        .filter(|s| !s.trim().is_empty())
        .or_else(|| account.get("appId").and_then(Value::as_str))
        .unwrap_or("");
    let allow_loopback_for_test =
        cfg!(test) && (target_url_override.is_some() || routes.test_webhook_loopback_allowed());
    let target_url =
        match platforms::webhook_validate_target_url(raw_target, allow_loopback_for_test) {
            Ok(url) => url,
            Err(err) => {
                return SendOutcome::Failed {
                    code: "invalid_input".to_owned(),
                    detail: err.message,
                };
            }
        };
    if !allow_loopback_for_test {
        if let Err(detail) =
            validate_public_fetch_url_async(&target_url, Some("TOFU_WEBHOOK_ALLOW_HOSTS")).await
        {
            return SendOutcome::Failed {
                code: "invalid_input".to_owned(),
                detail,
            };
        }
    }

    let cred_name = account
        .get("credential")
        .and_then(Value::as_object)
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let secret = if cred_name.is_empty() {
        None
    } else {
        read_vault_secret(routes, cred_name).await
    };

    let rendered = render::render_markdown_for_channel(text, "webhook");
    let plain = render::format_outbox_text_for_channel(text, "wechat", model::disclosure_label());
    let envelope = json!({
        "schemaVersion": 1,
        "channel": "webhook",
        "thread": thread_key,
        "peer": peer,
        "idempotencyKey": marker,
        "text": plain,
        "markdown": text,
        "payload": rendered.card_json.unwrap_or(Value::Null),
    });
    let Ok(bytes) = serde_json::to_vec(&envelope) else {
        return SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail: "Failed encoding webhook JSON payload".to_owned(),
        };
    };

    let mut headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("X-Tofu-Channel".to_owned(), "webhook".to_owned()),
        ("X-Tofu-Idempotency-Key".to_owned(), marker.to_owned()),
    ];
    if let Some(ref sec) = secret {
        let sig = protocol_host::sign_webhook_payload(sec, &bytes);
        headers.push(("X-Tofu-Signature-256".to_owned(), sig));
    }

    let config_dir = routes.config_dir();
    let resp = match egress_http_request(
        "POST",
        &target_url,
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
                detail,
            };
        }
        Err(err) => {
            return SendOutcome::Unknown {
                detail: err.detail().to_owned(),
            };
        }
    };

    if matches!(resp.status, 200..=299) {
        let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or(Value::Null);
        let ext = parsed
            .get("messageId")
            .or_else(|| parsed.get("id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_i64().map(|n| n.to_string()))
            })
            .unwrap_or_default();
        return SendOutcome::Sent {
            external_id: ext,
            updated_reply: None,
        };
    }
    if matches!(resp.status, 401 | 403) {
        return SendOutcome::AuthFailed {
            detail: format!(
                "Webhook endpoint refused credentials (HTTP {})",
                resp.status
            ),
        };
    }
    if resp.status == 429 {
        let retry_ms = resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
            .map(|s| s.saturating_mul(1000).max(1000))
            .unwrap_or(5_000);
        return SendOutcome::Deferred {
            code: "rate_limited".to_owned(),
            retry_after_ms: Some(retry_ms),
            detail: "Webhook endpoint returned HTTP 429".to_owned(),
        };
    }
    if (400..500).contains(&resp.status) {
        return SendOutcome::Failed {
            code: "invalid_input".to_owned(),
            detail: format!("Webhook endpoint rejected payload (HTTP {})", resp.status),
        };
    }
    SendOutcome::Unknown {
        detail: format!("Webhook endpoint answered HTTP {}", resp.status),
    }
}

async fn resolve_webhook_candidates(
    routes: &NativeRoutes,
    owner_hint: Option<i64>,
) -> Result<Vec<(i64, Map<String, Value>)>, (u16, String)> {
    let mut candidates = Vec::new();
    if let Some(owner) = owner_hint {
        let account_key = format!("u{owner}/account/webhook");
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
            if channel != "webhook" {
                continue;
            }
            if let Ok((Some(acc), _)) = store_get_with(&routes.store, &key).await {
                candidates.push((owner, acc));
            }
        }
    }
    Ok(candidates)
}

/// Fail-closed HMAC-SHA256 verification and ingestion of an inbound generic
/// webhook JSON body (`X-Tofu-Signature-256: sha256=<hex>`).
///
/// Never fails open: an unconfigured channel or missing vault secret returns
/// HTTP 403, and a missing or invalid signature returns HTTP 401.
pub async fn handle_inbound_event(
    routes: &NativeRoutes,
    owner_hint: Option<i64>,
    headers: &HeaderMap,
    raw_body: &[u8],
) -> Result<bool, (u16, String)> {
    let candidates = resolve_webhook_candidates(routes, owner_hint).await?;
    if candidates.is_empty() {
        return Err((
            403,
            "Webhook inbound callback authentication is not configured".to_owned(),
        ));
    }

    let provided = headers
        .get("x-tofu-signature-256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    let mut any_configured_secret = false;
    let mut matched_owners = Vec::new();
    for (owner, account) in &candidates {
        let Some(cred_name) = account
            .get("credential")
            .and_then(Value::as_object)
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(secret) = read_vault_secret(routes, cred_name).await else {
            continue;
        };
        any_configured_secret = true;
        if protocol_host::verify_webhook_signature(&secret, raw_body, provided) {
            matched_owners.push(*owner);
        }
    }

    if !any_configured_secret {
        return Err((
            403,
            "Webhook inbound signing secret is not configured in credential vault".to_owned(),
        ));
    }
    if matched_owners.is_empty() {
        return Err((
            401,
            "Invalid or missing X-Tofu-Signature-256 signature".to_owned(),
        ));
    }
    if matched_owners.len() > 1 {
        return Err((
            403,
            "Ambiguous webhook inbound owner; specify owner_id".to_owned(),
        ));
    }

    let owner = matched_owners[0];
    let payload: Value = serde_json::from_slice(raw_body)
        .map_err(|_| (400, "Webhook inbound payload must be valid JSON".to_owned()))?;
    let normalized = platforms::webhook_normalize_inbound(&payload);
    let Some(inbound) = InboundMessage::from_bot_normalized("webhook", &normalized) else {
        return Ok(false);
    };
    let _ = ingest_bot_batch(routes, owner, "webhook", &[inbound], None)
        .await
        .map_err(|e| (500, e))?;
    Ok(true)
}
