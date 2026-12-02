//! Native Rust handlers for webhook subscription reads and deletes
//! (mirrors `routes/api_v1/webhooks.py`):
//! - `GET` / `HEAD` `/api/v4/webhooks`
//! - `DELETE` `/api/v4/webhooks/{sub_id}`
//!
//! Intentionally kept proxied to Python:
//! - `POST /api/v4/webhooks` (lazily starts Python's outbound delivery worker
//!   thread `_WORKER_THREAD` and registers the `PushHub` listener).

use crate::auth::AuthContext;
use crate::routes::{
    percent_decode_segment, require_owner_id, update_json_file_atomic,
    v4_conditional_read_response, v4_internal_error, v4_json_response, v4_not_found,
    v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Value};
use std::path::PathBuf;

enum WebhookRoute {
    List,
    Delete(String),
}

fn match_route(method: &Method, path: &str) -> Option<WebhookRoute> {
    if path == "/api/v4/webhooks" && matches!(method, &Method::GET | &Method::HEAD) {
        return Some(WebhookRoute::List);
    }
    if *method == Method::DELETE {
        if let Some(raw_id) = path.strip_prefix("/api/v4/webhooks/") {
            if !raw_id.is_empty() && !raw_id.contains('/') {
                let sub_id = percent_decode_segment(raw_id)?;
                return Some(WebhookRoute::Delete(sub_id));
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(match_route(method, path), Some(WebhookRoute::Delete(_)))
}

fn store_path(routes: &NativeRoutes) -> PathBuf {
    routes.config_dir().join("webhooks.json")
}

fn stored_subs(doc: &Value) -> Vec<Value> {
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

fn public_sub(sub: &Value) -> Value {
    let mut map = sub.as_object().cloned().unwrap_or_default();
    map.remove("secret");
    map.remove("owner_user_id");
    Value::Object(map)
}

pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let owner_str = owner_id.to_string();
    let file_path = store_path(routes);

    match route {
        WebhookRoute::List => {
            let subs = tokio::task::spawn_blocking(move || {
                let doc: Value = std::fs::read_to_string(&file_path)
                    .ok()
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or_else(|| json!({"version": 1, "subs": []}));
                stored_subs(&doc)
                    .into_iter()
                    .filter(|sub| owner_matches(sub, &owner_str))
                    .map(|sub| public_sub(&sub))
                    .collect::<Vec<Value>>()
            })
            .await
            .unwrap_or_default();
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({"subs": subs}),
                request_id,
            ))
        }
        WebhookRoute::Delete(sub_id) => {
            let sub_id_clone = sub_id.clone();
            let result = tokio::task::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({"version": 1, "subs": []}),
                    false,
                    |current| -> Result<(Option<Value>, bool), ()> {
                        let subs = stored_subs(&current);
                        let orig_len = subs.len();
                        let retained: Vec<Value> = subs
                            .into_iter()
                            .filter(|sub| {
                                !(sub.get("id").and_then(Value::as_str)
                                    == Some(sub_id_clone.as_str())
                                    && owner_matches(sub, &owner_str))
                            })
                            .collect();
                        let deleted = retained.len() != orig_len;
                        if deleted {
                            Ok((Some(json!({"version": 1, "subs": retained})), true))
                        } else {
                            Ok((None, false))
                        }
                    },
                )
            })
            .await;

            match result {
                Ok(Ok(true)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"deleted": sub_id}),
                    request_id,
                )),
                Ok(Ok(false)) => Some(v4_not_found(
                    method,
                    "Subscription not found",
                    path,
                    request_id,
                )),
                Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(JsonFileError::Mutator(()))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Failed to delete subscription",
                    path,
                    request_id,
                )),
            }
        }
    }
}
