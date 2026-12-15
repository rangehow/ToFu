//! Real outbound signed Webhook delivery engine.
//!
//! Subscribes to `PushHub` events, matches owner subscriptions loaded from
//! pluggable `record.*` storage (`webhooks.subscriptions.v1`) via an exact-
//! invalidation in-memory per-owner cache (zero disk I/O on the PushHub event
//! hot path), signs payloads with
//! `X-Tofu-Signature: v1=<hex hmac-sha256 of "{timestamp}.{body}">`
//! (matching `docs/contracts/HEADLESS_API.md`), enforces fail-closed SSRF
//! protection at delivery time, sends via the shared `reqwest`/`rustls`
//! transport, and persists bounded evict-only delivery receipts into pluggable
//! `record.*` storage (`webhooks.deliveries.v1`).

use crate::push::hub::PushHub;
use crate::push::PushEventEnvelope;
use crate::routes::http_client::request_bytes;
use crate::routes::webhooks::{
    list_owner_subscriptions, record_delivery_receipt, validate_public_webhook_url,
    WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE,
};
use crate::routes::{now_millis, now_seconds, random_hex, NativeRoutes};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

type HmacSha256 = Hmac<Sha256>;

/// Exact-invalidation in-memory cache of owner webhook subscriptions.
///
/// Cold reads populate from pluggable `record.*` storage once per owner (even
/// when an owner has zero subscriptions), so `PushHub` events incur zero disk
/// I/O and zero repeated storage RPCs. Any webhook CRUD mutation immediately
/// invalidates the affected owner's entry.
#[derive(Default)]
pub(crate) struct WebhookSubscriptionCache {
    by_owner: Mutex<HashMap<i64, Vec<Value>>>,
    legacy_imported: AtomicBool,
}

impl WebhookSubscriptionCache {
    pub(crate) fn get_cached(&self, owner_id: i64) -> Option<Vec<Value>> {
        self.by_owner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&owner_id)
            .cloned()
    }

    pub(crate) fn set_cached(&self, owner_id: i64, subs: Vec<Value>) {
        self.by_owner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(owner_id, subs);
    }

    pub(crate) fn invalidate_owner(&self, owner_id: i64) {
        self.by_owner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&owner_id);
    }

    pub(crate) fn claim_legacy_import_once(&self) -> bool {
        !self.legacy_imported.swap(true, Ordering::AcqRel)
    }
}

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

/// Deliver one signed webhook event to a single subscription and persist its
/// bounded evict-only receipt in pluggable `record.*` storage.
#[allow(clippy::too_many_arguments)]
pub async fn deliver_single_webhook(
    routes: &NativeRoutes,
    owner_id: i64,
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
    let owner_user_id = owner_id.to_string();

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

    record_delivery_receipt(
        routes,
        owner_id,
        &sub_id,
        &delivery_id,
        receipt.clone(),
        WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE,
    )
    .await;

    let mut public_receipt = receipt;
    if let Some(obj) = public_receipt.as_object_mut() {
        obj.remove("owner_user_id");
    }
    public_receipt
}

/// Dispatch one PushHub event to every matching active webhook subscription
/// using the exact-invalidation in-memory cache (zero hot-path disk I/O).
pub async fn dispatch_push_event_for_routes(
    routes: &Arc<NativeRoutes>,
    event: &PushEventEnvelope,
) -> usize {
    let Ok(owner_id) = event.owner_user_id.trim().parse::<i64>() else {
        return 0;
    };
    if owner_id <= 0 {
        return 0;
    }

    let subs = match routes.webhook_cache().get_cached(owner_id) {
        Some(cached) => cached,
        None => match list_owner_subscriptions(routes, owner_id).await {
            Ok(loaded) => {
                routes.webhook_cache().set_cached(owner_id, loaded.clone());
                loaded
            }
            Err(_) => return 0,
        },
    };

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
        let routes_clone = Arc::clone(routes);
        let ch = event.channel.clone();
        let tid = event.task_id.clone();
        let et = event_type.clone();
        let data = parsed.clone();
        crate::spawn_task(async move {
            let _ =
                deliver_single_webhook(&routes_clone, owner_id, &sub, &ch, &tid, &et, data, false)
                    .await;
        });
    }
    count
}

/// Attach a background webhook delivery loop bound to `routes` via weak
/// reference so the loop stops cleanly when `NativeRoutes` drops.
pub fn attach_webhook_dispatcher_for_routes(hub: &Arc<PushHub>, routes: &Arc<NativeRoutes>) {
    let (tx, mut rx) = mpsc::unbounded_channel::<PushEventEnvelope>();
    hub.register_observer(tx);
    let weak = Arc::downgrade(routes);
    crate::spawn_task(async move {
        while let Some(event) = rx.recv().await {
            let Some(routes) = weak.upgrade() else {
                break;
            };
            let _ = dispatch_push_event_for_routes(&routes, &event).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::AuthContext;
    use crate::routes::webhooks::{
        legacy_store_path_for, record_delivery_receipt, WEBHOOK_DELIVERIES_NAMESPACE,
        WEBHOOK_SUBS_NAMESPACE,
    };
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http::{HeaderMap, Method};
    use serde_json::Map;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::atomic::AtomicUsize;

    #[derive(Default)]
    struct CountingRecordStore {
        records: Mutex<BTreeMap<(String, String), (Value, i64)>>,
        list_calls: AtomicUsize,
        delete_calls: AtomicUsize,
    }

    impl CountingRecordStore {
        fn new() -> Arc<Self> {
            Arc::new(Self::default())
        }

        fn keys_in(&self, ns: &str) -> Vec<String> {
            self.records
                .lock()
                .unwrap()
                .keys()
                .filter(|(row_ns, _)| row_ns == ns)
                .map(|(_, k)| k.clone())
                .collect()
        }
    }

    impl ApiStoragePort for CountingRecordStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let key = payload.get("key").and_then(Value::as_str).unwrap_or("");
                    Ok(self
                        .records
                        .lock()
                        .unwrap()
                        .get(&(ns.to_owned(), key.to_owned()))
                        .map(|(val, ver)| json!({"key": key, "value": val, "version": ver}))
                        .unwrap_or(Value::Null))
                }
                "record.list" => {
                    self.list_calls.fetch_add(1, Ordering::SeqCst);
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let prefix = payload.get("prefix").and_then(Value::as_str).unwrap_or("");
                    let after = payload
                        .get("after_key")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let include_value = payload
                        .get("include_value")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let limit =
                        payload.get("limit").and_then(Value::as_u64).unwrap_or(1000) as usize;
                    let guard = self.records.lock().unwrap();
                    let mut rows: Vec<Value> = guard
                        .iter()
                        .filter(|((row_ns, key), _)| {
                            row_ns == ns
                                && key.starts_with(prefix)
                                && (after.is_empty() || key.as_str() > after)
                        })
                        .map(|((_, key), (val, ver))| {
                            if include_value {
                                json!({"key": key, "value": val, "version": ver})
                            } else {
                                json!({"key": key, "version": ver})
                            }
                        })
                        .collect();
                    rows.truncate(limit);
                    Ok(Value::Array(rows))
                }
                _ => Ok(Value::Null),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "record.put" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let expected = payload
                        .get("expected_version")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let val = payload.get("value").cloned().unwrap_or(Value::Null);
                    let mut guard = self.records.lock().unwrap();
                    let cur = guard
                        .get(&(ns.clone(), key.clone()))
                        .map(|(_, v)| *v)
                        .unwrap_or(0);
                    if cur != expected {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            false,
                            None,
                            None,
                        ));
                    }
                    let next = cur + 1;
                    guard.insert((ns, key.clone()), (val.clone(), next));
                    Ok(json!({"key": key, "value": val, "version": next}))
                }
                "record.delete" => {
                    self.delete_calls.fetch_add(1, Ordering::SeqCst);
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    self.records.lock().unwrap().remove(&(ns, key));
                    Ok(json!({"deleted": true}))
                }
                _ => Ok(json!({"ok": true})),
            }
        }
    }

    fn owner_ctx(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: format!("k-u{owner_id}"),
            name: format!("u{owner_id}"),
            scopes: BTreeSet::from(["webhooks".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: owner_id.to_string(),
            tenant_id: Some("default".to_owned()),
        }
    }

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

    #[tokio::test]
    async fn push_dispatch_uses_in_memory_cache_with_zero_disk_io_and_exact_crud_invalidation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());

        let event = PushEventEnvelope {
            channel: "task".to_owned(),
            task_id: "t-1".to_owned(),
            owner_user_id: "1".to_owned(),
            payload: Arc::from(r#"{"type":"task.completed"}"#),
        };

        // Cold dispatch hits record.list ONCE and caches empty owner 1 list.
        assert_eq!(dispatch_push_event_for_routes(&routes, &event).await, 0);
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);

        // 20 hot-path PushHub dispatches incur ZERO additional storage reads and ZERO disk files.
        for _ in 0..20 {
            assert_eq!(dispatch_push_event_for_routes(&routes, &event).await, 0);
        }
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);
        assert!(
            !legacy_store_path_for(&routes.config_dir()).exists(),
            "webhooks.json must never be created on disk"
        );
        assert!(
            !routes.config_dir().join("webhook_deliveries.json").exists(),
            "webhook_deliveries.json must never be created on disk"
        );

        // Owner 2 mutation does NOT invalidate owner 1's cache.
        routes.webhook_cache().invalidate_owner(2);
        assert_eq!(dispatch_push_event_for_routes(&routes, &event).await, 0);
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);

        // Seed a subscription for owner 1 and simulate exact invalidation from CRUD mutation.
        let sub_id = "wh_cached_1";
        store.records.lock().unwrap().insert(
            (
                WEBHOOK_SUBS_NAMESPACE.to_owned(),
                format!("u1/sub/{sub_id}"),
            ),
            (
                json!({
                    "id": sub_id,
                    "owner_user_id": "1",
                    "url": "https://127.0.0.1/blocked-by-ssrf",
                    "channel": "task",
                    "task_id": "*",
                    "event_types": ["task.completed"],
                    "secret": "sec",
                    "disabled": false,
                }),
                1,
            ),
        );
        routes.webhook_cache().invalidate_owner(1);

        // First dispatch after invalidation reloads once (list_calls == 2) and matches 1 sub.
        assert_eq!(dispatch_push_event_for_routes(&routes, &event).await, 1);
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 2);

        // Subsequent dispatches serve from cache again (list_calls stays 2).
        let before_hot = store.list_calls.load(Ordering::SeqCst);
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        // Deleting via HTTP route invalidates owner 1 cache immediately!
        let ctx1 = owner_ctx(1);
        let del_resp = crate::routes::webhooks::handle(
            &routes,
            &Method::DELETE,
            &format!("/api/v4/webhooks/{sub_id}"),
            None,
            &headers,
            b"",
            Some(&ctx1),
            "req-del-cache",
        )
        .await
        .unwrap();
        assert_eq!(del_resp.status(), http::StatusCode::OK);
        assert!(store.keys_in(WEBHOOK_SUBS_NAMESPACE).is_empty());

        // Next PushHub event sees 0 subscriptions after exact invalidation.
        assert_eq!(dispatch_push_event_for_routes(&routes, &event).await, 0);
        assert!(store.list_calls.load(Ordering::SeqCst) > before_hot);
    }

    #[tokio::test]
    async fn delivery_receipts_use_pluggable_storage_and_evict_oldest_beyond_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());

        for i in 1..=6 {
            let delivery_id = format!("whd_{i}");
            let receipt = json!({
                "id": delivery_id,
                "subscription_id": "wh_evict",
                "owner_user_id": "1",
                "ok": true,
                "status_code": 200,
                "seq": i,
            });
            record_delivery_receipt(&routes, 1, "wh_evict", &delivery_id, receipt, 3).await;
        }

        let remaining_keys = store.keys_in(WEBHOOK_DELIVERIES_NAMESPACE);
        assert_eq!(
            remaining_keys.len(),
            3,
            "evict-only retention must cap stored receipts to max_retained=3, got {remaining_keys:?}"
        );
        assert_eq!(
            store.delete_calls.load(Ordering::SeqCst),
            3,
            "must have evicted exactly 3 oldest receipts"
        );
        let remaining_ids: Vec<String> = {
            let guard = store.records.lock().unwrap();
            remaining_keys
                .iter()
                .map(|k| {
                    guard
                        .get(&(WEBHOOK_DELIVERIES_NAMESPACE.to_owned(), k.clone()))
                        .unwrap()
                        .0["id"]
                        .as_str()
                        .unwrap()
                        .to_owned()
                })
                .collect()
        };
        assert_eq!(remaining_ids, vec!["whd_4", "whd_5", "whd_6"]);
        assert!(
            !routes.config_dir().join("webhook_deliveries.json").exists(),
            "pluggable storage must never write webhook_deliveries.json"
        );
    }
}
