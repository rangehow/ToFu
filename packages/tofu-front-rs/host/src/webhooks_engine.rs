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

use crate::push::hub::{ObserverId, PushHub};
use crate::push::PushEventEnvelope;
use crate::routes::http_client::{request_bytes, OutboundError};
use crate::routes::webhooks::{
    list_all_subscriptions, list_owner_subscriptions, record_delivery_receipt,
    validate_webhook_url_for_routes, WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE,
};
use crate::routes::{now_millis, now_seconds, random_hex, NativeRoutes, RouteStorageError};
use hmac::{Hmac, Mac};
use serde_json::{json, Value};
use sha2::Sha256;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use tofu_core_utils::resilient_http::parse_retry_after_from_map;
use tofu_storage_client::policy::LIVE_AUTHORITY_RETRY_BUDGET_SECONDS;
use tofu_storage_client::{
    transient_retry_attempt_limit, transient_retry_backoff, DEFAULT_TRANSIENT_DELAYS_S,
};
use tokio::sync::{mpsc, watch};

type HmacSha256 = Hmac<Sha256>;

/// Whether a stored webhook subscription object is currently enabled.
pub(crate) fn subscription_is_enabled(sub: &Value) -> bool {
    sub.get("disabled").and_then(Value::as_bool) != Some(true)
}

#[derive(Default)]
struct WebhookCacheState {
    epoch: u64,
    owner_epoch: HashMap<i64, u64>,
    by_owner: HashMap<i64, Vec<Value>>,
    dirty_owners: HashSet<i64>,
    all_owners_known: bool,
    hydration_failed: bool,
    observer: Option<(Weak<PushHub>, ObserverId)>,
}

impl WebhookCacheState {
    fn should_enable_observer(&self) -> bool {
        self.hydration_failed
            || !self.dirty_owners.is_empty()
            || self
                .by_owner
                .values()
                .any(|subs| subs.iter().any(subscription_is_enabled))
    }

    /// Synchronize the attached `PushHub` observer while holding `state` so
    /// concurrent enable/disable transitions cannot reorder on the hub.
    /// `PushHub.observers` is a leaf lock (never acquires `WebhookCacheState`).
    /// Returns any upgraded `Arc<PushHub>` so the caller drops it outside the lock.
    fn sync_observer(&mut self) -> Option<Arc<PushHub>> {
        let enabled = self.should_enable_observer();
        let (weak_hub, id) = self.observer.as_ref()?;
        let id = *id;
        let Some(hub) = weak_hub.upgrade() else {
            self.observer = None;
            return None;
        };
        if !hub.set_observer_enabled(id, enabled) {
            self.observer = None;
        }
        Some(hub)
    }
}

/// Exact-invalidation in-memory cache of owner webhook subscriptions and
/// demand-driven `PushHub` observer gate.
///
/// Cold reads populate from pluggable `record.*` storage once per owner (even
/// when an owner has zero subscriptions), so `PushHub` events incur zero disk
/// I/O and zero repeated storage RPCs. Any webhook CRUD mutation immediately
/// invalidates the affected owner's entry and updates the attached `PushHub`
/// observer so zero-subscription hosts leave `PushHub::has_observers() == false`.
#[derive(Default)]
pub(crate) struct WebhookSubscriptionCache {
    state: Mutex<WebhookCacheState>,
    legacy_imported: AtomicBool,
}

impl Drop for WebhookSubscriptionCache {
    fn drop(&mut self) {
        let prev = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.observer.take()
        };
        if let Some((weak_hub, id)) = prev {
            if let Some(hub) = weak_hub.upgrade() {
                hub.unregister_observer(id);
            }
        }
    }
}

impl WebhookSubscriptionCache {
    pub(crate) fn get_cached(&self, owner_id: i64) -> Option<Vec<Value>> {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(subs) = state.by_owner.get(&owner_id) {
            return Some(subs.clone());
        }
        if state.all_owners_known && !state.dirty_owners.contains(&owner_id) {
            return Some(Vec::new());
        }
        None
    }

    pub(crate) fn owner_epoch(&self, owner_id: i64) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .owner_epoch
            .get(&owner_id)
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn global_epoch(&self) -> u64 {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).epoch
    }

    pub(crate) fn is_hydrated(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.all_owners_known && !state.hydration_failed
    }

    pub(crate) fn has_attached_observer(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observer
            .as_ref()
            .is_some_and(|(weak, _)| weak.strong_count() > 0)
    }

    pub(crate) fn set_cached_if_epoch(
        &self,
        owner_id: i64,
        subs: Vec<Value>,
        expected_owner_epoch: u64,
    ) -> bool {
        let (updated, _hub) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.owner_epoch.get(&owner_id).copied().unwrap_or(0) != expected_owner_epoch {
                return false;
            }
            if subs.is_empty() && state.all_owners_known {
                state.by_owner.remove(&owner_id);
            } else {
                state.by_owner.insert(owner_id, subs);
            }
            state.dirty_owners.remove(&owner_id);
            (true, state.sync_observer())
        };
        updated
    }

    pub(crate) fn invalidate_owner(&self, owner_id: i64) {
        let _hub = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.epoch = state.epoch.saturating_add(1);
            let epoch = state.epoch;
            state.owner_epoch.insert(owner_id, epoch);
            state.by_owner.remove(&owner_id);
            state.dirty_owners.insert(owner_id);
            state.sync_observer()
        };
    }

    fn apply_hydration(&self, start_epoch: u64, all_by_owner: HashMap<i64, Vec<Value>>) {
        let _hub = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.hydration_failed = false;
            state.all_owners_known = true;

            let mut stale_owners: Vec<i64> = state
                .by_owner
                .keys()
                .chain(state.dirty_owners.iter())
                .copied()
                .filter(|owner_id| {
                    !all_by_owner.contains_key(owner_id)
                        && state.owner_epoch.get(owner_id).copied().unwrap_or(0) <= start_epoch
                })
                .collect();
            stale_owners.sort_unstable();
            stale_owners.dedup();
            for owner_id in stale_owners {
                state.by_owner.remove(&owner_id);
                state.dirty_owners.remove(&owner_id);
            }

            for (owner_id, subs) in all_by_owner {
                if state.owner_epoch.get(&owner_id).copied().unwrap_or(0) <= start_epoch {
                    if subs.is_empty() {
                        state.by_owner.remove(&owner_id);
                    } else {
                        state.by_owner.insert(owner_id, subs);
                    }
                    state.dirty_owners.remove(&owner_id);
                }
            }
            state.sync_observer()
        };
    }

    fn mark_hydration_failed(&self) {
        let _hub = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.hydration_failed = true;
            state.sync_observer()
        };
    }

    fn bind_observer(&self, hub: &Arc<PushHub>, tx: mpsc::Sender<PushEventEnvelope>) {
        let previous = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let initial_enabled = state.should_enable_observer();
            let id = hub.register_bounded_observer(tx, initial_enabled);
            state.observer.replace((Arc::downgrade(hub), id))
        };
        if let Some((old_weak, old_id)) = previous {
            if let Some(old_hub) = old_weak.upgrade() {
                old_hub.unregister_observer(old_id);
            }
        }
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
    if !subscription_is_enabled(sub) {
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

/// Parse RFC 9110 §10.2.3 `Retry-After` via the shared
/// `tofu_core_utils::resilient_http::parse_retry_after_from_map` parser.
fn parse_retry_after_delay(headers: &HashMap<String, String>, now_secs: i64) -> Option<Duration> {
    parse_retry_after_from_map(headers, now_secs)
}

/// Compute the next transient-retry delay strictly reusing
/// `tofu_storage_client::DEFAULT_TRANSIENT_DELAYS_S` (`[1.0, 2.0, 4.0]` s, 4
/// total attempts) and capping server-supplied `Retry-After` at the existing
/// `LIVE_AUTHORITY_RETRY_BUDGET_SECONDS` ceiling (zero new retry tuning knobs).
fn compute_retry_delay(
    attempt: u32,
    retry_after: Option<Duration>,
    retry_delays_s: &[f64],
) -> Option<Duration> {
    let default_s = transient_retry_backoff(attempt, retry_delays_s, false)?;
    let default_delay = Duration::from_secs_f64(default_s.max(0.0));
    let max_delay = Duration::from_secs_f64(LIVE_AUTHORITY_RETRY_BUDGET_SECONDS);
    Some(retry_after.unwrap_or(default_delay).min(max_delay))
}

fn is_transient_outbound_error(err: &OutboundError) -> bool {
    err.timed_out
        || (!err.detail.starts_with("Invalid ")
            && !err.detail.starts_with("Unsupported ")
            && !err.detail.starts_with("Response exceeded "))
}

async fn wait_for_shutdown(shutdown: &mut Option<watch::Receiver<bool>>) {
    match shutdown {
        Some(rx) => {
            if *rx.borrow() {
                return;
            }
            while rx.changed().await.is_ok() {
                if *rx.borrow() {
                    return;
                }
            }
        }
        None => std::future::pending::<()>().await,
    }
}

fn is_shutdown(shutdown: &Option<watch::Receiver<bool>>) -> bool {
    shutdown
        .as_ref()
        .is_some_and(|rx| *rx.borrow() || rx.has_changed().is_err())
}

/// Deliver one signed webhook event to a single subscription with bounded
/// transient retry on HTTP 429, 5xx, and network/timeout failures (reusing
/// `tofu_storage_client::DEFAULT_TRANSIENT_DELAYS_S` and honoring `Retry-After`),
/// and persist its bounded evict-only receipt in pluggable `record.*` storage.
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
    deliver_single_webhook_with_policy(
        routes,
        owner_id,
        sub,
        channel,
        task_id,
        event_type,
        data,
        is_test,
        &DEFAULT_TRANSIENT_DELAYS_S,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn deliver_single_webhook_with_policy(
    routes: &NativeRoutes,
    owner_id: i64,
    sub: &Value,
    channel: &str,
    task_id: &str,
    event_type: &str,
    data: Value,
    is_test: bool,
    retry_delays_s: &[f64],
    mut shutdown: Option<watch::Receiver<bool>>,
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
    let headers = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("User-Agent".to_owned(), "ToFu-Webhooks/1.0".to_owned()),
        ("X-Tofu-Timestamp".to_owned(), timestamp.to_string()),
        ("X-Tofu-Signature".to_owned(), signature),
        ("X-Tofu-Subscription-Id".to_owned(), sub_id.clone()),
        ("X-Tofu-Delivery".to_owned(), delivery_id.clone()),
        ("X-Tofu-Event".to_owned(), event_type.to_owned()),
    ];

    let max_attempts = transient_retry_attempt_limit(retry_delays_s).max(1);
    let mut ok = false;
    let mut status_code: Option<u16> = None;
    let mut error_msg: Option<String> = None;
    let mut attempts: u32 = 0;
    let mut cancelled = false;

    for attempt in 0..max_attempts {
        if is_shutdown(&shutdown) {
            cancelled = true;
            error_msg = Some("Webhook delivery cancelled during shutdown".to_owned());
            break;
        }
        attempts = attempt + 1;

        // Re-validate fail-closed SSRF rules on every physical attempt.
        let validation = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => {
                cancelled = true;
                error_msg = Some("Webhook delivery cancelled during shutdown".to_owned());
                break;
            }
            res = validate_webhook_url_for_routes(routes, &url) => res,
        };
        if let Err(reason) = validation {
            status_code = None;
            error_msg = Some(reason);
            break;
        }

        let response = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => {
                cancelled = true;
                error_msg = Some("Webhook delivery cancelled during shutdown".to_owned());
                break;
            }
            res = request_bytes(
                "POST",
                &url,
                &headers,
                Some(body_bytes.clone()),
                15,
                false,
                64 * 1024,
            ) => res,
        };

        let retry_after = match response {
            Ok(resp) if (200..300).contains(&resp.status) => {
                ok = true;
                status_code = Some(resp.status);
                error_msg = None;
                break;
            }
            Ok(resp) => {
                status_code = Some(resp.status);
                error_msg = Some(format!("HTTP {}", resp.status));
                let transient = resp.status == 429 || (500..600).contains(&resp.status);
                if !transient {
                    break;
                }
                parse_retry_after_delay(&resp.headers, now_seconds() as i64)
            }
            Err(err) => {
                status_code = None;
                let transient = is_transient_outbound_error(&err);
                error_msg = Some(err.detail);
                if !transient {
                    break;
                }
                None
            }
        };

        let Some(delay) = compute_retry_delay(attempt, retry_after, retry_delays_s) else {
            break;
        };
        if !delay.is_zero() {
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => {
                    cancelled = true;
                    error_msg = Some("Webhook delivery cancelled during shutdown".to_owned());
                    break;
                }
                _ = tokio::time::sleep(delay) => {}
            }
        }
    }

    if !ok && !cancelled {
        eprintln!(
            "[Webhooks] delivery_failed owner={owner_id} sub_id={sub_id} delivery_id={delivery_id} event={event_type} attempts={attempts} status={:?} error={}",
            status_code,
            error_msg.as_deref().unwrap_or("")
        );
    }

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
        "attempts": attempts,
        "duration_ms": duration_ms,
        "delivered_at": now_seconds(),
    });

    if !cancelled {
        record_delivery_receipt(
            routes,
            owner_id,
            &sub_id,
            &delivery_id,
            receipt.clone(),
            WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE,
        )
        .await;
    }

    let mut public_receipt = receipt;
    if let Some(obj) = public_receipt.as_object_mut() {
        obj.remove("owner_user_id");
    }
    public_receipt
}

fn spawn_matching_deliveries(
    routes: &Arc<NativeRoutes>,
    owner_id: i64,
    subs: Vec<Value>,
    event: &PushEventEnvelope,
    shutdown: Option<&watch::Receiver<bool>>,
) -> usize {
    if subs.is_empty() {
        return 0;
    }
    let parsed: Value = serde_json::from_str(&event.payload)
        .unwrap_or_else(|_| Value::String(event.payload.to_string()));
    let event_type = extract_event_type(&event.channel, &parsed);
    let owner_str = event.owner_user_id.trim();

    let matched: Vec<Value> = subs
        .into_iter()
        .filter(|sub| {
            subscription_matches(sub, owner_str, &event.channel, &event.task_id, &event_type)
        })
        .collect();

    let count = matched.len();
    for sub in matched {
        let routes_clone = Arc::clone(routes);
        let ch = event.channel.clone();
        let tid = event.task_id.clone();
        let et = event_type.clone();
        let data = parsed.clone();
        let shutdown_clone = shutdown.cloned();
        crate::spawn_task(async move {
            let _ = deliver_single_webhook_with_policy(
                &routes_clone,
                owner_id,
                &sub,
                &ch,
                &tid,
                &et,
                data,
                false,
                &DEFAULT_TRANSIENT_DELAYS_S,
                shutdown_clone,
            )
            .await;
        });
    }
    count
}

/// Dispatch one PushHub event to every matching active webhook subscription
/// using the exact-invalidation in-memory cache (zero hot-path disk I/O).
pub async fn dispatch_push_event_for_routes(
    routes: &Arc<NativeRoutes>,
    event: &PushEventEnvelope,
) -> usize {
    dispatch_push_event_inner(routes, event, None).await
}

async fn dispatch_push_event_inner(
    routes: &Arc<NativeRoutes>,
    event: &PushEventEnvelope,
    mut shutdown: Option<watch::Receiver<bool>>,
) -> usize {
    let Ok(owner_id) = event.owner_user_id.trim().parse::<i64>() else {
        return 0;
    };
    if owner_id <= 0 {
        return 0;
    }

    let subs = match routes.webhook_cache().get_cached(owner_id) {
        Some(cached) => cached,
        None => {
            let start_epoch = routes.webhook_cache().owner_epoch(owner_id);
            let loaded_res = tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => return 0,
                res = list_owner_subscriptions(routes, owner_id) => res,
            };
            match loaded_res {
                Ok(loaded) => {
                    routes.webhook_cache().set_cached_if_epoch(
                        owner_id,
                        loaded.clone(),
                        start_epoch,
                    );
                    loaded
                }
                Err(err) => {
                    eprintln!(
                        "[Webhooks] subscription_load_failed owner={owner_id} channel={} task={} code={} retryable={} detail={}",
                        event.channel, event.task_id, err.code, err.retryable, err.message
                    );
                    return 0;
                }
            }
        }
    };

    spawn_matching_deliveries(routes, owner_id, subs, event, shutdown.as_ref())
}

pub(crate) async fn hydrate_webhook_subscriptions_once(
    routes: &NativeRoutes,
) -> Result<(), RouteStorageError> {
    let start_epoch = routes.webhook_cache().global_epoch();
    match list_all_subscriptions(routes).await {
        Ok(all_by_owner) => {
            routes
                .webhook_cache()
                .apply_hydration(start_epoch, all_by_owner);
            Ok(())
        }
        Err(err) => {
            routes.webhook_cache().mark_hydration_failed();
            Err(err)
        }
    }
}

/// Refresh cache and observer activation after a subscription is disabled or
/// deleted so `PushHub::has_observers()` returns `false` as soon as the last
/// enabled subscription across all owners is removed/disabled.
pub(crate) async fn refresh_owner_after_deactivation(routes: &NativeRoutes, owner_id: i64) {
    if !routes.webhook_cache().is_hydrated() {
        if let Err(err) = hydrate_webhook_subscriptions_once(routes).await {
            eprintln!(
                "[Webhooks] deactivation_hydration_failed owner={owner_id} code={} retryable={} detail={}",
                err.code, err.retryable, err.message
            );
        }
        return;
    }
    let start_epoch = routes.webhook_cache().owner_epoch(owner_id);
    match list_owner_subscriptions(routes, owner_id).await {
        Ok(loaded) => {
            routes
                .webhook_cache()
                .set_cached_if_epoch(owner_id, loaded, start_epoch);
        }
        Err(err) => {
            eprintln!(
                "[Webhooks] deactivation_refresh_failed owner={owner_id} code={} retryable={} detail={}",
                err.code, err.retryable, err.message
            );
        }
    }
}

async fn run_startup_hydration(weak: Weak<NativeRoutes>, mut shutdown_rx: watch::Receiver<bool>) {
    let mut attempt: u32 = 0;
    loop {
        if *shutdown_rx.borrow() {
            return;
        }
        let Some(routes) = weak.upgrade() else {
            return;
        };
        // Storage readiness gate: startup/restart during native storage boot
        // waits for the authority instead of burning retry attempts and
        // logging `startup_hydration_failed` for a still-opening authority.
        {
            let mut shutdown = Some(shutdown_rx.clone());
            tokio::select! {
                biased;
                _ = wait_for_shutdown(&mut shutdown) => return,
                _ = routes.wait_for_storage_ready() => {}
            }
        }
        let mut shutdown = Some(shutdown_rx.clone());
        let res = tokio::select! {
            biased;
            _ = wait_for_shutdown(&mut shutdown) => return,
            r = hydrate_webhook_subscriptions_once(&routes) => r,
        };
        drop(routes);
        match res {
            Ok(()) => return,
            Err(err) => {
                eprintln!(
                    "[Webhooks] startup_hydration_failed attempt={} code={} retryable={} detail={}",
                    attempt + 1,
                    err.code,
                    err.retryable,
                    err.message
                );
                if !err.retryable {
                    return;
                }
                let Some(delay_s) =
                    transient_retry_backoff(attempt, &DEFAULT_TRANSIENT_DELAYS_S, false)
                else {
                    return;
                };
                attempt = attempt.saturating_add(1);
                tokio::select! {
                    biased;
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            return;
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_secs_f64(delay_s)) => {}
                }
            }
        }
    }
}

/// Attach a demand-driven, bounded background webhook delivery loop bound to
/// `routes` via weak reference so the loop and any in-flight retries stop
/// cleanly when `NativeRoutes` drops or `PushHub::close_for_shutdown` runs.
///
/// Reuses `TOFU_PUSH_EVENT_QUEUE_CAPACITY` via
/// `push::client::resolve_event_queue_capacity` (the existing `retention`
/// transport queue bound; no new tuning constants or env vars).
pub fn attach_webhook_dispatcher_for_routes(hub: &Arc<PushHub>, routes: &Arc<NativeRoutes>) {
    // The host starts serving while the initial subscription read runs.
    drop(start_webhook_dispatcher(hub, routes));
}

fn start_webhook_dispatcher(
    hub: &Arc<PushHub>,
    routes: &Arc<NativeRoutes>,
) -> tokio::task::JoinHandle<()> {
    let capacity = crate::push::client::resolve_event_queue_capacity(
        std::env::var("TOFU_PUSH_EVENT_QUEUE_CAPACITY")
            .ok()
            .as_deref(),
    );
    attach_webhook_dispatcher_with_capacity(hub, routes, capacity)
}

fn attach_webhook_dispatcher_with_capacity(
    hub: &Arc<PushHub>,
    routes: &Arc<NativeRoutes>,
    capacity: usize,
) -> tokio::task::JoinHandle<()> {
    let (tx, mut rx) = mpsc::channel::<PushEventEnvelope>(capacity.max(1));
    routes.webhook_cache().bind_observer(hub, tx);

    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let startup = crate::spawn_task(run_startup_hydration(
        Arc::downgrade(routes),
        shutdown_rx.clone(),
    ));

    let weak = Arc::downgrade(routes);
    crate::spawn_task(async move {
        while let Some(event) = rx.recv().await {
            let Some(routes) = weak.upgrade() else {
                break;
            };
            let Ok(owner_id) = event.owner_user_id.trim().parse::<i64>() else {
                continue;
            };
            if owner_id <= 0 {
                continue;
            }
            if let Some(subs) = routes.webhook_cache().get_cached(owner_id) {
                let _ =
                    spawn_matching_deliveries(&routes, owner_id, subs, &event, Some(&shutdown_rx));
            } else {
                // Offload cold storage loads so a slow or blocked owner read
                // never stalls draining events for other owners.
                let routes_clone = Arc::clone(&routes);
                let shutdown_clone = shutdown_rx.clone();
                crate::spawn_task(async move {
                    let _ = dispatch_push_event_inner(&routes_clone, &event, Some(shutdown_clone))
                        .await;
                });
            }
        }
        let _ = shutdown_tx.send(true);
    });
    startup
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

    async fn read_resp_json(resp: http::Response<crate::BoxBody>) -> Value {
        use http_body_util::BodyExt;
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn json_headers() -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            http::HeaderValue::from_static("application/json"),
        );
        headers
    }

    async fn spawn_webhook_receiver(
        responses: Vec<(u16, Option<&'static str>)>,
    ) -> (
        String,
        Arc<Mutex<Vec<(HashMap<String, String>, Vec<u8>, std::time::Instant)>>>,
        Arc<tokio::sync::Notify>,
    ) {
        use bytes::Bytes;
        use http_body_util::{BodyExt, Full};
        use hyper::server::conn::http1;
        use hyper::service::service_fn;
        use hyper_util::rt::TokioIo;
        use std::convert::Infallible;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let notify = Arc::new(tokio::sync::Notify::new());
        let seq = Arc::new(AtomicUsize::new(0));
        let script = Arc::new(responses);

        let seen_srv = Arc::clone(&seen);
        let notify_srv = Arc::clone(&notify);
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                let seen_c = Arc::clone(&seen_srv);
                let notify_c = Arc::clone(&notify_srv);
                let seq_c = Arc::clone(&seq);
                let script_c = Arc::clone(&script);
                tokio::spawn(async move {
                    let svc = service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                        let seen_r = Arc::clone(&seen_c);
                        let notify_r = Arc::clone(&notify_c);
                        let seq_r = Arc::clone(&seq_c);
                        let script_r = Arc::clone(&script_c);
                        async move {
                            let mut hdrs = HashMap::new();
                            for (k, v) in req.headers() {
                                if let Ok(vs) = v.to_str() {
                                    hdrs.insert(k.as_str().to_ascii_lowercase(), vs.to_owned());
                                }
                            }
                            let body = req
                                .into_body()
                                .collect()
                                .await
                                .map(|c| c.to_bytes().to_vec())
                                .unwrap_or_default();
                            seen_r
                                .lock()
                                .unwrap()
                                .push((hdrs, body, std::time::Instant::now()));
                            notify_r.notify_one();
                            let idx = seq_r.fetch_add(1, Ordering::SeqCst);
                            let (status, retry_after) = script_r
                                .get(idx)
                                .copied()
                                .or_else(|| script_r.last().copied())
                                .unwrap_or((200, None));
                            let mut builder = hyper::Response::builder().status(status);
                            if let Some(ra) = retry_after {
                                builder = builder.header("retry-after", ra);
                            }
                            Ok::<_, Infallible>(
                                builder
                                    .body(Full::new(Bytes::from_static(b"{\"ok\":true}")))
                                    .unwrap(),
                            )
                        }
                    });
                    let _ = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), svc)
                        .await;
                });
            }
        });
        (format!("http://{addr}/hook"), seen, notify)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn observer_gate_tracks_zero_create_disable_delete_and_multi_owner_lifecycle() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let hub = Arc::new(PushHub::new());
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path())
            .with_test_webhook_loopback();
        let startup = start_webhook_dispatcher(&hub, &routes);

        // Immediately and after hydration with 0 subscriptions, observer stays disabled.
        assert!(!hub.has_observers());
        startup.await.unwrap();
        assert!(!hub.has_observers());
        let built = AtomicUsize::new(0);
        hub.deliver_lazy("task", "t-0", "1", None, || {
            built.fetch_add(1, Ordering::SeqCst);
            Arc::from(r#"{"type":"task.completed"}"#)
        });
        assert_eq!(built.load(Ordering::SeqCst), 0);

        let (hook_url, seen, notify) = spawn_webhook_receiver(vec![(200, None)]).await;
        let headers = json_headers();
        let ctx1 = owner_ctx(1);
        let ctx2 = owner_ctx(2);

        // Creating owner 1 subscription flips observer true synchronously and delivers.
        let body = serde_json::to_vec(&json!({
            "url": hook_url,
            "channel": "task",
            "event_types": ["task.completed"],
        }))
        .unwrap();
        let resp1 = crate::routes::webhooks::handle(
            &routes,
            &Method::POST,
            "/api/v4/webhooks",
            None,
            &headers,
            &body,
            Some(&ctx1),
            "req-c1",
        )
        .await
        .unwrap();
        assert_eq!(resp1.status(), http::StatusCode::CREATED);
        let sub1 = read_resp_json(resp1).await["data"]["subscription"].clone();
        let sub1_id = sub1["id"].as_str().unwrap().to_owned();
        let sub1_secret = sub1["secret"].as_str().unwrap().to_owned();
        assert!(hub.has_observers());

        hub.deliver_lazy("task", "t-1", "1", None, || {
            built.fetch_add(1, Ordering::SeqCst);
            Arc::from(r#"{"type":"task.completed"}"#)
        });
        assert_eq!(built.load(Ordering::SeqCst), 1);
        tokio::time::timeout(Duration::from_secs(5), async {
            while seen.lock().unwrap().is_empty() {
                notify.notified().await;
            }
        })
        .await
        .expect("webhook delivered");
        {
            let guard = seen.lock().unwrap();
            let (hdrs, raw, _) = &guard[0];
            let ts: u64 = hdrs["x-tofu-timestamp"].parse().unwrap();
            assert_eq!(
                hdrs["x-tofu-signature"],
                sign_webhook_payload(&sub1_secret, ts, raw)
            );
        }

        // Owner 2 creates a subscription; deleting owner 1 keeps observer active.
        let resp2 = crate::routes::webhooks::handle(
            &routes,
            &Method::POST,
            "/api/v4/webhooks",
            None,
            &headers,
            &body,
            Some(&ctx2),
            "req-c2",
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), http::StatusCode::CREATED);
        let sub2_id = read_resp_json(resp2).await["data"]["subscription"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(hub.has_observers());

        let del1 = crate::routes::webhooks::handle(
            &routes,
            &Method::DELETE,
            &format!("/api/v4/webhooks/{sub1_id}"),
            None,
            &headers,
            b"",
            Some(&ctx1),
            "req-d1",
        )
        .await
        .unwrap();
        assert_eq!(del1.status(), http::StatusCode::OK);
        assert!(hub.has_observers(), "owner 2 still has an active webhook");

        // Disabling owner 2's subscription (last active) flips observer false.
        let patch_off = crate::routes::webhooks::handle(
            &routes,
            &Method::PATCH,
            &format!("/api/v4/webhooks/{sub2_id}"),
            None,
            &headers,
            br#"{"disabled":true}"#,
            Some(&ctx2),
            "req-p2-off",
        )
        .await
        .unwrap();
        assert_eq!(patch_off.status(), http::StatusCode::OK);
        assert!(!hub.has_observers());
        hub.deliver_lazy("task", "t-2", "2", None, || {
            built.fetch_add(1, Ordering::SeqCst);
            Arc::from(r#"{"type":"task.completed"}"#)
        });
        assert_eq!(built.load(Ordering::SeqCst), 1);

        // Re-enabling flips true; deleting the last flips false.
        let patch_on = crate::routes::webhooks::handle(
            &routes,
            &Method::PATCH,
            &format!("/api/v4/webhooks/{sub2_id}"),
            None,
            &headers,
            br#"{"disabled":false}"#,
            Some(&ctx2),
            "req-p2-on",
        )
        .await
        .unwrap();
        assert_eq!(patch_on.status(), http::StatusCode::OK);
        assert!(hub.has_observers());

        let del2 = crate::routes::webhooks::handle(
            &routes,
            &Method::DELETE,
            &format!("/api/v4/webhooks/{sub2_id}"),
            None,
            &headers,
            b"",
            Some(&ctx2),
            "req-d2",
        )
        .await
        .unwrap();
        assert_eq!(del2.status(), http::StatusCode::OK);
        assert!(!hub.has_observers());
    }

    #[tokio::test]
    async fn startup_hydration_enables_for_preseeded_active_and_not_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        store.records.lock().unwrap().insert(
            (
                WEBHOOK_SUBS_NAMESPACE.to_owned(),
                "u3/sub/wh_off".to_owned(),
            ),
            (
                json!({
                    "id": "wh_off",
                    "owner_user_id": "3",
                    "url": "https://example.com/hook",
                    "channel": "task",
                    "disabled": true,
                }),
                1,
            ),
        );
        let hub = Arc::new(PushHub::new());
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());
        start_webhook_dispatcher(&hub, &routes).await.unwrap();
        assert!(!hub.has_observers());
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);

        // Seed active sub on a fresh hub/routes and confirm hydration flips it true.
        store.records.lock().unwrap().insert(
            (WEBHOOK_SUBS_NAMESPACE.to_owned(), "u4/sub/wh_on".to_owned()),
            (
                json!({
                    "id": "wh_on",
                    "owner_user_id": "4",
                    "url": "https://example.com/hook",
                    "channel": "task",
                    "disabled": false,
                }),
                1,
            ),
        );
        let hub2 = Arc::new(PushHub::new());
        let routes2 = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());
        start_webhook_dispatcher(&hub2, &routes2).await.unwrap();
        assert!(hub2.has_observers());
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 2);

        // Dropping routes immediately unregisters the observer from the hub.
        drop(routes2);
        assert!(!hub2.has_observers());
    }

    #[tokio::test]
    async fn startup_hydration_waits_for_storage_readiness_gate() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let hub = Arc::new(PushHub::new());
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path())
            .with_storage_readiness_gate();
        let handle = start_webhook_dispatcher(&hub, &routes);

        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
        assert_eq!(
            store.list_calls.load(Ordering::SeqCst),
            0,
            "startup hydration must not read subscriptions before storage is ready"
        );
        assert!(!handle.is_finished());

        routes.mark_storage_ready();
        tokio::time::timeout(std::time::Duration::from_secs(2), handle)
            .await
            .expect("startup hydration completes after the storage gate opens")
            .unwrap();
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn bounded_dispatcher_drops_overflow_without_blocking() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let hub = Arc::new(PushHub::new());
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());
        attach_webhook_dispatcher_with_capacity(&hub, &routes, 2)
            .await
            .unwrap();
        routes.webhook_cache().invalidate_owner(1);
        assert!(hub.has_observers());

        for i in 0..6 {
            hub.deliver(
                "task",
                &format!("t-{i}"),
                "1",
                None,
                Arc::from(r#"{"type":"task.completed"}"#),
            );
        }
        assert_eq!(hub.observer_dropped_count(), 4);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cold_storage_load_does_not_stall_cached_owner_dispatch() {
        struct BlockingOwnerStore {
            inner: Arc<CountingRecordStore>,
            blocked_owner: i64,
            started: Arc<tokio::sync::Notify>,
            release_rx: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        }

        impl ApiStoragePort for BlockingOwnerStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.list"
                    && payload.get("namespace").and_then(Value::as_str)
                        == Some(WEBHOOK_SUBS_NAMESPACE)
                    && payload.get("user_id").and_then(Value::as_i64) == Some(self.blocked_owner)
                {
                    if let Some(rx) = self.release_rx.lock().unwrap().take() {
                        self.started.notify_one();
                        let _ = rx.recv_timeout(Duration::from_secs(5));
                    }
                }
                self.inner.query(operation, payload)
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.inner.command(operation, payload, command_id)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let inner = CountingRecordStore::new();
        let (hook_url, seen, delivered) = spawn_webhook_receiver(vec![(200, None)]).await;
        inner.records.lock().unwrap().insert(
            (WEBHOOK_SUBS_NAMESPACE.to_owned(), "u2/sub/wh_2".to_owned()),
            (
                json!({
                    "id": "wh_2",
                    "owner_user_id": "2",
                    "url": hook_url,
                    "channel": "task",
                    "task_id": "*",
                    "event_types": ["task.completed"],
                    "secret": "sec-2",
                    "disabled": false,
                }),
                1,
            ),
        );
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let started = Arc::new(tokio::sync::Notify::new());
        let store = Arc::new(BlockingOwnerStore {
            inner: Arc::clone(&inner),
            blocked_owner: 1,
            started: Arc::clone(&started),
            release_rx: Mutex::new(Some(release_rx)),
        });
        let hub = Arc::new(PushHub::new());
        let routes = NativeRoutes::with_store(store as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path())
            .with_test_webhook_loopback();
        start_webhook_dispatcher(&hub, &routes).await.unwrap();
        // Force owner 1 to perform a cold (blocked) lookup while owner 2 stays cached.
        routes.webhook_cache().invalidate_owner(1);

        hub.deliver(
            "task",
            "t-slow",
            "1",
            None,
            Arc::from(r#"{"type":"task.completed"}"#),
        );
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("owner 1 cold load entered blocking store");

        // Owner 2 must still deliver promptly while owner 1 is blocked.
        hub.deliver(
            "task",
            "t-fast",
            "2",
            None,
            Arc::from(r#"{"type":"task.completed"}"#),
        );
        tokio::time::timeout(Duration::from_secs(2), async {
            while seen.lock().unwrap().is_empty() {
                delivered.notified().await;
            }
        })
        .await
        .expect("cached owner 2 delivered without stalling on owner 1 cold load");
        let _ = release_tx.send(());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deliver_single_webhook_retries_429_and_503_honoring_retry_after() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let routes = NativeRoutes::with_store(store as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path())
            .with_test_webhook_loopback();

        let (url, seen, _) =
            spawn_webhook_receiver(vec![(429, Some("1")), (503, Some("0")), (200, None)]).await;
        let sub = json!({
            "id": "wh_retry",
            "owner_user_id": "1",
            "url": url,
            "secret": "sec-retry",
            "disabled": false,
        });
        let receipt = deliver_single_webhook(
            &routes,
            1,
            &sub,
            "task",
            "t-retry",
            "task.completed",
            json!({"ok": true}),
            false,
        )
        .await;
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["status_code"], 200);
        assert_eq!(receipt["attempts"], 3);

        let guard = seen.lock().unwrap();
        assert_eq!(guard.len(), 3);
        let wait_after_429 = guard[1].2.saturating_duration_since(guard[0].2);
        assert!(
            wait_after_429 >= Duration::from_millis(900),
            "expected Retry-After: 1 to delay retry, got {wait_after_429:?}"
        );
        // Same delivery idempotency ID across retries.
        assert_eq!(guard[0].0["x-tofu-delivery"], guard[1].0["x-tofu-delivery"]);
        assert_eq!(guard[1].0["x-tofu-delivery"], guard[2].0["x-tofu-delivery"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deliver_single_webhook_does_not_retry_permanent_400() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let routes = NativeRoutes::with_store(store as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path())
            .with_test_webhook_loopback();

        let (url, seen, _) = spawn_webhook_receiver(vec![(400, Some("0"))]).await;
        let sub = json!({
            "id": "wh_perm",
            "owner_user_id": "1",
            "url": url,
            "secret": "sec-perm",
            "disabled": false,
        });
        let receipt = deliver_single_webhook(
            &routes,
            1,
            &sub,
            "task",
            "t-400",
            "task.completed",
            json!({}),
            false,
        )
        .await;
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["status_code"], 400);
        assert_eq!(receipt["attempts"], 1);
        assert_eq!(seen.lock().unwrap().len(), 1);
    }

    #[test]
    fn retry_policy_reuses_default_transient_schedule_and_parses_retry_after() {
        assert_eq!(
            compute_retry_delay(0, None, &DEFAULT_TRANSIENT_DELAYS_S),
            Some(Duration::from_secs(1))
        );
        assert_eq!(
            compute_retry_delay(1, None, &DEFAULT_TRANSIENT_DELAYS_S),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            compute_retry_delay(2, None, &DEFAULT_TRANSIENT_DELAYS_S),
            Some(Duration::from_secs(4))
        );
        assert_eq!(
            compute_retry_delay(3, None, &DEFAULT_TRANSIENT_DELAYS_S),
            None
        );
        assert_eq!(
            compute_retry_delay(
                0,
                Some(Duration::from_secs(999_999)),
                &DEFAULT_TRANSIENT_DELAYS_S
            ),
            Some(Duration::from_secs_f64(LIVE_AUTHORITY_RETRY_BUDGET_SECONDS))
        );

        let mut hdrs = HashMap::new();
        hdrs.insert("retry-after".to_owned(), "7".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_secs(7))
        );
        hdrs.insert(
            "retry-after".to_owned(),
            "Sun, 06 Nov 1994 08:49:47 GMT".to_owned(),
        );
        let base = crate::static_http::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        assert_eq!(
            parse_retry_after_delay(&hdrs, base),
            Some(Duration::from_secs(10))
        );
        hdrs.insert("retry-after".to_owned(), "garbage".to_owned());
        assert_eq!(parse_retry_after_delay(&hdrs, 100), None);
    }

    #[test]
    fn parse_retry_after_delay_matches_canonical_rate_limit_parser() {
        let mut hdrs = HashMap::new();
        hdrs.insert("retry-after".to_owned(), "  1.5  ".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_millis(1_500))
        );

        hdrs.clear();
        hdrs.insert("Retry-After".to_owned(), "0.5".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_millis(500))
        );

        let base = crate::static_http::parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT").unwrap();
        hdrs.clear();
        hdrs.insert(
            "retry-after".to_owned(),
            "Sun, 06 Nov 1994 08:49:47 UTC".to_owned(),
        );
        assert_eq!(
            parse_retry_after_delay(&hdrs, base),
            Some(Duration::from_secs(10))
        );
        hdrs.insert(
            "retry-after".to_owned(),
            "Sun, 06 Nov 1994 08:49:27 GMT".to_owned(),
        );
        assert_eq!(parse_retry_after_delay(&hdrs, base), Some(Duration::ZERO));

        hdrs.insert("retry-after".to_owned(), u64::MAX.to_string());
        assert_eq!(
            parse_retry_after_delay(&hdrs, 100),
            Some(Duration::from_secs(u64::MAX))
        );
        hdrs.insert("retry-after".to_owned(), "7".to_owned());
        assert_eq!(
            parse_retry_after_delay(&hdrs, i64::MAX),
            Some(Duration::from_secs(7))
        );

        for invalid in ["", "   ", "-5", "NaN", "inf"] {
            hdrs.insert("retry-after".to_owned(), invalid.to_owned());
            assert_eq!(
                parse_retry_after_delay(&hdrs, 100),
                None,
                "expected None for Retry-After={invalid:?}"
            );
        }
    }

    #[tokio::test]
    async fn deliver_single_webhook_retries_network_error_up_to_schedule_bound() {
        let tmp = tempfile::tempdir().unwrap();
        let store = CountingRecordStore::new();
        let routes = NativeRoutes::with_store(store as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path())
            .with_test_webhook_loopback();
        let unused = tokio::net::TcpSocket::new_v4().unwrap();
        unused.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let port = unused.local_addr().unwrap().port();

        let sub = json!({
            "id": "wh_net",
            "owner_user_id": "1",
            "url": format!("http://127.0.0.1:{port}/hook"),
            "secret": "sec-net",
            "disabled": false,
        });
        let receipt = deliver_single_webhook_with_policy(
            &routes,
            1,
            &sub,
            "task",
            "t-net",
            "task.completed",
            json!({}),
            false,
            &[0.01, 0.01],
            None,
        )
        .await;
        assert_eq!(receipt["ok"], false);
        assert_eq!(receipt["status_code"], Value::Null);
        assert_eq!(receipt["attempts"], 3);
    }
}
