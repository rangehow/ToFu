//! Native Rust handlers for webhook subscription CRUD, signed test delivery,
//! and delivery receipt inspection routes:
//! - `GET` / `HEAD` `/api/v4/webhooks`
//! - `POST` `/api/v4/webhooks`
//! - `PATCH` `/api/v4/webhooks/{sub_id}`
//! - `DELETE` `/api/v4/webhooks/{sub_id}`
//! - `POST` `/api/v4/webhooks/{sub_id}/test`
//! - `GET` / `HEAD` `/api/v4/webhooks/{sub_id}/deliveries`

use crate::auth::AuthContext;
use crate::routes::{
    now_millis, now_seconds, optional_str, parse_json_body, percent_decode_segment, query_param,
    random_hex, read_json_file_bounded, require_owner_id, require_str, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_storage_problem, v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::webhooks_engine::deliver_single_webhook;
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Pluggable storage namespace for owner webhook subscriptions (`record.*`).
pub(crate) const WEBHOOK_SUBS_NAMESPACE: &str = "webhooks.subscriptions.v1";
/// Pluggable storage namespace for bounded evict-only webhook delivery receipts (`record.*`).
pub(crate) const WEBHOOK_DELIVERIES_NAMESPACE: &str = "webhooks.deliveries.v1";
/// Matches the `record.list` single-page storage protocol ceiling (evict-only retention bound).
pub(crate) const WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE: usize = 1000;

static DELIVERY_KEY_SEQ: AtomicU64 = AtomicU64::new(0);

enum WebhookRoute {
    List,
    Create,
    Update(String),
    Delete(String),
    Test(String),
    Deliveries(String),
}

fn match_route(method: &Method, path: &str) -> Option<WebhookRoute> {
    if path == "/api/v4/webhooks" {
        if matches!(method, &Method::GET | &Method::HEAD) {
            return Some(WebhookRoute::List);
        }
        if *method == Method::POST {
            return Some(WebhookRoute::Create);
        }
        return None;
    }
    let rest = path.strip_prefix("/api/v4/webhooks/")?;
    if let Some(raw_id) = rest.strip_suffix("/test") {
        if *method == Method::POST && !raw_id.is_empty() && !raw_id.contains('/') {
            let sub_id = percent_decode_segment(raw_id)?;
            return Some(WebhookRoute::Test(sub_id));
        }
        return None;
    }
    if let Some(raw_id) = rest.strip_suffix("/deliveries") {
        if matches!(method, &Method::GET | &Method::HEAD)
            && !raw_id.is_empty()
            && !raw_id.contains('/')
        {
            let sub_id = percent_decode_segment(raw_id)?;
            return Some(WebhookRoute::Deliveries(sub_id));
        }
        return None;
    }
    if !rest.is_empty() && !rest.contains('/') {
        let sub_id = percent_decode_segment(rest)?;
        if *method == Method::DELETE {
            return Some(WebhookRoute::Delete(sub_id));
        }
        if *method == Method::PATCH {
            return Some(WebhookRoute::Update(sub_id));
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(
        match_route(method, path),
        Some(
            WebhookRoute::Create
                | WebhookRoute::Update(_)
                | WebhookRoute::Delete(_)
                | WebhookRoute::Test(_)
        )
    )
}

pub(crate) fn legacy_store_path_for(config_dir: &Path) -> PathBuf {
    config_dir.join("webhooks.json")
}

pub(crate) fn sub_record_key(owner_id: i64, sub_id: &str) -> String {
    format!("u{owner_id}/sub/{sub_id}")
}

pub(crate) fn sub_owner_prefix(owner_id: i64) -> String {
    format!("u{owner_id}/sub/")
}

pub(crate) fn delivery_sub_prefix(owner_id: i64, sub_id: &str) -> String {
    format!("u{owner_id}/sub/{sub_id}/d/")
}

pub(crate) fn delivery_record_key(
    owner_id: i64,
    sub_id: &str,
    ts_ms: u64,
    delivery_id: &str,
) -> String {
    let seq = DELIVERY_KEY_SEQ.fetch_add(1, Ordering::Relaxed) % 1_000_000;
    format!("u{owner_id}/sub/{sub_id}/d/{ts_ms:020}-{seq:06}-{delivery_id}")
}

pub(crate) fn stored_subs(doc: &Value) -> Vec<Value> {
    doc.as_object()
        .and_then(|obj| obj.get("subs"))
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn owner_matches(sub: &Value, owner_str: &str) -> bool {
    let raw = match sub.get("owner_user_id") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    };
    raw == owner_str
}

fn parse_sub_owner_id(sub: &Value) -> Option<i64> {
    match sub.get("owner_user_id") {
        Some(Value::Number(n)) => n.as_i64().filter(|&id| id > 0),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok().filter(|&id| id > 0),
        _ => None,
    }
}

fn public_sub(sub: &Value) -> Value {
    let mut map = sub.as_object().cloned().unwrap_or_default();
    map.remove("secret");
    map.remove("owner_user_id");
    Value::Object(map)
}

fn record_list_rows(raw: Value) -> Vec<Value> {
    raw.as_array()
        .or_else(|| raw.get("items").and_then(Value::as_array))
        .or_else(|| raw.get("records").and_then(Value::as_array))
        .cloned()
        .unwrap_or_default()
}

pub(crate) async fn list_owner_subscriptions(
    routes: &NativeRoutes,
    owner_id: i64,
) -> Result<Vec<Value>, RouteStorageError> {
    let prefix = sub_owner_prefix(owner_id);
    let mut after_key: Option<String> = None;
    let mut subs = Vec::new();
    let owner_str = owner_id.to_string();

    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(WEBHOOK_SUBS_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("include_value".to_owned(), Value::Bool(true));
        payload.insert(
            "limit".to_owned(),
            Value::from(WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE as i64),
        );
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Some(ref cursor) = after_key {
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
        }
        let raw = routes.query("record.list", payload).await?;
        let rows = record_list_rows(raw);
        let page_len = rows.len();
        let mut last_key: Option<String> = None;
        for row in rows {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                last_key = Some(k.to_owned());
            }
            if let Some(val) = row.get("value") {
                if val.is_object() && owner_matches(val, &owner_str) {
                    subs.push(val.clone());
                }
            }
        }
        if page_len < WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE {
            break;
        }
        let Some(next) = last_key else {
            break;
        };
        if after_key.as_deref() == Some(next.as_str()) {
            break;
        }
        after_key = Some(next);
    }
    Ok(subs)
}

/// Load webhook subscriptions across all owners from pluggable `record.*`
/// storage (`webhooks.subscriptions.v1`), grouped by explicit `owner_id`.
///
/// Used for dispatcher startup hydration and deactivation refreshes when the
/// full-owner snapshot is not yet cached, keeping `PushHub` observer gating
/// exact across owners without polling on the hot path.
// TODO(enterprise): when a single host spans multiple isolated per-tenant
// `StorageV2Client` authorities, hydrate per tenant/owner authority instead of
// issuing one host-scoped `record.list`.
pub(crate) async fn list_all_subscriptions(
    routes: &NativeRoutes,
) -> Result<HashMap<i64, Vec<Value>>, RouteStorageError> {
    let mut after_key: Option<String> = None;
    let mut by_owner: HashMap<i64, Vec<Value>> = HashMap::new();

    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(WEBHOOK_SUBS_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String("u".to_owned()));
        payload.insert("include_value".to_owned(), Value::Bool(true));
        payload.insert(
            "limit".to_owned(),
            Value::from(WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE as i64),
        );
        if let Some(ref cursor) = after_key {
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
        }
        let raw = routes.query("record.list", payload).await?;
        let rows = record_list_rows(raw);
        let page_len = rows.len();
        let mut last_key: Option<String> = None;
        for row in rows {
            let Some(key) = row.get("key").and_then(Value::as_str) else {
                continue;
            };
            last_key = Some(key.to_owned());
            let Some(val) = row.get("value").filter(|v| v.is_object()) else {
                continue;
            };
            let Some(owner_id) = parse_sub_owner_id(val) else {
                continue;
            };
            if !key.starts_with(&sub_owner_prefix(owner_id))
                || !owner_matches(val, &owner_id.to_string())
            {
                continue;
            }
            by_owner.entry(owner_id).or_default().push(val.clone());
        }
        if page_len < WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE {
            break;
        }
        let Some(next) = last_key else {
            break;
        };
        if after_key.as_deref() == Some(next.as_str()) {
            break;
        }
        after_key = Some(next);
    }
    Ok(by_owner)
}

async fn get_owner_subscription(
    routes: &NativeRoutes,
    owner_id: i64,
    sub_id: &str,
) -> Result<Option<(Value, i64)>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(WEBHOOK_SUBS_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(sub_record_key(owner_id, sub_id)),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let row = routes.query("record.get", payload).await?;
    let Some(obj) = row.as_object() else {
        return Ok(None);
    };
    let Some(val) = obj.get("value").filter(|v| v.is_object()) else {
        return Ok(None);
    };
    if !owner_matches(val, &owner_id.to_string()) {
        return Ok(None);
    }
    let ver = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
    Ok(Some((val.clone(), ver)))
}

async fn put_owner_subscription(
    routes: &NativeRoutes,
    owner_id: i64,
    sub_id: &str,
    entry: Value,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(WEBHOOK_SUBS_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(sub_record_key(owner_id, sub_id)),
    );
    let is_enabled = crate::webhooks_engine::subscription_is_enabled(&entry);
    payload.insert("value".to_owned(), entry);
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    routes
        .command("record.put", payload, Some(format!("webhook-sub:{suffix}")))
        .await?;
    routes.webhook_cache().invalidate_owner(owner_id);
    if !is_enabled && routes.webhook_cache().has_attached_observer() {
        crate::webhooks_engine::refresh_owner_after_deactivation(routes, owner_id).await;
    }
    Ok(())
}

async fn delete_owner_subscription(
    routes: &NativeRoutes,
    owner_id: i64,
    sub_id: &str,
    expected_version: i64,
) -> Result<(), RouteStorageError> {
    let suffix = random_hex(16).map_err(|msg| {
        RouteStorageError::new("database_unavailable", msg, true, Some(100), None)
    })?;
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(WEBHOOK_SUBS_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".to_owned(),
        Value::String(sub_record_key(owner_id, sub_id)),
    );
    payload.insert("expected_version".to_owned(), Value::from(expected_version));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    routes
        .command(
            "record.delete",
            payload,
            Some(format!("webhook-del:{suffix}")),
        )
        .await?;
    routes.webhook_cache().invalidate_owner(owner_id);
    if routes.webhook_cache().has_attached_observer() {
        crate::webhooks_engine::refresh_owner_after_deactivation(routes, owner_id).await;
    }
    // Best-effort evict delivery receipts for the deleted subscription.
    evict_excess_deliveries(routes, owner_id, sub_id, 0).await;
    Ok(())
}

/// Record one delivery receipt as an O(1) `record.put` in pluggable storage and
/// evict the oldest receipts beyond `max_retained` (evict-only retention).
pub(crate) async fn record_delivery_receipt(
    routes: &NativeRoutes,
    owner_id: i64,
    sub_id: &str,
    delivery_id: &str,
    receipt: Value,
    max_retained: usize,
) {
    if owner_id <= 0 || sub_id.is_empty() {
        return;
    }
    let key = delivery_record_key(owner_id, sub_id, now_millis() as u64, delivery_id);
    let suffix = random_hex(12).unwrap_or_else(|_| delivery_id.to_owned());
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(WEBHOOK_DELIVERIES_NAMESPACE.to_owned()),
    );
    payload.insert("key".to_owned(), Value::String(key));
    payload.insert("value".to_owned(), receipt);
    payload.insert("expected_version".to_owned(), Value::from(0));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    if let Err(err) = routes
        .command(
            "record.put",
            payload,
            Some(format!("webhook-delivery:{suffix}")),
        )
        .await
    {
        eprintln!(
            "[Webhooks] receipt_write_failed owner={owner_id} sub_id={sub_id} delivery_id={delivery_id} code={} retryable={} detail={}",
            err.code, err.retryable, err.message
        );
    }
    evict_excess_deliveries(routes, owner_id, sub_id, max_retained).await;
}

/// Evict oldest delivery receipt keys exceeding `max_retained` for `(owner_id, sub_id)`.
pub(crate) async fn evict_excess_deliveries(
    routes: &NativeRoutes,
    owner_id: i64,
    sub_id: &str,
    max_retained: usize,
) {
    let prefix = delivery_sub_prefix(owner_id, sub_id);
    let mut keys: Vec<String> = Vec::new();
    let mut after_key: Option<String> = None;

    loop {
        let mut payload = Map::new();
        payload.insert(
            "namespace".to_owned(),
            Value::String(WEBHOOK_DELIVERIES_NAMESPACE.to_owned()),
        );
        payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        payload.insert("include_value".to_owned(), Value::Bool(false));
        payload.insert(
            "limit".to_owned(),
            Value::from(WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE as i64),
        );
        payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Some(ref cursor) = after_key {
            payload.insert("after_key".to_owned(), Value::String(cursor.clone()));
        }
        let Ok(raw) = routes.query("record.list", payload).await else {
            return;
        };
        let rows = record_list_rows(raw);
        let page_len = rows.len();
        let mut last_key: Option<String> = None;
        for row in rows {
            if let Some(k) = row.get("key").and_then(Value::as_str) {
                last_key = Some(k.to_owned());
                keys.push(k.to_owned());
            }
        }
        if page_len < WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE {
            break;
        }
        let Some(next) = last_key else {
            break;
        };
        if after_key.as_deref() == Some(next.as_str()) {
            break;
        }
        after_key = Some(next);
    }

    if keys.len() <= max_retained {
        return;
    }
    let evict_count = keys.len() - max_retained;
    for stale_key in keys.into_iter().take(evict_count) {
        let suffix = random_hex(10).unwrap_or_else(|_| "evict".to_owned());
        let mut del = Map::new();
        del.insert(
            "namespace".to_owned(),
            Value::String(WEBHOOK_DELIVERIES_NAMESPACE.to_owned()),
        );
        del.insert("key".to_owned(), Value::String(stale_key));
        del.insert("user_id".to_owned(), Value::from(owner_id));
        let _ = routes
            .command(
                "record.delete",
                del,
                Some(format!("webhook-evict:{suffix}")),
            )
            .await;
    }
}

async fn list_delivery_receipts(
    routes: &NativeRoutes,
    owner_id: i64,
    sub_id: &str,
    limit: Option<usize>,
) -> Vec<Value> {
    let prefix = delivery_sub_prefix(owner_id, sub_id);
    let mut payload = Map::new();
    payload.insert(
        "namespace".to_owned(),
        Value::String(WEBHOOK_DELIVERIES_NAMESPACE.to_owned()),
    );
    payload.insert("prefix".to_owned(), Value::String(prefix));
    payload.insert("include_value".to_owned(), Value::Bool(true));
    payload.insert(
        "limit".to_owned(),
        Value::from(WEBHOOK_RECORD_LIST_PROTOCOL_MAX_PAGE as i64),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let Ok(raw) = routes.query("record.list", payload).await else {
        return Vec::new();
    };
    let owner_str = owner_id.to_string();
    let mut items: Vec<Value> = record_list_rows(raw)
        .into_iter()
        .filter_map(|row| row.get("value").cloned())
        .filter(|item| {
            item.get("subscription_id").and_then(Value::as_str) == Some(sub_id)
                && owner_matches(item, &owner_str)
        })
        .map(|mut item| {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("owner_user_id");
            }
            item
        })
        .collect();
    items.reverse();
    if let Some(n) = limit {
        items.truncate(n);
    }
    items
}

/// One-time lazy migration from legacy `<config_dir>/webhooks.json` into
/// pluggable `record.*` storage (`webhooks.subscriptions.v1`). Runs at most
/// once on CRUD routes and NEVER on the `PushHub` event hot path.
async fn maybe_import_legacy_webhooks_file(routes: &NativeRoutes) {
    if !routes.webhook_cache().claim_legacy_import_once() {
        return;
    }
    let legacy_path = legacy_store_path_for(&routes.config_dir());
    let imported_subs = crate::spawn_blocking(move || {
        let text = read_json_file_bounded(&legacy_path).ok()?;
        let doc: Value = serde_json::from_str(&text).ok()?;
        let subs = stored_subs(&doc);
        let migrated_path = legacy_path.with_extension("json.migrated");
        let _ = std::fs::rename(&legacy_path, &migrated_path);
        Some(subs)
    })
    .await
    .ok()
    .flatten();

    let Some(subs) = imported_subs else {
        return;
    };
    for mut sub in subs {
        let Some(sub_id) = sub
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let Some(owner_id) = parse_sub_owner_id(&sub) else {
            continue;
        };
        if let Some(obj) = sub.as_object_mut() {
            obj.insert("owner_user_id".into(), Value::String(owner_id.to_string()));
        }
        let _ = put_owner_subscription(routes, owner_id, &sub_id, sub, 0).await;
    }
}

/// Single-authority fail-closed SSRF guard for outbound webhook URLs.
/// Delegates directly to `http_client::validate_public_fetch_url_async` so DNS
/// failures/timeouts, loopback, RFC1918, link-local, cloud metadata, and URL
/// credentials are always rejected fail-closed.
pub(crate) async fn validate_public_webhook_url(raw_url: &str) -> Result<(), String> {
    crate::routes::http_client::validate_public_fetch_url_async(
        raw_url,
        Some("TOFU_WEBHOOK_ALLOW_HOSTS"),
    )
    .await
}

/// Route-scoped SSRF validation. In `cfg(test)`, honors the explicit per-route
/// `NativeRoutes::with_test_webhook_loopback` opt-in (matching `webhook_bridge`)
/// so unit tests can exercise loopback receivers without mutating process-wide
/// `TOFU_WEBHOOK_ALLOW_HOSTS`.
pub(crate) async fn validate_webhook_url_for_routes(
    routes: &NativeRoutes,
    raw_url: &str,
) -> Result<(), String> {
    if cfg!(test) && routes.test_webhook_loopback_allowed() {
        let parsed =
            url::Url::parse(raw_url.trim()).map_err(|e| format!("Invalid webhook URL: {e}"))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err("Webhook URL must use http or https".to_owned());
        }
        return Ok(());
    }
    validate_public_webhook_url(raw_url).await
}

fn parse_event_types(map: &Map<String, Value>) -> Result<Vec<String>, String> {
    let Some(raw) = map.get("event_types") else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let Some(arr) = raw.as_array() else {
        return Err("event_types must be an array".to_owned());
    };
    if arr.len() > 32 {
        return Err("event_types exceeds maximum length (32)".to_owned());
    }
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(s) = item.as_str() else {
            return Err("event_types entries must be strings".to_owned());
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err("event_types entries must not be empty".to_owned());
        }
        if trimmed.chars().count() > 80 {
            return Err("event_types entry too long (max 80 chars)".to_owned());
        }
        if seen.insert(trimmed.to_owned()) {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(ctx) = principal else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope("webhooks") {
        return Some(v4_forbidden(
            method,
            "Missing required scope: webhooks",
            path,
            request_id,
        ));
    }
    maybe_import_legacy_webhooks_file(routes).await;
    let owner_str = owner_id.to_string();

    match route {
        WebhookRoute::List => {
            let start_epoch = routes.webhook_cache().owner_epoch(owner_id);
            let subs: Vec<Value> = match list_owner_subscriptions(routes, owner_id).await {
                Ok(items) => {
                    routes.webhook_cache().set_cached_if_epoch(
                        owner_id,
                        items.clone(),
                        start_epoch,
                    );
                    items.iter().map(public_sub).collect()
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false));
                }
            };
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"subs": subs}),
                request_id,
            ))
        }
        WebhookRoute::Create => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["channel", "event_types", "task_id", "url"]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let url = match require_str(&parsed, "url", Some(2000)) {
                Ok(u) => u,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let channel = match optional_str(&parsed, "channel", "", Some(80)) {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let task_id = match optional_str(&parsed, "task_id", "*", Some(200)) {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let event_types = match parse_event_types(&parsed) {
                Ok(v) => v,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            if let Err(detail) = validate_webhook_url_for_routes(routes, &url).await {
                return Some(v4_bad_request(method, &detail, path, request_id));
            }
            let sub_id = match random_hex(16) {
                Ok(h) => format!("wh_{h}"),
                Err(msg) => return Some(v4_internal_error(method, &msg, path, request_id)),
            };
            let secret = match random_hex(32) {
                Ok(h) => h,
                Err(msg) => return Some(v4_internal_error(method, &msg, path, request_id)),
            };
            let created_at = now_seconds();
            let created_by = ctx.key_id.clone();
            let stored_entry = json!({
                "id": sub_id,
                "url": url,
                "channel": channel,
                "task_id": task_id,
                "event_types": event_types,
                "secret": secret,
                "created_at": created_at,
                "created_by": created_by,
                "owner_user_id": owner_str,
                "disabled": false,
            });
            let mut public_with_secret = stored_entry.as_object().cloned().unwrap_or_default();
            public_with_secret.remove("owner_user_id");
            match put_owner_subscription(routes, owner_id, &sub_id, stored_entry, 0).await {
                Ok(()) => Some(v4_json_response(
                    method,
                    StatusCode::CREATED,
                    &json!({"subscription": Value::Object(public_with_secret)}),
                    request_id,
                )),
                Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
            }
        }
        WebhookRoute::Update(sub_id) => {
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "channel",
                    "disabled",
                    "event_types",
                    "rotate_secret",
                    "task_id",
                    "url",
                ]),
            ) {
                Ok(m) => m,
                Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
            };
            let new_url = if parsed.contains_key("url") {
                match require_str(&parsed, "url", Some(2000)) {
                    Ok(u) => {
                        if let Err(detail) = validate_webhook_url_for_routes(routes, &u).await {
                            return Some(v4_bad_request(method, &detail, path, request_id));
                        }
                        Some(u)
                    }
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                }
            } else {
                None
            };
            let new_channel = if parsed.contains_key("channel") {
                match optional_str(&parsed, "channel", "", Some(80)) {
                    Ok(v) => Some(v),
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                }
            } else {
                None
            };
            let new_task_id = if parsed.contains_key("task_id") {
                match optional_str(&parsed, "task_id", "*", Some(200)) {
                    Ok(v) => Some(v),
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                }
            } else {
                None
            };
            let new_event_types = if parsed.contains_key("event_types") {
                match parse_event_types(&parsed) {
                    Ok(v) => Some(v),
                    Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
                }
            } else {
                None
            };
            let new_disabled = if let Some(raw) = parsed.get("disabled") {
                match raw.as_bool() {
                    Some(b) => Some(b),
                    None => {
                        return Some(v4_bad_request(
                            method,
                            "disabled must be a boolean",
                            path,
                            request_id,
                        ))
                    }
                }
            } else {
                None
            };
            let rotate_secret = if let Some(raw) = parsed.get("rotate_secret") {
                match raw.as_bool() {
                    Some(b) => b,
                    None => {
                        return Some(v4_bad_request(
                            method,
                            "rotate_secret must be a boolean",
                            path,
                            request_id,
                        ))
                    }
                }
            } else {
                false
            };
            let rotated_secret = if rotate_secret {
                match random_hex(32) {
                    Ok(h) => Some(h),
                    Err(msg) => return Some(v4_internal_error(method, &msg, path, request_id)),
                }
            } else {
                None
            };

            let (mut sub, version) = match get_owner_subscription(routes, owner_id, &sub_id).await {
                Ok(Some(pair)) => pair,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Subscription not found",
                        path,
                        request_id,
                    ));
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false));
                }
            };
            if let Some(obj) = sub.as_object_mut() {
                if let Some(ref u) = new_url {
                    obj.insert("url".into(), Value::String(u.clone()));
                }
                if let Some(ref c) = new_channel {
                    obj.insert("channel".into(), Value::String(c.clone()));
                }
                if let Some(ref t) = new_task_id {
                    obj.insert("task_id".into(), Value::String(t.clone()));
                }
                if let Some(ref et) = new_event_types {
                    obj.insert("event_types".into(), json!(et));
                }
                if let Some(d) = new_disabled {
                    obj.insert("disabled".into(), Value::Bool(d));
                }
                if let Some(ref sec) = rotated_secret {
                    obj.insert("secret".into(), Value::String(sec.clone()));
                }
                obj.insert("updated_at".into(), json!(now_seconds()));
            }
            let mut resp_sub = sub.as_object().cloned().unwrap_or_default();
            resp_sub.remove("owner_user_id");
            if rotated_secret.is_none() {
                resp_sub.remove("secret");
            }
            match put_owner_subscription(routes, owner_id, &sub_id, sub, version).await {
                Ok(()) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"subscription": Value::Object(resp_sub)}),
                    request_id,
                )),
                Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
            }
        }
        WebhookRoute::Test(sub_id) => {
            let sub = match get_owner_subscription(routes, owner_id, &sub_id).await {
                Ok(Some((sub, _))) => sub,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Subscription not found",
                        path,
                        request_id,
                    ));
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false));
                }
            };
            let channel = sub
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "*")
                .unwrap_or("webhook");
            let receipt = deliver_single_webhook(
                routes,
                owner_id,
                &sub,
                channel,
                "test",
                "webhook.test",
                json!({
                    "type": "webhook.test",
                    "subscription_id": sub_id,
                    "message": "ToFu signed webhook test delivery",
                }),
                true,
            )
            .await;
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"delivery": receipt}),
                request_id,
            ))
        }
        WebhookRoute::Deliveries(sub_id) => {
            match get_owner_subscription(routes, owner_id, &sub_id).await {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Subscription not found",
                        path,
                        request_id,
                    ));
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false));
                }
            }
            let limit = query_param(query, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&n| n > 0);
            let deliveries = list_delivery_receipts(routes, owner_id, &sub_id, limit).await;
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "subscription_id": sub_id,
                    "deliveries": deliveries,
                }),
                request_id,
            ))
        }
        WebhookRoute::Delete(sub_id) => {
            let version = match get_owner_subscription(routes, owner_id, &sub_id).await {
                Ok(Some((_, ver))) => ver,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Subscription not found",
                        path,
                        request_id,
                    ));
                }
                Err(error) => {
                    return Some(v4_storage_problem(method, &error, path, request_id, false));
                }
            };
            match delete_owner_subscription(routes, owner_id, &sub_id, version).await {
                Ok(()) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"deleted": sub_id}),
                    request_id,
                )),
                Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
            }
        }
    }
}

#[cfg(test)]
mod webhook_url_tests {
    use super::*;

    #[tokio::test]
    async fn validate_public_webhook_url_fails_closed_on_dns_error_and_private_ips() {
        for blocked in [
            "https://nonexistent-tofu-ssrf-check.invalid/hook",
            "http://127.0.0.1:15000/hook",
            "https://127.0.0.1/hook",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.1/hook",
            "https://172.16.0.1/hook",
            "https://192.168.1.1/hook",
            "https://[::1]/hook",
            "https://localhost./hook",
            "https://service.local/hook",
            "https://metadata.google.internal/hook",
            "https://user:pass@example.com/hook",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_public_webhook_url(blocked).await.is_err(),
                "validate_public_webhook_url must fail closed for {blocked}"
            );
        }
    }

    struct CountingWebhookStore {
        puts: std::sync::atomic::AtomicUsize,
    }

    impl crate::routes::ApiStoragePort for CountingWebhookStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            if operation == "record.put" {
                self.puts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Ok(json!({ "version": 1 }))
        }
    }

    fn make_routes(
        dir: &Path,
    ) -> (
        std::sync::Arc<CountingWebhookStore>,
        std::sync::Arc<NativeRoutes>,
    ) {
        let store = std::sync::Arc::new(CountingWebhookStore {
            puts: std::sync::atomic::AtomicUsize::new(0),
        });
        let routes =
            NativeRoutes::with_store(std::sync::Arc::clone(&store) as _).with_data_dir(dir);
        (store, routes)
    }

    #[tokio::test]
    async fn legacy_webhooks_import_rejects_symlink_and_oversized_and_preserves_normal() {
        use std::sync::atomic::Ordering;

        // Missing file: no import, no migrated artifact.
        let tmp_missing = tempfile::tempdir().unwrap();
        let (store_missing, routes_missing) = make_routes(tmp_missing.path());
        maybe_import_legacy_webhooks_file(&routes_missing).await;
        assert_eq!(store_missing.puts.load(Ordering::SeqCst), 0);

        // Normal file: imports subscription and renames to `.json.migrated`.
        let tmp_ok = tempfile::tempdir().unwrap();
        let cfg_ok = tmp_ok.path().join("config");
        std::fs::create_dir_all(&cfg_ok).unwrap();
        let legacy_ok = cfg_ok.join("webhooks.json");
        std::fs::write(
            &legacy_ok,
            r#"{"subs":[{"id":"sub-1","owner_user_id":1,"url":"https://example.com/hook"}]}"#,
        )
        .unwrap();
        let (store_ok, routes_ok) = make_routes(tmp_ok.path());
        maybe_import_legacy_webhooks_file(&routes_ok).await;
        assert_eq!(store_ok.puts.load(Ordering::SeqCst), 1);
        assert!(cfg_ok.join("webhooks.json.migrated").is_file());
        assert!(!legacy_ok.exists());

        // Oversized valid JSON: ignored and left untouched.
        let tmp_big = tempfile::tempdir().unwrap();
        let cfg_big = tmp_big.path().join("config");
        std::fs::create_dir_all(&cfg_big).unwrap();
        let legacy_big = cfg_big.join("webhooks.json");
        let prefix = r#"{"subs":[{"id":"sub-big","owner_user_id":1,"url":"https://example.com/hook"}],"pad":""#;
        let suffix = r#""}"#;
        let pad = "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len());
        std::fs::write(&legacy_big, format!("{prefix}{pad}{suffix}")).unwrap();
        let (store_big, routes_big) = make_routes(tmp_big.path());
        maybe_import_legacy_webhooks_file(&routes_big).await;
        assert_eq!(
            store_big.puts.load(Ordering::SeqCst),
            0,
            "oversized legacy webhooks.json must not be imported"
        );
        assert!(legacy_big.exists());
        assert!(!cfg_big.join("webhooks.json.migrated").exists());

        #[cfg(unix)]
        {
            let tmp_link = tempfile::tempdir().unwrap();
            let cfg_link = tmp_link.path().join("config");
            std::fs::create_dir_all(&cfg_link).unwrap();
            let target = tmp_link.path().join("outside-webhooks.json");
            std::fs::write(
                &target,
                r#"{"subs":[{"id":"sub-link","owner_user_id":1,"url":"https://example.com/hook"}]}"#,
            )
            .unwrap();
            let legacy_link = cfg_link.join("webhooks.json");
            std::os::unix::fs::symlink(&target, &legacy_link).unwrap();
            let (store_link, routes_link) = make_routes(tmp_link.path());
            maybe_import_legacy_webhooks_file(&routes_link).await;
            assert_eq!(
                store_link.puts.load(Ordering::SeqCst),
                0,
                "symlinked legacy webhooks.json must not be imported"
            );
            assert!(std::fs::symlink_metadata(&legacy_link).is_ok());
            assert!(std::fs::symlink_metadata(cfg_link.join("webhooks.json.migrated")).is_err());
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn legacy_webhooks_import_rejects_fifo_without_blocking() {
        use rustix::fs::{open, Mode, OFlags};
        use std::sync::atomic::Ordering;
        use std::time::Duration;

        let tmp = tempfile::tempdir().unwrap();
        let cfg = tmp.path().join("config");
        std::fs::create_dir_all(&cfg).unwrap();
        let fifo = cfg.join("webhooks.json");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let (store, routes) = make_routes(tmp.path());
        if tokio::time::timeout(
            Duration::from_secs(2),
            maybe_import_legacy_webhooks_file(&routes),
        )
        .await
        .is_err()
        {
            let _ = open(
                &fifo,
                OFlags::WRONLY | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            );
            panic!("maybe_import_legacy_webhooks_file blocked on FIFO");
        }
        assert_eq!(store.puts.load(Ordering::SeqCst), 0);
        assert!(std::fs::symlink_metadata(&fifo).is_ok());
        assert!(std::fs::symlink_metadata(cfg.join("webhooks.json.migrated")).is_err());
    }
}
