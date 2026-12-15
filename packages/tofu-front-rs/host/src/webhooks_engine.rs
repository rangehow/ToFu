//! Real outbound signed Webhook delivery engine.
//!
//! Subscribes to `PushHub` events, matches owner subscriptions in
//! `<config_dir>/webhooks.json`, signs payloads with
//! `X-Tofu-Signature: v1=<hex hmac-sha256 of "{timestamp}.{body}">`
//! (matching `docs/contracts/HEADLESS_API.md`), enforces SSRF protection at
//! delivery time, sends via the shared `reqwest`/`rustls` transport, and
//! persists delivery receipts to `<config_dir>/webhook_deliveries.json`.

use crate::push::hub::PushHub;
use crate::push::PushEventEnvelope;
use crate::routes::http_client::request_bytes;
use crate::routes::webhooks::{
    deliveries_path_for, store_path_for, stored_subs, validate_public_webhook_url,
};
use crate::routes::{now_millis, now_seconds, random_hex, update_json_file_atomic};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::mpsc;

type HmacSha256 = Hmac<Sha256>;

/// Compute `v1=<hex hmac-sha256 of "{timestamp}.{body}">`.
pub fn sign_webhook_payload(secret: &str, timestamp: u64, body: &[u8]) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts keys of any length");
    mac.update(timestamp.to_string().as_bytes());
    mac.update(b".");
    mac.update(body);
    let digest = mac.finalize().into_bytes();
    format!("v1={}", hex::encode(digest))
}

/// Extract a canonical event type from a PushHub JSON payload string.
pub fn extract_event_type(channel: &str, payload: &Value) -> String {
    for key in ["type", "event", "event_type", "kind"] {
        if let Some(val) = payload.get(key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    if let Some(inner) = payload.get("data").and_then(Value::as_object) {
        for key in ["type", "event", "kind"] {
            if let Some(val) = inner.get(key).and_then(Value::as_str) {
                let trimmed = val.trim();
                if !trimmed.is_empty() {
                    return trimmed.to_owned();
                }
            }
        }
    }
    format!("{channel}.event")
}

pub fn subscription_matches(
    sub: &Value,
    owner_user_id: &str,
    channel: &str,
    task_id: &str,
    event_type: &str,
) -> bool {
    if sub.get("disabled").and_then(Value::as_bool) == Some(true) {
        return false;
    }
    let sub_owner = match sub.get("owner_user_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    if sub_owner != owner_user_id {
        return false;
    }
    let sub_channel = sub
        .get("channel")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !sub_channel.is_empty() && sub_channel != "*" && sub_channel != channel {
        return false;
    }
    let sub_task = sub
        .get("task_id")
        .and_then(Value::as_str)
        .unwrap_or("*")
        .trim();
    if !sub_task.is_empty() && sub_task != "*" && sub_task != task_id {
        return false;
    }
    if let Some(types) = sub.get("event_types").and_then(Value::as_array) {
        if !types.is_empty() {
            let matched = types
                .iter()
                .filter_map(Value::as_str)
                .any(|et| et == "*" || et == event_type);
            if !matched {
                return false;
            }
        }
    }
    true
}

/// Deliver one signed webhook event to a single subscription and record its
/// receipt in `<config_dir>/webhook_deliveries.json`.
pub async fn deliver_single_webhook(
    config_dir: &Path,
    sub: &Value,
    channel: &str,
    task_id: &str,
    event_type: &str,
    data: Value,
    is_test: bool,
) -> Value {
    let sub_id = sub
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let url = sub
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let secret = sub
        .get("secret")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let owner_user_id = match sub.get("owner_user_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };

    let delivery_id = format!(
        "whd_{}",
        random_hex(12).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let timestamp = now_seconds() as u64;
    let started_ms = now_millis();

    let payload = json!({
        "id": delivery_id,
        "subscription_id": sub_id,
        "channel": channel,
        "task_id": task_id,
        "event_type": event_type,
        "timestamp": timestamp,
        "test": is_test,
        "data": data,
    });
    let body_bytes = serde_json::to_vec(&payload).unwrap_or_else(|_| b"{}".to_vec());
    let signature = sign_webhook_payload(&secret, timestamp, &body_bytes);

    let (ok, status_code, error_msg) = match validate_public_webhook_url(&url).await {
        Err(reason) => (false, None, Some(reason)),
        Ok(()) => {
            let headers = vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("User-Agent".to_owned(), "ToFu-Webhooks/1.0".to_owned()),
                ("X-Tofu-Timestamp".to_owned(), timestamp.to_string()),
                ("X-Tofu-Signature".to_owned(), signature),
                ("X-Tofu-Subscription-Id".to_owned(), sub_id.clone()),
                ("X-Tofu-Delivery".to_owned(), delivery_id.clone()),
                ("X-Tofu-Event".to_owned(), event_type.to_owned()),
            ];
            match request_bytes(
                "POST",
                &url,
                &headers,
                Some(body_bytes),
                15,
                false,
                64 * 1024,
            )
            .await
            {
                Ok(resp) => {
                    let is_ok = (200..300).contains(&resp.status);
                    let err = (!is_ok).then(|| format!("HTTP {}", resp.status));
                    (is_ok, Some(resp.status), err)
                }
                Err(e) => (false, None, Some(e.detail)),
            }
        }
    };

    let duration_ms = now_millis().saturating_sub(started_ms);
    let receipt = json!({
        "id": delivery_id,
        "subscription_id": sub_id,
        "owner_user_id": owner_user_id,
        "url": url,
        "channel": channel,
        "task_id": task_id,
        "event_type": event_type,
        "test": is_test,
        "ok": ok,
        "status_code": status_code,
        "error": error_msg,
        "duration_ms": duration_ms,
        "delivered_at": now_seconds(),
    });

    let deliveries_file = deliveries_path_for(config_dir);
    let receipt_clone = receipt.clone();
    let _ = crate::spawn_blocking(move || {
        let _ = update_json_file_atomic(
            &deliveries_file,
            json!({ "version": 1, "deliveries": [] }),
            false,
            |current| -> Result<(Option<Value>, ()), ()> {
                let mut entries: Vec<Value> = current
                    .get("deliveries")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                entries.push(receipt_clone);
                Ok((Some(json!({ "version": 1, "deliveries": entries })), ()))
            },
        );
    })
    .await;

    let mut public_receipt = receipt;
    if let Some(obj) = public_receipt.as_object_mut() {
        obj.remove("owner_user_id");
    }
    public_receipt
}

/// Dispatch one PushHub event to every matching active webhook subscription.
pub async fn dispatch_push_event(config_dir: &Path, event: &PushEventEnvelope) -> usize {
    let subs_file = store_path_for(config_dir);
    let subs = crate::spawn_blocking(move || {
        std::fs::read_to_string(&subs_file)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .map(|doc| stored_subs(&doc))
            .unwrap_or_default()
    })
    .await
    .unwrap_or_default();

    if subs.is_empty() {
        return 0;
    }

    let parsed: Value = serde_json::from_str(&event.payload)
        .unwrap_or_else(|_| Value::String(event.payload.to_string()));
    let event_type = extract_event_type(&event.channel, &parsed);

    let matched: Vec<Value> = subs
        .into_iter()
        .filter(|sub| {
            subscription_matches(
                sub,
                &event.owner_user_id,
                &event.channel,
                &event.task_id,
                &event_type,
            )
        })
        .collect();

    let count = matched.len();
    for sub in matched {
        let dir = config_dir.to_path_buf();
        let ch = event.channel.clone();
        let tid = event.task_id.clone();
        let et = event_type.clone();
        let data = parsed.clone();
        crate::spawn_task(async move {
            let _ = deliver_single_webhook(&dir, &sub, &ch, &tid, &et, data, false).await;
        });
    }
    count
}

/// Attach a background webhook delivery loop to `hub` reading subscriptions
/// from `config_dir`.
pub fn attach_webhook_dispatcher(hub: &Arc<PushHub>, config_dir: PathBuf) {
    let (tx, mut rx) = mpsc::unbounded_channel::<PushEventEnvelope>();
    hub.register_observer(tx);
    crate::spawn_task(async move {
        while let Some(event) = rx.recv().await {
            let _ = dispatch_push_event(&config_dir, &event).await;
        }
    });
}

/// Attach a background webhook delivery loop bound to `routes` via weak
/// reference so `config_dir()` is always resolved after all builder overrides
/// and the loop stops cleanly when `NativeRoutes` drops.
pub fn attach_webhook_dispatcher_for_routes(
    hub: &Arc<PushHub>,
    routes: &Arc<crate::routes::NativeRoutes>,
) {
    let (tx, mut rx) = mpsc::unbounded_channel::<PushEventEnvelope>();
    hub.register_observer(tx);
    let weak = Arc::downgrade(routes);
    crate::spawn_task(async move {
        while let Some(event) = rx.recv().await {
            let Some(routes) = weak.upgrade() else {
                break;
            };
            let config_dir = routes.config_dir();
            let _ = dispatch_push_event(&config_dir, &event).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hmac_signature_matches_v1_spec() {
        let sig = sign_webhook_payload("supersecret", 1_701_000_000, br#"{"ok":true}"#);
        assert!(sig.starts_with("v1="));
        assert_eq!(sig.len(), 3 + 64);
        let sig2 = sign_webhook_payload("supersecret", 1_701_000_000, br#"{"ok":true}"#);
        assert_eq!(sig, sig2);
        let sig3 = sign_webhook_payload("other", 1_701_000_000, br#"{"ok":true}"#);
        assert_ne!(sig, sig3);
    }

    #[test]
    fn matches_filters_correctly() {
        let sub = json!({
            "id": "wh_1",
            "owner_user_id": "1",
            "channel": "chat",
            "task_id": "*",
            "event_types": ["done", "approval_required"],
            "disabled": false,
        });
        assert!(subscription_matches(&sub, "1", "chat", "t1", "done"));
        assert!(!subscription_matches(&sub, "2", "chat", "t1", "done"));
        assert!(!subscription_matches(&sub, "1", "office", "t1", "done"));
        assert!(!subscription_matches(&sub, "1", "chat", "t1", "delta"));
    }
}
