//! Conversation rename, settings patch, delete, restore, and clone handlers.

use super::*;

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
            let cmd_id = format!("conv-delete-cancel:{owner_id}:{task_id}:{now_ms}");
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
                let _ = routes
                    .command(
                        "record.put",
                        put,
                        Some(format!("del-sig-resolve:{namespace}:{key}:{now_s}")),
                    )
                    .await;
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
