//! Native Rust handlers for LLM dispatcher health, quota, endpoint metrics,
//! and key-stats reads (mirrors `routes/common.py:dispatch_*`):
//! - `GET` / `HEAD` `/api/v4/dispatch/quota`
//! - `GET` / `HEAD` `/api/v4/dispatch/endpoint-metrics`
//! - `GET` / `HEAD` `/api/v4/dispatch/model-health`
//! - `GET` / `HEAD` `/api/v4/dispatch/key-stats`
//!
//! Dynamic fallthrough invariant:
//! - Checks `model_routing.get` for the authenticated owner; whenever the owner
//!   has zero enabled offerings (and for `key-stats`, no proxied API traffic
//!   and no owner rows in `data/config/key_stats.json`), serves the exact empty
//!   wire shape natively with zero Python hop.
//! - Any configured enabled offering (which materializes live dispatcher slots)
//!   falls through cleanly to Python's `LLMDispatcher`.

use crate::auth::AuthContext;
use crate::routes::{
    local_now, now_seconds, require_owner_id, tenant_id_str, v4_conditional_read_response,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Map, Value};

async fn owner_has_zero_enabled_offerings(
    routes: &NativeRoutes,
    owner_user_id: i64,
    tenant_id: &str,
) -> Option<bool> {
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id.to_owned()));
    match routes.query("model_routing.get", payload).await {
        Ok(Value::Null) => Some(true),
        Ok(Value::Object(obj)) => {
            let offerings = obj
                .get("document")
                .and_then(Value::as_object)
                .and_then(|d| d.get("offerings"))
                .and_then(Value::as_array);
            let any_enabled = offerings.is_some_and(|arr| {
                arr.iter().any(|o| {
                    o.as_object()
                        .and_then(|m| m.get("enabled"))
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                })
            });
            Some(!any_enabled)
        }
        Ok(_) | Err(_) => None,
    }
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if !matches!(*method, Method::GET | Method::HEAD) {
        return None;
    }
    if !matches!(
        path,
        "/api/v4/dispatch/quota"
            | "/api/v4/dispatch/endpoint-metrics"
            | "/api/v4/dispatch/model-health"
            | "/api/v4/dispatch/key-stats"
    ) {
        return None;
    }
    let Some(owner_user_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let tenant_id = tenant_id_str(principal);
    if owner_has_zero_enabled_offerings(routes, owner_user_id, &tenant_id).await != Some(true) {
        return None;
    }

    match path {
        "/api/v4/dispatch/quota" => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "models": {},
                "total_requests_5h": 0,
                "total_requests_all": 0,
            }),
            request_id,
        )),
        "/api/v4/dispatch/endpoint-metrics" => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "endpoints": {},
                "ts": now_seconds(),
            }),
            request_id,
        )),
        "/api/v4/dispatch/model-health" => Some(v4_conditional_read_response(
            method,
            headers,
            &json!({
                "providers": {},
                "ts": now_seconds(),
            }),
            request_id,
        )),
        "/api/v4/dispatch/key-stats" => {
            if routes.has_proxied_api_traffic() {
                return None;
            }
            let namespace = format!("owner:{owner_user_id}:");
            let dt = local_now();
            let today = format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day);
            // If disk key_stats.json has any row for this owner namespace today,
            // fall through to Python so sibling last-resort / telemetry merge is exact.
            let stats_path = routes.config_dir().join("key_stats.json");
            if let Ok(text) = std::fs::read_to_string(&stats_path) {
                if let Ok(Value::Object(root)) = serde_json::from_str::<Value>(&text) {
                    if root.get("day").and_then(Value::as_str) == Some(today.as_str()) {
                        let has_owner_rows = root
                            .get("keys")
                            .and_then(Value::as_object)
                            .is_some_and(|keys| keys.keys().any(|k| k.starts_with(&namespace)))
                            || root
                                .get("overrides")
                                .and_then(Value::as_object)
                                .is_some_and(|ov| ov.keys().any(|k| k.starts_with(&namespace)));
                        if has_owner_rows {
                            return None;
                        }
                    }
                } else {
                    return None;
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "day": today,
                    "min_attempts": 5,
                    "min_success_rate": 0.5,
                    "providers": {},
                    "key_namespace": namespace,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}
