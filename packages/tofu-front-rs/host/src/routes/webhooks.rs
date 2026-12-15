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
    now_seconds, optional_str, parse_json_body, percent_decode_segment, query_param, random_hex,
    require_owner_id, require_str, update_json_file_atomic, v4_bad_request,
    v4_conditional_read_response, v4_forbidden, v4_internal_error, v4_json_response, v4_not_found,
    v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::webhooks_engine::deliver_single_webhook;
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};
use std::time::Duration;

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

pub(crate) fn store_path_for(config_dir: &Path) -> PathBuf {
    config_dir.join("webhooks.json")
}

pub(crate) fn deliveries_path_for(config_dir: &Path) -> PathBuf {
    config_dir.join("webhook_deliveries.json")
}

fn store_path(routes: &NativeRoutes) -> PathBuf {
    store_path_for(&routes.config_dir())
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

fn public_sub(sub: &Value) -> Value {
    let mut map = sub.as_object().cloned().unwrap_or_default();
    map.remove("secret");
    map.remove("owner_user_id");
    Value::Object(map)
}

fn is_forbidden_ipv4(ip: Ipv4Addr) -> bool {
    let oct = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || ip.is_unspecified()
        || (oct[0] == 100 && (oct[1] & 0xc0) == 64) // 100.64.0.0/10 CGNAT
        || oct[0] == 0
        || oct[0] >= 240
}

fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ipv4(mapped);
            }
            let seg = v6.segments();
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (seg[0] & 0xfe00) == 0xfc00 // fc00::/7 ULA
                || (seg[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
                || v6 == Ipv6Addr::LOCALHOST
        }
    }
}

pub(crate) async fn validate_public_webhook_url(raw_url: &str) -> Result<(), String> {
    let parsed = url::Url::parse(raw_url).map_err(|_| "Invalid URL".to_owned())?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!("Unsupported URL scheme: {scheme}"));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("URL must not contain credentials".to_owned());
    }
    let host_raw = parsed
        .host_str()
        .ok_or_else(|| "URL must include a hostname".to_owned())?;
    let host = host_raw
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host.is_empty() {
        return Err("URL must include a hostname".to_owned());
    }
    let allowed_hosts: HashSet<String> = std::env::var("TOFU_WEBHOOK_ALLOW_HOSTS")
        .unwrap_or_default()
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    if allowed_hosts.contains(&host) {
        return Ok(());
    }
    if host == "localhost" || host.ends_with(".localhost") || host.ends_with(".local") {
        return Err(format!("Refusing private/loopback host: {host}"));
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(format!("Refusing non-public IP address: {ip}"));
        }
        return Ok(());
    }
    let port = parsed.port_or_known_default().unwrap_or(443);
    if let Ok(Ok(addrs)) = tokio::time::timeout(
        Duration::from_secs(5),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    {
        for addr in addrs {
            if is_forbidden_ip(addr.ip()) {
                return Err(format!("Refusing host resolving to private IP: {host}"));
            }
        }
    }
    Ok(())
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

async fn find_owned_sub(file_path: PathBuf, sub_id: String, owner_str: String) -> Option<Value> {
    crate::spawn_blocking(move || {
        let doc: Value = std::fs::read_to_string(&file_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_else(|| json!({"version": 1, "subs": []}));
        stored_subs(&doc).into_iter().find(|sub| {
            sub.get("id").and_then(Value::as_str) == Some(sub_id.as_str())
                && owner_matches(sub, &owner_str)
        })
    })
    .await
    .ok()
    .flatten()
}

pub(crate) async fn handle(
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
    let owner_str = owner_id.to_string();
    let config_dir = routes.config_dir();
    let file_path = store_path(routes);

    match route {
        WebhookRoute::List => {
            let subs = crate::spawn_blocking(move || {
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
            if let Err(detail) = validate_public_webhook_url(&url).await {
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
            let write_entry = stored_entry.clone();
            let write_res = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({"version": 1, "subs": []}),
                    false,
                    |current| -> Result<(Option<Value>, ()), ()> {
                        let mut subs = stored_subs(&current);
                        subs.push(write_entry);
                        Ok((Some(json!({"version": 1, "subs": subs})), ()))
                    },
                )
            })
            .await;
            match write_res {
                Ok(Ok(())) => Some(v4_json_response(
                    method,
                    StatusCode::CREATED,
                    &json!({"subscription": Value::Object(public_with_secret)}),
                    request_id,
                )),
                Ok(Err(JsonFileError::Io(msg) | JsonFileError::Corrupt(msg))) => {
                    Some(v4_internal_error(method, &msg, path, request_id))
                }
                Ok(Err(JsonFileError::Mutator(()))) | Err(_) => Some(v4_internal_error(
                    method,
                    "Failed to save webhook subscription",
                    path,
                    request_id,
                )),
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
                        if let Err(detail) = validate_public_webhook_url(&u).await {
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

            let sub_id_clone = sub_id.clone();
            let result = crate::spawn_blocking(move || {
                update_json_file_atomic(
                    &file_path,
                    json!({"version": 1, "subs": []}),
                    false,
                    |current| -> Result<(Option<Value>, Option<Value>), ()> {
                        let mut subs = stored_subs(&current);
                        let mut updated_out: Option<Value> = None;
                        for sub in &mut subs {
                            if sub.get("id").and_then(Value::as_str) == Some(sub_id_clone.as_str())
                                && owner_matches(sub, &owner_str)
                            {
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
                                updated_out = Some(Value::Object(resp_sub));
                                break;
                            }
                        }
                        if updated_out.is_some() {
                            Ok((Some(json!({"version": 1, "subs": subs})), updated_out))
                        } else {
                            Ok((None, None))
                        }
                    },
                )
            })
            .await;

            match result {
                Ok(Ok(Some(sub))) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"subscription": sub}),
                    request_id,
                )),
                Ok(Ok(None)) => Some(v4_not_found(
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
                    "Failed to update subscription",
                    path,
                    request_id,
                )),
            }
        }
        WebhookRoute::Test(sub_id) => {
            let Some(sub) = find_owned_sub(file_path, sub_id.clone(), owner_str).await else {
                return Some(v4_not_found(
                    method,
                    "Subscription not found",
                    path,
                    request_id,
                ));
            };
            let channel = sub
                .get("channel")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty() && *s != "*")
                .unwrap_or("webhook");
            let receipt = deliver_single_webhook(
                &config_dir,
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
            if find_owned_sub(file_path, sub_id.clone(), owner_str.clone())
                .await
                .is_none()
            {
                return Some(v4_not_found(
                    method,
                    "Subscription not found",
                    path,
                    request_id,
                ));
            }
            let limit = query_param(query, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .filter(|&n| n > 0);
            let deliveries_file = deliveries_path_for(&config_dir);
            let sub_id_clone = sub_id.clone();
            let deliveries = crate::spawn_blocking(move || {
                let doc: Value = std::fs::read_to_string(&deliveries_file)
                    .ok()
                    .and_then(|text| serde_json::from_str(&text).ok())
                    .unwrap_or_else(|| json!({"version": 1, "deliveries": []}));
                let mut items: Vec<Value> = doc
                    .get("deliveries")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|item| {
                        item.get("subscription_id").and_then(Value::as_str)
                            == Some(sub_id_clone.as_str())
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
            })
            .await
            .unwrap_or_default();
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
            let sub_id_clone = sub_id.clone();
            let result = crate::spawn_blocking(move || {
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
