use crate::auth::AuthContext;
use crate::routes::{
    now_millis, random_hex, require_owner_id, v4_bad_request, v4_conditional_read_response,
    v4_forbidden, v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized,
    NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

use super::integrity_err;

pub(super) const DEVICE_WAIT_NAMESPACE: &str = "desktop.device_wait.v1";
pub(super) const DEVICE_WAIT_PENDING_NAMESPACE: &str = "desktop.device_wait.pending.v1";

pub(super) const DEVICE_WAIT_PAGE_ROWS: usize = 32;

pub(super) fn validate_wait_record(
    value: &Value,
    expected_owner: i64,
) -> Result<Map<String, Value>, RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid device wait record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid device wait record"));
    }
    if !matches!(
        obj.get("state").and_then(Value::as_str),
        Some("pending" | "delivered" | "cancelled" | "failed")
    ) {
        return Err(integrity_err("Invalid device wait record"));
    }
    if !obj.get("device").is_some_and(Value::is_object)
        || !obj.get("waitId").is_some_and(Value::is_string)
        || !obj.get("conversationId").is_some_and(Value::is_string)
        || !obj.get("reason").is_some_and(Value::is_string)
    {
        return Err(integrity_err("Invalid device wait record"));
    }
    Ok(obj.clone())
}

pub(super) fn validate_pending_pointer(
    value: &Value,
    expected_owner: i64,
) -> Result<(String, String), RouteStorageError> {
    let Some(obj) = value.as_object() else {
        return Err(integrity_err("Invalid device wait record"));
    };
    if obj.get("version").and_then(Value::as_i64) != Some(1)
        || obj.get("owner").and_then(Value::as_i64) != Some(expected_owner)
    {
        return Err(integrity_err("Invalid device wait record"));
    }
    let Some(wait_id) = obj
        .get("waitId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err(integrity_err("Invalid device wait record"));
    };
    let Some(conv_id) = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && s.chars().count() <= 256)
    else {
        return Err(integrity_err("Invalid device wait record"));
    };
    Ok((wait_id.to_owned(), conv_id.to_owned()))
}

pub(super) fn public_wait_view(record: &Map<String, Value>) -> Value {
    let device = record.get("device").and_then(Value::as_object);
    let public_device = json!({
        "selector": device.and_then(|d| d.get("selector")).cloned().unwrap_or(Value::Null),
        "agentId": device.and_then(|d| d.get("agentId")).cloned().unwrap_or(Value::Null),
        "name": device.and_then(|d| d.get("name")).cloned().unwrap_or(Value::Null),
    });
    json!({
        "waitId": record.get("waitId").cloned().unwrap_or(Value::Null),
        "state": record.get("state").cloned().unwrap_or(Value::Null),
        "conversationId": record.get("conversationId").cloned().unwrap_or(Value::Null),
        "device": public_device,
        "reason": record.get("reason").cloned().unwrap_or(Value::Null),
        "createdAt": record.get("createdAt").cloned().unwrap_or(Value::Null),
        "delivery": record.get("delivery").cloned().unwrap_or(Value::Null),
        "closedAt": record.get("closedAt").cloned().unwrap_or(Value::Null),
        "closeReason": record.get("closeReason").cloned().unwrap_or(Value::Null),
    })
}

pub(super) async fn handle_device_waits(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };

    // Strict validation matching `packages/tofu-front-rs/host/src/routes`
    // + `waitListQuery` in `contracts/device_waits_v1.schema.json`.
    let mut parsed_query: HashMap<String, String> = HashMap::new();
    if let Some(q) = query {
        for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
            let key = k.into_owned();
            if parsed_query.contains_key(&key) {
                return v4_bad_request(
                    method,
                    &format!("Repeated query field: {key}"),
                    path,
                    request_id,
                );
            }
            parsed_query.insert(key, v.into_owned());
        }
    }
    let mut unexpected: Vec<&str> = parsed_query
        .keys()
        .map(String::as_str)
        .filter(|key| *key != "includeClosed" && *key != "cursor")
        .collect();
    if !unexpected.is_empty() {
        unexpected.sort_unstable();
        let formatted: Vec<String> = unexpected.iter().map(|k| format!("'{k}'")).collect();
        let verb = if formatted.len() == 1 { "was" } else { "were" };
        return v4_bad_request(
            method,
            &format!(
                "Invalid device wait waitListQuery (waitListQuery): Additional properties are not allowed ({} {verb} unexpected)",
                formatted.join(", ")
            ),
            path,
            request_id,
        );
    }
    let include_closed = match parsed_query.get("includeClosed") {
        None => false,
        Some(v) if v == "true" => true,
        Some(v) if v == "false" => false,
        Some(v) => {
            return v4_bad_request(
                method,
                &format!(
                    "Invalid device wait waitListQuery (includeClosed): '{v}' is not one of ['true', 'false']"
                ),
                path,
                request_id,
            );
        }
    };
    let cursor = match parsed_query.get("cursor") {
        None => None,
        Some(c) if !c.is_empty() && c.chars().count() <= 289 => Some(c.as_str()),
        Some(_) => {
            return v4_bad_request(
                method,
                "Invalid device wait waitListQuery (cursor): invalid cursor",
                path,
                request_id,
            );
        }
    };

    let prefix = format!("{owner}:");
    let after_key = cursor.map(|c| format!("{prefix}{c}")).unwrap_or_default();
    let namespace = if include_closed {
        DEVICE_WAIT_NAMESPACE
    } else {
        DEVICE_WAIT_PENDING_NAMESPACE
    };

    let mut payload = Map::new();
    payload.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
    payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
    payload.insert("after_key".to_owned(), Value::String(after_key));
    payload.insert(
        "limit".to_owned(),
        Value::from((DEVICE_WAIT_PAGE_ROWS + 1) as i64),
    );
    payload.insert("user_id".to_owned(), Value::from(owner));

    let raw = match routes.query("record.list", payload).await {
        Ok(value) => value,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    let Some(rows) = raw.as_array() else {
        return v4_storage_problem(
            method,
            &integrity_err("Invalid device wait page"),
            path,
            request_id,
            false,
        );
    };
    if rows.len() > DEVICE_WAIT_PAGE_ROWS + 1 {
        return v4_storage_problem(
            method,
            &integrity_err("Invalid device wait page"),
            path,
            request_id,
            false,
        );
    }

    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            return v4_storage_problem(
                method,
                &integrity_err("Device wait page escaped its owner"),
                path,
                request_id,
                false,
            );
        };
        if !key.starts_with(&prefix) {
            return v4_storage_problem(
                method,
                &integrity_err("Device wait page escaped its owner"),
                path,
                request_id,
                false,
            );
        }
    }

    let mut waits = Vec::new();
    let take_count = rows.len().min(DEVICE_WAIT_PAGE_ROWS);
    for row in &rows[..take_count] {
        let Some(obj) = row.as_object() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        if obj
            .get("version")
            .and_then(Value::as_i64)
            .is_none_or(|v| v < 1)
        {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        }
        let Some(val) = obj.get("value") else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        if include_closed {
            match validate_wait_record(val, owner) {
                Ok(record) => waits.push(public_wait_view(&record)),
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            }
        } else {
            let (wait_id, expected_conv_id) = match validate_pending_pointer(val, owner) {
                Ok(pair) => pair,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            let mut get_payload = Map::new();
            get_payload.insert(
                "namespace".to_owned(),
                Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
            );
            get_payload.insert(
                "key".to_owned(),
                Value::String(format!("{prefix}{wait_id}")),
            );
            get_payload.insert("user_id".to_owned(), Value::from(owner));
            let wait_raw = match routes.query("record.get", get_payload).await {
                Ok(value) => value,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            if wait_raw.is_null() {
                continue;
            }
            let Some(wait_row) = wait_raw.as_object() else {
                return v4_storage_problem(
                    method,
                    &integrity_err("Invalid device wait record"),
                    path,
                    request_id,
                    false,
                );
            };
            if wait_row
                .get("version")
                .and_then(Value::as_i64)
                .is_none_or(|v| v < 1)
            {
                return v4_storage_problem(
                    method,
                    &integrity_err("Invalid device wait record"),
                    path,
                    request_id,
                    false,
                );
            }
            let Some(wait_val) = wait_row.get("value") else {
                return v4_storage_problem(
                    method,
                    &integrity_err("Invalid device wait record"),
                    path,
                    request_id,
                    false,
                );
            };
            let record = match validate_wait_record(wait_val, owner) {
                Ok(rec) => rec,
                Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
            };
            if record.get("state").and_then(Value::as_str) == Some("pending")
                && record.get("conversationId").and_then(Value::as_str)
                    == Some(expected_conv_id.as_str())
            {
                waits.push(public_wait_view(&record));
            }
        }
    }

    let next_cursor = if rows.len() > DEVICE_WAIT_PAGE_ROWS {
        rows[DEVICE_WAIT_PAGE_ROWS - 1]
            .get("key")
            .and_then(Value::as_str)
            .and_then(|k| k.strip_prefix(&prefix))
            .map(|s| Value::String(s.to_owned()))
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };

    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "waits": waits,
            "nextCursor": next_cursor,
        }),
        request_id,
    )
}

pub(super) async fn handle_device_wait_cancel(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    wait_id: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    if principal.is_none_or(|ctx| !ctx.has_scope("conversations")) {
        return v4_forbidden(method, "conversations scope required", path, request_id);
    }
    let key = format!("{owner}:{wait_id}");
    let closed_record = loop {
        let mut get_payload = Map::new();
        get_payload.insert(
            "namespace".to_owned(),
            Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
        );
        get_payload.insert("key".to_owned(), Value::String(key.clone()));
        get_payload.insert("user_id".to_owned(), Value::from(owner));

        let raw = match routes.query("record.get", get_payload).await {
            Ok(val) => val,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if raw.is_null() {
            return v4_not_found(method, "not_found", path, request_id);
        }
        let Some(row_obj) = raw.as_object() else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        let Some(version) = row_obj
            .get("version")
            .and_then(Value::as_i64)
            .filter(|&v| v >= 1)
        else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        let Some(val) = row_obj.get("value") else {
            return v4_storage_problem(
                method,
                &integrity_err("Invalid device wait record"),
                path,
                request_id,
                false,
            );
        };
        let mut record = match validate_wait_record(val, owner) {
            Ok(rec) => rec,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if record.get("state").and_then(Value::as_str) != Some("pending") {
            break record;
        }
        record.insert("state".to_owned(), Value::String("cancelled".to_owned()));
        record.insert("closedAt".to_owned(), Value::from(now_millis()));
        record.insert(
            "closeReason".to_owned(),
            Value::String("owner_cancelled".to_owned()),
        );
        record.insert("delivery".to_owned(), Value::Null);

        let cmd_suffix = match random_hex(12) {
            Ok(s) => s,
            Err(msg) => {
                let err =
                    RouteStorageError::new("database_unavailable", msg, true, Some(100), None);
                return v4_storage_problem(method, &err, path, request_id, false);
            }
        };
        let mut put_payload = Map::new();
        put_payload.insert(
            "namespace".to_owned(),
            Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
        );
        put_payload.insert("key".to_owned(), Value::String(key.clone()));
        put_payload.insert("value".to_owned(), Value::Object(record.clone()));
        put_payload.insert("expected_version".to_owned(), Value::from(version));
        put_payload.insert("user_id".to_owned(), Value::from(owner));

        match routes
            .command(
                "record.put",
                put_payload,
                Some(format!("device-wait-cancel:{cmd_suffix}")),
            )
            .await
        {
            Ok(_) => {
                // Best-effort pending pointer cleanup matching `DeviceWaits._close`.
                let device_key = record
                    .get("device")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("key"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let conv_id = record
                    .get("conversationId")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if !device_key.is_empty() && !conv_id.is_empty() {
                    let pointer_key = format!("{owner}:{device_key}:{conv_id}");
                    let mut pget = Map::new();
                    pget.insert(
                        "namespace".to_owned(),
                        Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                    );
                    pget.insert("key".to_owned(), Value::String(pointer_key.clone()));
                    pget.insert("user_id".to_owned(), Value::from(owner));
                    if let Ok(Value::Object(prow)) = routes.query("record.get", pget).await {
                        let pwait = prow
                            .get("value")
                            .and_then(Value::as_object)
                            .and_then(|v| v.get("waitId"))
                            .and_then(Value::as_str);
                        let pver = prow.get("version").and_then(Value::as_i64).unwrap_or(0);
                        if pwait == Some(wait_id) && pver >= 1 {
                            if let Ok(dsuf) = random_hex(12) {
                                let mut pdel = Map::new();
                                pdel.insert(
                                    "namespace".to_owned(),
                                    Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                                );
                                pdel.insert("key".to_owned(), Value::String(pointer_key));
                                pdel.insert("expected_version".to_owned(), Value::from(pver));
                                pdel.insert("user_id".to_owned(), Value::from(owner));
                                let _ = routes
                                    .command(
                                        "record.delete",
                                        pdel,
                                        Some(format!("device-wait-pdel:{dsuf}")),
                                    )
                                    .await;
                            }
                        }
                    }
                }
                break record;
            }
            Err(error) if error.code == "database_conflict" => continue,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        }
    };

    v4_json_response(
        method,
        StatusCode::OK,
        &public_wait_view(&closed_record),
        request_id,
    )
}
