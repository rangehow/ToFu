//! Native Rust handlers for LLM dispatcher health, quota, endpoint metrics,
//! key-stats reads, and manual key overrides (mirrors `routes/common.py:dispatch_*`):
//! - `GET` / `HEAD` `/api/v4/dispatch/quota`
//! - `GET` / `HEAD` `/api/v4/dispatch/endpoint-metrics`
//! - `GET` / `HEAD` `/api/v4/dispatch/model-health`
//! - `GET` / `HEAD` `/api/v4/dispatch/key-stats`
//! - `POST` `/api/v4/dispatch/key-override`

use crate::auth::AuthContext;
use crate::routes::{
    local_now, now_seconds, parse_json_body, require_owner_id, tenant_id_str,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

const MIN_ATTEMPTS: i64 = 5;
const MIN_SUCCESS_RATE: f64 = 0.5;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST && path == "/api/v4/dispatch/key-override"
}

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

fn today_iso_local() -> String {
    let dt = local_now();
    format!("{:04}-{:02}-{:02}", dt.year, dt.month, dt.day)
}

fn json_bool_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn build_key_row(
    entry: Option<&Map<String, Value>>,
    override_val: Option<bool>,
    today: &str,
) -> Value {
    let i64_field = |k: &str| {
        entry
            .and_then(|m| m.get(k))
            .and_then(Value::as_i64)
            .unwrap_or(0)
    };
    let success = i64_field("success");
    let failure = i64_field("failure");
    let cred_fail = i64_field("credential_failures");
    let rate_limited = i64_field("rate_limited");
    let consecutive_429 = i64_field("consecutive_429");
    let gateway_errors = i64_field("gateway_errors");
    let total = success + failure;
    let success_rate = if total > 0 {
        ((success as f64 / total as f64) * 1000.0).round() / 1000.0
    } else {
        1.0
    };
    let cred_total = success + cred_fail;
    let auto_disabled =
        cred_total >= MIN_ATTEMPTS && (success as f64 / cred_total as f64) < MIN_SUCCESS_RATE;
    let exhausted = entry
        .and_then(|m| m.get("exhausted"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let enabled = if exhausted {
        false
    } else if let Some(ov) = override_val {
        ov
    } else {
        !auto_disabled
    };
    let last_error = entry
        .and_then(|m| m.get("last_error"))
        .cloned()
        .unwrap_or(Value::Null);
    let exhausted_at = entry
        .and_then(|m| m.get("exhausted_at"))
        .cloned()
        .unwrap_or(Value::Null);
    let exhausted_models = entry
        .and_then(|m| m.get("exhausted_models"))
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| json!({}));

    json!({
        "success": success,
        "failure": failure,
        "credential_failures": cred_fail,
        "rate_limited": rate_limited,
        "consecutive_429": consecutive_429,
        "gateway_errors": gateway_errors,
        "total": total,
        "success_rate": success_rate,
        "auto_disabled": auto_disabled,
        "exhausted": exhausted,
        "last_resort": false,
        "override": override_val,
        "enabled": enabled,
        "last_error": last_error,
        "exhausted_at": exhausted_at,
        "exhausted_models": exhausted_models,
        "day": today,
    })
}

async fn handle_key_override(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_user_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["enabled", "key_name", "provider_id"]),
    ) {
        Ok(m) => m,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let prov_id = parsed
        .get("provider_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    let key_name = parsed
        .get("key_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_owned();
    if key_name.is_empty() {
        return v4_bad_request(method, "key_name required", path, request_id);
    }
    if prov_id.is_empty() {
        return v4_bad_request(method, "provider_id required", path, request_id);
    }
    let namespace = format!("owner:{owner_user_id}:");
    if !prov_id.starts_with(&namespace) || prov_id.len() <= namespace.len() {
        return v4_forbidden(
            method,
            "Provider key namespace is not owned by this request",
            path,
            request_id,
        );
    }
    let enabled_opt: Option<bool> = match parsed.get("enabled") {
        None | Some(Value::Null) => None,
        Some(v) => Some(json_bool_truthy(v)),
    };
    let pair_key = format!("{prov_id}::{key_name}");
    let today = today_iso_local();
    let stats_path = routes.config_dir().join("key_stats.json");
    let today_clone = today.clone();
    let pk_clone = pair_key.clone();

    let res = tokio::task::spawn_blocking(move || {
        update_json_file_atomic(
            &stats_path,
            json!({
                "version": 1,
                "generation": 0,
                "day": today_clone,
                "keys": {},
                "overrides": {},
            }),
            false,
            |current| -> Result<(Option<Value>, Value), ()> {
                let mut root = current.as_object().cloned().unwrap_or_default();
                let same_day = root
                    .get("day")
                    .and_then(Value::as_str)
                    .is_some_and(|d| d == today_clone);
                let mut keys = if same_day {
                    root.get("keys")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Map::new()
                };
                let mut overrides = if same_day {
                    root.get("overrides")
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_default()
                } else {
                    Map::new()
                };
                match enabled_opt {
                    None => {
                        overrides.remove(&pk_clone);
                    }
                    Some(en) => {
                        overrides.insert(pk_clone.clone(), Value::Bool(en));
                        if en {
                            if let Some(Value::Object(entry)) = keys.get_mut(&pk_clone) {
                                entry.insert("exhausted".to_owned(), Value::Bool(false));
                                entry.insert("exhausted_at".to_owned(), Value::Null);
                                entry.insert("probe_due".to_owned(), Value::Bool(false));
                                entry.insert("exhausted_models".to_owned(), json!({}));
                                entry.insert("consecutive_429".to_owned(), json!(0));
                                entry.remove("quota_recovery");
                            }
                        }
                    }
                }
                let gen = root.get("generation").and_then(Value::as_i64).unwrap_or(0) + 1;
                let row = build_key_row(
                    keys.get(&pk_clone).and_then(Value::as_object),
                    overrides.get(&pk_clone).and_then(Value::as_bool),
                    &today_clone,
                );
                root.insert("version".to_owned(), json!(1));
                root.insert("generation".to_owned(), json!(gen));
                root.insert("day".to_owned(), Value::String(today_clone.clone()));
                root.insert("keys".to_owned(), Value::Object(keys));
                root.insert("overrides".to_owned(), Value::Object(overrides));
                Ok((Some(Value::Object(root)), row))
            },
        )
    })
    .await;

    match res {
        Ok(Ok(row)) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "provider_id": prov_id,
                "key_name": key_name,
                "row": row,
            }),
            request_id,
        ),
        Ok(Err(JsonFileError::Io(_) | JsonFileError::Corrupt(_) | JsonFileError::Mutator(())))
        | Err(_) => v4_internal_error(method, "internal_error", path, request_id),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    if *method == Method::POST && path == "/api/v4/dispatch/key-override" {
        return Some(
            handle_key_override(routes, method, path, headers, body, principal, request_id).await,
        );
    }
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
            let today = today_iso_local();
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
                    "min_attempts": MIN_ATTEMPTS,
                    "min_success_rate": MIN_SUCCESS_RATE,
                    "providers": {},
                    "key_namespace": namespace,
                }),
                request_id,
            ))
        }
        _ => None,
    }
}
