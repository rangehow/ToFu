//! Conversation rename, settings patch, delete, restore, and clone handlers.

use super::*;

/// Matches `tofu_db::receipt::MAX_RECEIPT_COMMAND_ID_BYTES` and SQL authority's
/// 200-char receipt `command_id` limit (stricter than storage.v2's 256-byte wire limit).
const MAX_RECEIPT_COMMAND_ID_BYTES: usize = 200;

fn content_addressed_command_id(
    operation: &str,
    owner_user_id: i64,
    candidate_prefix: &str,
    fallback_prefix: &str,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let mut envelope = Map::with_capacity(3);
    envelope.insert("operation".to_owned(), Value::String(operation.to_owned()));
    envelope.insert("owner_user_id".to_owned(), Value::from(owner_user_id));
    envelope.insert("payload".to_owned(), Value::Object(payload));
    let envelope = Value::Object(envelope);
    let digest = sorted_json_sha256_hex(&envelope);
    let mut payload_out = Map::new();
    if let Value::Object(mut map) = envelope {
        if let Some(Value::Object(inner)) = map.remove("payload") {
            payload_out = inner;
        }
    }
    let candidate = format!("{candidate_prefix}:{}", &digest[..16]);
    let cmd_id = if candidate.len() <= MAX_RECEIPT_COMMAND_ID_BYTES
        && !candidate.bytes().any(|b| b.is_ascii_control())
    {
        candidate
    } else {
        format!("{fallback_prefix}:{digest}")
    };
    (payload_out, cmd_id)
}

fn conv_delete_cancel_command_id(
    owner_id: i64,
    task_id: &str,
    now_ms: i64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let candidate_prefix = format!("conv-delete-cancel:{owner_id}:{task_id}:{now_ms}");
    let fallback_prefix = format!("conv-delete-cancel:{owner_id}:{now_ms}");
    content_addressed_command_id(
        "worker_job.request_cancel",
        owner_id,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

fn deleted_signal_resolve_command_id(
    owner_id: i64,
    namespace: &str,
    key: &str,
    now_s: f64,
    payload: Map<String, Value>,
) -> (Map<String, Value>, String) {
    let candidate_prefix = format!("del-sig-resolve:{namespace}:{key}:{now_s}");
    let fallback_prefix = format!("del-sig-resolve:{owner_id}");
    content_addressed_command_id(
        "record.put",
        owner_id,
        &candidate_prefix,
        &fallback_prefix,
        payload,
    )
}

// ── Conversation metadata, settings, delete, restore, clone mutations ─

pub(super) async fn handle_rename_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["title"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let raw_title = py_truthy_str(parsed.get("title"));
    let trimmed = raw_title.trim();
    if trimmed.is_empty() {
        return v4_bad_request(method, "title is empty", path, request_id);
    }
    let title: String = trimmed
        .chars()
        .take(TITLE_MAX_CHARS)
        .collect::<String>()
        .trim_end()
        .to_owned();
    persist_title(
        routes, owner_id, conv_id, method, path, headers, title, request_id,
    )
    .await
}

pub(in crate::routes) async fn persist_title(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    title: String,
    request_id: &str,
) -> Response<BoxBody> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), json!({"title": title}));
    let cmd_id = http_idempotency_command_id(
        "conversation.metadata.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.metadata.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let applied = result.as_object().is_some_and(|obj| {
        obj.get("applied").and_then(Value::as_bool) == Some(true)
            && obj.get("missing").and_then(Value::as_bool) != Some(true)
    });
    if !applied {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({"title": title}), request_id)
}

pub(super) async fn handle_patch_settings(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let updates = match parse_json_body(body, headers, false, false, None) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    if updates.is_empty() {
        return v4_bad_request(method, "No settings provided", path, request_id);
    }
    if updates.contains_key("touchUpdatedAt") {
        return v4_bad_request(
            method,
            "Browsing cannot mutate conversation recency",
            path,
            request_id,
        );
    }
    let revoke_desktop = ["desktopEnabled", "desktopControlEnabled"]
        .iter()
        .any(|key| updates.get(*key).is_some_and(|value| value != true));
    let filtered = public_settings(Some(&Value::Object(updates)), false);
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), filtered);
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Conversation not found", path, request_id);
    }
    if obj.get("applied").and_then(Value::as_bool) != Some(true) {
        return v4_conflict(method, "conversation_changed", path, request_id);
    }
    if revoke_desktop {
        routes
            .desktop_commands
            .revoke_desktop_steps(owner_id, conv_id);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

pub(super) async fn conversation_has_active_worker_job(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("task_kinds".to_owned(), json!([CONVERSATION_TASK_KIND]));
    let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await else {
        return false;
    };
    rows.iter().any(|row| {
        let Some(obj) = row.as_object() else {
            return false;
        };
        if let Some(uid) = obj.get("userId").and_then(Value::as_i64) {
            if uid != owner_id {
                return false;
            }
        }
        obj.get("conversationId")
            .or_else(|| obj.get("convId"))
            .and_then(Value::as_str)
            == Some(conv_id)
    })
}

/// Stop the resident turn bound to a conversation before deleting it. The
/// abort is best-effort: the durable delete still proceeds if the task already
/// settled.
async fn abort_active_conversation_jobs(routes: &NativeRoutes, owner_id: i64, conv_id: &str) {
    let mut payload = Map::new();
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "task_kinds".to_owned(),
        json!([CONVERSATION_TASK_KIND, "conversation-plan"]),
    );
    let Ok(Value::Array(rows)) = routes.query("worker_job.active.list", payload).await else {
        return;
    };
    let now_ms = crate::routes::now_millis();
    for row in rows.iter().filter_map(Value::as_object) {
        let same_conversation = row
            .get("conversationId")
            .or_else(|| row.get("convId"))
            .and_then(Value::as_str)
            == Some(conv_id);
        if !same_conversation {
            continue;
        }
        if let Some(task_id) = row
            .get("taskId")
            .or_else(|| row.get("task_id"))
            .and_then(Value::as_str)
        {
            let cancel_payload = Map::from_iter([
                ("task_id".to_owned(), Value::String(task_id.to_owned())),
                ("user_id".to_owned(), Value::from(owner_id)),
                ("now_ms".to_owned(), Value::from(now_ms)),
                (
                    "reason".to_owned(),
                    Value::String("conversation_deleted".to_owned()),
                ),
            ]);
            let (cancel_payload, cmd_id) =
                conv_delete_cancel_command_id(owner_id, task_id, now_ms, cancel_payload);
            let _ = routes
                .command("worker_job.request_cancel", cancel_payload, Some(cmd_id))
                .await;
            if let Some(port) = routes.task_execution().cloned() {
                let task_id_owned = task_id.to_owned();
                let _ = crate::spawn_blocking(move || {
                    let _ = port.abort_task(owner_id, &task_id_owned);
                })
                .await;
            }
        }
    }
}

async fn cancel_conversation_device_waits(routes: &NativeRoutes, owner_id: i64, conv_id: &str) {
    let prefix = format!("{owner_id}:");
    let mut after_key = String::new();
    let mut matching_pointers: Vec<(String, i64, String)> = Vec::new();
    loop {
        let mut list_payload = Map::new();
        list_payload.insert(
            "namespace".to_owned(),
            Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
        );
        list_payload.insert("prefix".to_owned(), Value::String(prefix.clone()));
        list_payload.insert("after_key".to_owned(), Value::String(after_key.clone()));
        list_payload.insert("limit".to_owned(), Value::from(1000));
        list_payload.insert("user_id".to_owned(), Value::from(owner_id));
        let Ok(Value::Array(rows)) = routes.query("record.list", list_payload).await else {
            return;
        };
        if rows.is_empty() {
            break;
        }
        let mut last_key = String::new();
        for row in &rows {
            let Some(obj) = row.as_object() else {
                continue;
            };
            let Some(key) = obj.get("key").and_then(Value::as_str) else {
                continue;
            };
            last_key = key.to_owned();
            let version = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
            let Some(val) = obj.get("value").and_then(Value::as_object) else {
                continue;
            };
            if val.get("conversationId").and_then(Value::as_str) == Some(conv_id) {
                if let Some(wait_id) = val.get("waitId").and_then(Value::as_str) {
                    matching_pointers.push((key.to_owned(), version, wait_id.to_owned()));
                }
            }
        }
        if rows.len() < 1000 || last_key.is_empty() || last_key == after_key {
            break;
        }
        after_key = last_key;
    }

    for (pointer_key, pointer_version, wait_id) in matching_pointers {
        let wait_key = format!("{owner_id}:{wait_id}");
        for _ in 0..4 {
            let mut get_payload = Map::new();
            get_payload.insert(
                "namespace".to_owned(),
                Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
            );
            get_payload.insert("key".to_owned(), Value::String(wait_key.clone()));
            get_payload.insert("user_id".to_owned(), Value::from(owner_id));
            match routes.query("record.get", get_payload).await {
                Ok(Value::Null) => {
                    let mut del_payload = Map::new();
                    del_payload.insert(
                        "namespace".to_owned(),
                        Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                    );
                    del_payload.insert("key".to_owned(), Value::String(pointer_key.clone()));
                    del_payload.insert("expected_version".to_owned(), Value::from(pointer_version));
                    del_payload.insert("user_id".to_owned(), Value::from(owner_id));
                    let cmd_id = random_hex(12).ok().map(|h| format!("device-wait-del:{h}"));
                    let _ = routes.command("record.delete", del_payload, cmd_id).await;
                    break;
                }
                Ok(Value::Object(row)) => {
                    let ver = row.get("version").and_then(Value::as_i64).unwrap_or(0);
                    let Some(mut val) = row.get("value").and_then(Value::as_object).cloned() else {
                        break;
                    };
                    if val.get("state").and_then(Value::as_str) != Some("pending") {
                        break;
                    }
                    val.insert("state".to_owned(), Value::String("cancelled".to_owned()));
                    val.insert("closedAt".to_owned(), Value::from(now_millis()));
                    val.insert(
                        "closeReason".to_owned(),
                        Value::String("conversation_deleted".to_owned()),
                    );
                    val.insert("delivery".to_owned(), Value::Null);
                    let mut put_payload = Map::new();
                    put_payload.insert(
                        "namespace".to_owned(),
                        Value::String(DEVICE_WAIT_NAMESPACE.to_owned()),
                    );
                    put_payload.insert("key".to_owned(), Value::String(wait_key.clone()));
                    put_payload.insert("value".to_owned(), Value::Object(val));
                    put_payload.insert("expected_version".to_owned(), Value::from(ver));
                    put_payload.insert("user_id".to_owned(), Value::from(owner_id));
                    let cmd_id = random_hex(12)
                        .ok()
                        .map(|h| format!("device-wait-cancel:{h}"));
                    match routes.command("record.put", put_payload, cmd_id).await {
                        Ok(_) => {
                            let mut del_payload = Map::new();
                            del_payload.insert(
                                "namespace".to_owned(),
                                Value::String(DEVICE_WAIT_PENDING_NAMESPACE.to_owned()),
                            );
                            del_payload
                                .insert("key".to_owned(), Value::String(pointer_key.clone()));
                            del_payload.insert(
                                "expected_version".to_owned(),
                                Value::from(pointer_version),
                            );
                            del_payload.insert("user_id".to_owned(), Value::from(owner_id));
                            let del_cmd =
                                random_hex(12).ok().map(|h| format!("device-wait-del:{h}"));
                            let _ = routes.command("record.delete", del_payload, del_cmd).await;
                            break;
                        }
                        Err(err) if err.code == "database_conflict" => continue,
                        Err(_) => break,
                    }
                }
                _ => break,
            }
        }
    }
}

fn conversation_lifecycle_payload(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
    principal: Option<&AuthContext>,
) -> Map<String, Value> {
    let mut payload = Map::from_iter([
        ("conv_id".to_owned(), Value::from(conv_id)),
        ("user_id".to_owned(), Value::from(owner_id)),
    ]);
    if routes.store.bound_sqlite_owner().is_some() {
        let tenant = crate::routes::tenant_id_str(principal);
        if !tenant.is_empty() {
            payload.insert("tenant_id".to_owned(), Value::String(tenant));
        }
    }
    payload
}

pub(super) async fn handle_delete_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if conversation_has_active_worker_job(routes, owner_id, conv_id).await {
        abort_active_conversation_jobs(routes, owner_id, conv_id).await;
    }
    let payload = conversation_lifecycle_payload(routes, owner_id, conv_id, principal);
    let cmd_id = http_idempotency_command_id(
        "conversation.delete",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.delete", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, true)),
    };
    let Some(obj) = result.as_object() else {
        return Some(v4_not_found(
            method,
            "Conversation not found",
            path,
            request_id,
        ));
    };
    if obj.get("deleted").and_then(Value::as_bool) != Some(true) {
        return Some(v4_not_found(
            method,
            "Conversation not found",
            path,
            request_id,
        ));
    }
    routes
        .desktop_commands
        .revoke_desktop_steps(owner_id, conv_id);
    routes.notify_conv_changed(owner_id, conv_id, None, true);
    cancel_conversation_device_waits(routes, owner_id, conv_id).await;
    resolve_deleted_conversation_watchdog_signals(routes, owner_id, conv_id).await;
    let deleted_at = obj.get("deletedAt").cloned().unwrap_or(Value::Null);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "recoverable": true,
            "deletedAt": deleted_at,
        }),
        request_id,
    ))
}

/// Auto-resolve open watchdog fault signals belonging to a deleted conversation
/// so deleted chats and throwaway probe conversations do not leave stale alarms
/// in Office or keep waking the Watchdog LLM.
async fn resolve_deleted_conversation_watchdog_signals(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) {
    let now_s = crate::routes::now_seconds();
    for (namespace, prefix) in [
        ("watchdog.signals.v1", "sig:".to_owned()),
        ("router.watchdog.open.v1", format!("{owner_id}:")),
    ] {
        let mut cursor = String::new();
        loop {
            let mut q = Map::new();
            q.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
            q.insert("user_id".to_owned(), Value::from(owner_id));
            q.insert("prefix".to_owned(), Value::String(prefix.clone()));
            q.insert("after_key".to_owned(), Value::String(cursor.clone()));
            q.insert("limit".to_owned(), Value::from(200));
            let Ok(raw) = routes.query("record.list", q).await else {
                break;
            };
            let items = raw
                .get("items")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = items.len();
            for row in &items {
                let Some(key) = row.get("key").and_then(Value::as_str) else {
                    continue;
                };
                cursor = key.to_owned();
                let Some(mut val) = row.get("value").and_then(Value::as_object).cloned() else {
                    continue;
                };
                if val.get("status").and_then(Value::as_str) == Some("resolved") {
                    continue;
                }
                let sig_conv = val
                    .get("conversation_id")
                    .or_else(|| val.get("conversationId"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if sig_conv != conv_id {
                    continue;
                }
                val.insert("status".to_owned(), Value::String("resolved".to_owned()));
                val.insert(
                    "resolution".to_owned(),
                    Value::String("conversation_deleted".to_owned()),
                );
                val.insert("resolved_at".to_owned(), Value::from(now_s));
                let mut put = Map::new();
                put.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
                put.insert("user_id".to_owned(), Value::from(owner_id));
                put.insert("key".to_owned(), Value::String(key.to_owned()));
                put.insert("value".to_owned(), Value::Object(val));
                if let Some(ver) = row.get("version").and_then(Value::as_i64) {
                    put.insert("expected_version".to_owned(), Value::from(ver));
                }
                let (put, cmd_id) =
                    deleted_signal_resolve_command_id(owner_id, namespace, key, now_s, put);
                let _ = routes.command("record.put", put, Some(cmd_id)).await;
            }
            let has_more = raw
                .get("has_more")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !has_more || count == 0 {
                break;
            }
        }
    }
}

pub(super) async fn handle_restore_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let payload = conversation_lifecycle_payload(routes, owner_id, conv_id, principal);
    let cmd_id = http_idempotency_command_id(
        "conversation.restore",
        owner_id,
        conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.restore", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Deleted conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Deleted conversation not found", path, request_id);
    }
    if obj.get("conflict").and_then(Value::as_bool) == Some(true)
        || obj.get("restored").and_then(Value::as_bool) != Some(true)
    {
        return v4_conflict(method, "conversation_id_conflict", path, request_id);
    }
    let rev = int_field(obj, "rev");
    let turn_count = int_field(obj, "turnCount");
    routes.notify_conv_changed(owner_id, conv_id, Some(rev), false);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "restored": true,
            "rev": rev,
            "turnCount": turn_count,
        }),
        request_id,
    )
}

pub(super) async fn handle_clone_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conversationId", "title"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let dest_id = py_truthy_str(parsed.get("conversationId"))
        .trim()
        .to_owned();
    if dest_id.is_empty() || dest_id.chars().count() > 256 {
        return v4_bad_request(
            method,
            "A destination conversationId is required",
            path,
            request_id,
        );
    }
    let custom_title = match parsed.get("title") {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => {
            return v4_bad_request(method, "title must be a non-empty string", path, request_id);
        }
    };

    let mut payload = conversation_lifecycle_payload(routes, owner_id, conv_id, principal);
    payload.insert(
        "destination_conv_id".to_owned(),
        Value::String(dest_id.clone()),
    );
    if let Some(title) = custom_title {
        payload.insert("title".to_owned(), Value::String(title));
    }
    let cmd_id =
        http_idempotency_command_id("conversation.clone", owner_id, conv_id, headers, request_id);
    let result = match routes
        .command("conversation.clone", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, true),
    };
    let Some(obj) = result.as_object() else {
        return v4_not_found(method, "Source conversation not found", path, request_id);
    };
    if obj.get("missing").and_then(Value::as_bool) == Some(true) {
        return v4_not_found(method, "Source conversation not found", path, request_id);
    }
    if obj.get("busy").and_then(Value::as_bool) == Some(true) {
        return v4_conflict(method, "conversation_active", path, request_id);
    }
    if obj.get("cloned").and_then(Value::as_bool) != Some(true) {
        return v4_conflict(method, "conversation_clone_failed", path, request_id);
    }
    let turn_count = int_field(obj, "turnCount");
    let archive_count = int_field(obj, "archiveCount");
    routes.notify_conv_changed(owner_id, &dest_id, Some(0), false);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "conversationId": dest_id,
            "turnCount": turn_count,
            "archiveCount": archive_count,
            "rev": 0,
        }),
        request_id,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn is_lower_hex_of_len(s: &str, len: usize) -> bool {
        s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    #[test]
    fn conv_delete_cancel_command_id_is_content_addressed_and_bounded() {
        let ts = 1_765_967_755_118i64;
        let p1 = Map::from_iter([
            ("task_id".into(), json!("task-1")),
            ("user_id".into(), json!(7)),
            ("now_ms".into(), json!(ts)),
            ("reason".into(), json!("conversation_deleted")),
        ]);
        let p2 = Map::from_iter([
            ("reason".into(), json!("conversation_deleted")),
            ("now_ms".into(), json!(ts)),
            ("user_id".into(), json!(7)),
            ("task_id".into(), json!("task-1")),
        ]);

        let (ret1, id1) = conv_delete_cancel_command_id(7, "task-1", ts, p1.clone());
        let (_, id2) = conv_delete_cancel_command_id(7, "task-1", ts, p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix("conv-delete-cancel:7:task-1:1765967755118:")
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(is_lower_hex_of_len(suffix, 16));

        let mut p_changed = p1.clone();
        p_changed.insert("reason".into(), json!("owner_forced_delete"));
        let (_, id_changed) = conv_delete_cancel_command_id(7, "task-1", ts, p_changed);
        assert_ne!(id1, id_changed, "same-ms distinct payload must differ");

        let (_, id_owner) = conv_delete_cancel_command_id(8, "task-1", ts, p1.clone());
        assert_ne!(id1, id_owner);

        let (_, id_ts) = conv_delete_cancel_command_id(7, "task-1", ts + 1, p1.clone());
        assert_ne!(id1, id_ts);

        for bad_task in [
            "t".repeat(250),
            "任".repeat(100),
            "task\0bad".to_owned(),
            "task\nbad".to_owned(),
        ] {
            let (_, fb1) = conv_delete_cancel_command_id(7, &bad_task, ts, p1.clone());
            let (_, fb2) = conv_delete_cancel_command_id(7, &bad_task, ts, p1.clone());
            let mut p_diff = p1.clone();
            p_diff.insert("reason".into(), json!("other"));
            let (_, fb_diff) = conv_delete_cancel_command_id(7, &bad_task, ts, p_diff);
            assert_eq!(fb1, fb2);
            assert_ne!(fb1, fb_diff);
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let fb_suffix = fb1
                .strip_prefix("conv-delete-cancel:7:1765967755118:")
                .unwrap_or_else(|| panic!("unexpected fallback {fb1}"));
            assert!(is_lower_hex_of_len(fb_suffix, 64));
        }

        let (_, fb_extreme) =
            conv_delete_cancel_command_id(i64::MIN, &"t".repeat(250), i64::MIN, p1);
        assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    }

    #[test]
    fn deleted_signal_resolve_command_id_is_content_addressed_and_bounded() {
        let now_s = 1_765_967_755.25f64;
        let p1 = Map::from_iter([
            ("namespace".into(), json!("watchdog.signals.v1")),
            ("user_id".into(), json!(7)),
            ("key".into(), json!("sig:abc")),
            (
                "value".into(),
                json!({
                    "status": "resolved",
                    "resolution": "conversation_deleted",
                    "resolved_at": now_s,
                    "detail": {"b": 2, "a": 1},
                }),
            ),
            ("expected_version".into(), json!(3)),
        ]);
        let p2 = Map::from_iter([
            ("expected_version".into(), json!(3)),
            (
                "value".into(),
                json!({
                    "detail": {"a": 1, "b": 2},
                    "resolved_at": now_s,
                    "resolution": "conversation_deleted",
                    "status": "resolved",
                }),
            ),
            ("key".into(), json!("sig:abc")),
            ("user_id".into(), json!(7)),
            ("namespace".into(), json!("watchdog.signals.v1")),
        ]);

        let (ret1, id1) = deleted_signal_resolve_command_id(
            7,
            "watchdog.signals.v1",
            "sig:abc",
            now_s,
            p1.clone(),
        );
        let (_, id2) =
            deleted_signal_resolve_command_id(7, "watchdog.signals.v1", "sig:abc", now_s, p2);
        assert_eq!(ret1, p1);
        assert_eq!(id1, id2, "key insertion order must not change cmd_id");
        let suffix = id1
            .strip_prefix(&format!(
                "del-sig-resolve:watchdog.signals.v1:sig:abc:{now_s}:"
            ))
            .expect("short cmd_id preserves prefix and appends digest");
        assert!(is_lower_hex_of_len(suffix, 16));

        let mut p_changed = p1.clone();
        p_changed.insert(
            "value".into(),
            json!({"status": "resolved", "resolution": "other", "resolved_at": now_s}),
        );
        let (_, id_changed) = deleted_signal_resolve_command_id(
            7,
            "watchdog.signals.v1",
            "sig:abc",
            now_s,
            p_changed,
        );
        assert_ne!(id1, id_changed, "same-second distinct payload must differ");

        let mut p_ver = p1.clone();
        p_ver.insert("expected_version".into(), json!(4));
        let (_, id_ver) =
            deleted_signal_resolve_command_id(7, "watchdog.signals.v1", "sig:abc", now_s, p_ver);
        assert_ne!(id1, id_ver);

        for (ns, key, ts) in [
            ("watchdog.signals.v1".to_owned(), "k".repeat(250), now_s),
            ("n".repeat(250), "sig:abc".to_owned(), now_s),
            ("watchdog.signals.v1".to_owned(), "警".repeat(100), now_s),
            (
                "watchdog.signals.v1".to_owned(),
                "sig\0bad".to_owned(),
                now_s,
            ),
            ("watchdog\nsignals".to_owned(), "sig:abc".to_owned(), now_s),
            (
                "watchdog.signals.v1".to_owned(),
                "sig:abc".to_owned(),
                f64::MAX,
            ),
        ] {
            let (_, fb1) = deleted_signal_resolve_command_id(7, &ns, &key, ts, p1.clone());
            let (_, fb2) = deleted_signal_resolve_command_id(7, &ns, &key, ts, p1.clone());
            let (_, fb_owner) = deleted_signal_resolve_command_id(8, &ns, &key, ts, p1.clone());
            assert_eq!(fb1, fb2);
            assert_ne!(fb1, fb_owner);
            assert!(fb1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(fb1.chars().count() <= MAX_RECEIPT_COMMAND_ID_BYTES);
            assert!(!fb1.bytes().any(|b| b.is_ascii_control()));
            let fb_suffix = fb1
                .strip_prefix("del-sig-resolve:7:")
                .unwrap_or_else(|| panic!("unexpected fallback {fb1}"));
            assert!(is_lower_hex_of_len(fb_suffix, 64));
        }

        let (_, fb_extreme) = deleted_signal_resolve_command_id(
            i64::MIN,
            "watchdog.signals.v1",
            &"k".repeat(250),
            now_s,
            p1,
        );
        assert!(fb_extreme.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    }
}
