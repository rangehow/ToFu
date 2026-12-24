//! Project brain read views, watch management, checker registration, and decision promotion.

use super::*;

pub(in crate::routes) async fn read_brain_projection(
    routes: &NativeRoutes,
    owner: i64,
    project_path: &str,
) -> Result<Map<String, Value>, RouteStorageError> {
    let project_key = normalize_project_path(project_path);
    if project_key.is_empty() {
        return Ok(json!({
            "version": 1,
            "projectKey": "",
            "headSequence": 0,
            "checkpointSequence": 0,
            "workItems": [],
            "narratives": [],
            "charter": {"decisions": []},
            "checkers": [],
            "watch": [],
        })
        .as_object()
        .cloned()
        .unwrap_or_default());
    }
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("project_key".to_owned(), Value::String(project_key));
    let raw = routes.query("project_brain.get", payload).await?;
    Ok(raw.as_object().cloned().unwrap_or_default())
}

fn project_board_view(projection: &Map<String, Value>) -> Value {
    let items = projection
        .get("workItems")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut active: Vec<Value> = items
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("active"))
        .cloned()
        .collect();
    let mut recent: Vec<Value> = items
        .iter()
        .filter(|i| {
            i.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| WORK_TERMINAL_STATUSES.contains(&s))
        })
        .cloned()
        .collect();
    active.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("startedAt"))));
    recent.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("finishedAt"))));
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": json_i64(projection.get("headSequence")),
        "active": active,
        "recentOutcomes": recent,
    })
}

fn project_feed_view(projection: &Map<String, Value>, since_sequence: i64, limit: i64) -> Value {
    let mut events: Vec<Value> = projection
        .get("narratives")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|item| json_i64(item.get("sequence")) > since_sequence)
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    events.sort_by_key(|a| std::cmp::Reverse(json_i64(a.get("sequence"))));
    let take_n = (if limit == 0 { 100 } else { limit }).max(1) as usize;
    events.truncate(take_n);
    json!({
        "events": events,
        "headSequence": json_i64(projection.get("headSequence")),
    })
}

fn project_status_view(projection: &Map<String, Value>) -> Value {
    let work = projection
        .get("workItems")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let active_count = work
        .iter()
        .filter(|i| i.get("status").and_then(Value::as_str) == Some("active"))
        .count();
    let recent_count = work
        .iter()
        .filter(|i| {
            i.get("status")
                .and_then(Value::as_str)
                .is_some_and(|s| WORK_TERMINAL_STATUSES.contains(&s))
        })
        .count();
    let checker_count = projection
        .get("checkers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|c| c.get("enabled").and_then(Value::as_bool).unwrap_or(false))
                .count()
        })
        .unwrap_or(0);
    let watch_count = projection
        .get("watch")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "headSequence": json_i64(projection.get("headSequence")),
        "activeCount": active_count,
        "recentOutcomeCount": recent_count,
        "checkerCount": checker_count,
        "watchCount": watch_count,
    })
}

fn project_charter_view(projection: &Map<String, Value>) -> Value {
    let decisions = projection
        .get("charter")
        .and_then(Value::as_object)
        .and_then(|c| c.get("decisions"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "decisions": decisions,
    })
}

fn project_watch_view(projection: &Map<String, Value>) -> Value {
    let items = projection
        .get("watch")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "items": items,
    })
}

fn project_checkers_view(projection: &Map<String, Value>) -> Value {
    let mut items = projection
        .get("checkers")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    items.sort_by(|a, b| {
        let ca = a.get("checkerId").and_then(Value::as_str).unwrap_or("");
        let cb = b.get("checkerId").and_then(Value::as_str).unwrap_or("");
        let va = json_i64(a.get("version"));
        let vb = json_i64(b.get("version"));
        (ca, va).cmp(&(cb, vb))
    });
    json!({
        "project": projection.get("projectKey").and_then(Value::as_str).unwrap_or(""),
        "items": items,
    })
}

pub(super) async fn handle_brain_board(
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
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_board_view(&projection),
        request_id,
    )
}

pub(super) async fn handle_brain_feed(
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
    let since: i64 = match query_param(query, "since").filter(|s| !s.is_empty()) {
        None => 0,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    &format!("Query parameter 'since' must be an integer, got '{raw}'"),
                    path,
                    request_id,
                );
            }
        },
    };
    let limit: i64 = match query_param(query, "limit").filter(|s| !s.is_empty()) {
        None => 100,
        Some(raw) => match raw.trim().parse::<i64>() {
            Ok(v) => v,
            Err(_) => {
                return v4_bad_request(
                    method,
                    &format!("Query parameter 'limit' must be an integer, got '{raw}'"),
                    path,
                    request_id,
                );
            }
        },
    };
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_feed_view(&projection, since, limit),
        request_id,
    )
}

pub(super) async fn handle_brain_charter(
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
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_charter_view(&projection),
        request_id,
    )
}

pub(super) async fn handle_brain_status(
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
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_status_view(&projection),
        request_id,
    )
}

pub(super) async fn handle_brain_summary(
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
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let data = json!({
        "board": project_board_view(&projection),
        "status": project_status_view(&projection),
        "charter": project_charter_view(&projection),
        "watch": project_watch_view(&projection),
    });
    v4_conditional_read_response(method, headers, &data, request_id)
}

pub(super) async fn handle_brain_watch(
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
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_watch_view(&projection),
        request_id,
    )
}

pub(super) async fn handle_brain_checkers(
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
    let project_path = match require_path_arg(method, path, query, request_id) {
        Ok(p) => p,
        Err(resp) => return *resp,
    };
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    v4_conditional_read_response(
        method,
        headers,
        &project_checkers_view(&projection),
        request_id,
    )
}

pub(in crate::routes) async fn brain_command(
    routes: &NativeRoutes,
    operation: &'static str,
    project_path: &str,
    owner: i64,
    command_id: String,
    extra: Map<String, Value>,
) -> Result<Value, RouteStorageError> {
    let project_key = normalize_project_path(project_path);
    let mut payload = extra;
    payload.insert("owner_user_id".to_owned(), Value::from(owner));
    payload.insert("project_key".to_owned(), Value::String(project_key.clone()));
    let result = routes.command(operation, payload, Some(command_id)).await?;
    if let Some(hint) = result
        .as_object()
        .and_then(|obj| obj.get("pushHint"))
        .filter(|v| v.as_object().is_some_and(|m| !m.is_empty()))
    {
        routes.notify_project_push(owner, &project_key, hint);
    }
    Ok(result)
}

pub(super) async fn handle_brain_watch_add(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["conversationId", "kind", "path", "text"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let text_raw = value_as_string(parsed.get("text"));
    let text = truncate_chars(text_raw.trim(), 4000);
    if text.is_empty() {
        return v4_bad_request(method, "watch text is required", path, request_id);
    }
    let kind_raw = value_as_string(parsed.get("kind"));
    let kind = truncate_chars(
        if kind_raw.is_empty() {
            "concern"
        } else {
            &kind_raw
        },
        64,
    );
    let source_conv = truncate_chars(&value_as_string(parsed.get("conversationId")), 256);
    let item_id = format!(
        "pw_{}",
        random_hex(10).unwrap_or_else(|_| "00000000000000000000".to_owned())
    );
    let now = now_millis();
    let item = json!({
        "id": item_id,
        "kind": kind,
        "text": text,
        "status": "active",
        "sourceConversationId": source_conv,
        "createdAt": now,
        "updatedAt": now,
        "latestResult": Value::Null,
    });
    let mut extra = Map::new();
    extra.insert("item".to_owned(), item.clone());
    match brain_command(
        routes,
        "project_brain.watch.add",
        &project_path,
        owner,
        format!("project-watch-add:{item_id}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(method, StatusCode::OK, &json!({"item": item}), request_id),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

pub(super) async fn handle_brain_watch_update(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["itemId", "latestResult", "path", "status", "text"]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let item_id = value_as_string(parsed.get("itemId"));
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let Some(mut item) = projection
        .get("watch")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .find(|v| v.get("id").and_then(Value::as_str) == Some(item_id.as_str()))
        })
        .and_then(Value::as_object)
        .cloned()
    else {
        return v4_bad_request(method, "watch item not found", path, request_id);
    };
    if let Some(raw_text) = parsed.get("text").filter(|v| !v.is_null()) {
        let t = truncate_chars(value_as_string(Some(raw_text)).trim(), 4000);
        item.insert("text".to_owned(), Value::String(t));
    }
    if let Some(raw_status) = parsed.get("status").filter(|v| !v.is_null()) {
        let Some(status) = raw_status.as_str() else {
            return v4_bad_request(
                method,
                "watch status must be active or resolved",
                path,
                request_id,
            );
        };
        if !matches!(status, "active" | "resolved") {
            return v4_bad_request(
                method,
                "watch status must be active or resolved",
                path,
                request_id,
            );
        }
        item.insert("status".to_owned(), Value::String(status.to_owned()));
    }
    if let Some(latest_res) = parsed.get("latestResult").filter(|v| !v.is_null()) {
        let Some(obj) = latest_res.as_object() else {
            return v4_bad_request(method, "latestResult must be an object", path, request_id);
        };
        item.insert("latestResult".to_owned(), Value::Object(obj.clone()));
    }
    item.insert("updatedAt".to_owned(), Value::from(now_millis()));
    let item_val = Value::Object(item);
    let mut extra = Map::new();
    extra.insert("item".to_owned(), item_val.clone());
    let cmd_id = format!(
        "project-watch-update:{item_id}:{}",
        random_hex(16).unwrap_or_else(|_| request_id.to_owned())
    );
    match brain_command(
        routes,
        "project_brain.watch.update",
        &project_path,
        owner,
        cmd_id,
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"item": item_val}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

pub(super) async fn handle_brain_watch_delete(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["itemId", "path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let item_id = value_as_string(parsed.get("itemId"));
    let mut extra = Map::new();
    extra.insert("item_id".to_owned(), Value::String(item_id.clone()));
    match brain_command(
        routes,
        "project_brain.watch.delete",
        &project_path,
        owner,
        format!("project-watch-delete:{item_id}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"deleted": true}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

pub(super) async fn handle_checker_register(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["definition", "path"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let Some(def) = parsed.get("definition").and_then(Value::as_object) else {
        return v4_bad_request(method, "definition is required", path, request_id);
    };
    let checker_id = value_as_string(def.get("checkerId")).trim().to_owned();
    let version = json_i64(def.get("version"));
    let label = value_as_string(def.get("label")).trim().to_owned();
    let cwd_raw = value_as_string(def.get("cwd"));
    let cwd = if cwd_raw.trim().is_empty() {
        ".".to_owned()
    } else {
        cwd_raw.trim().to_owned()
    };
    let timeout_ms = json_i64(def.get("timeoutMs"));
    if checker_id.is_empty() || version < 1 || label.is_empty() {
        return v4_bad_request(
            method,
            "checkerId, positive version, and label are required",
            path,
            request_id,
        );
    }
    if checker_id.chars().count() > 128 || label.chars().count() > 256 {
        return v4_bad_request(
            method,
            "checkerId and label exceed their size limits",
            path,
            request_id,
        );
    }
    let Some(argv_arr) = def.get("argv").and_then(Value::as_array) else {
        return v4_bad_request(
            method,
            "argv must contain 1-32 strings of at most 4096 chars",
            path,
            request_id,
        );
    };
    if argv_arr.is_empty()
        || argv_arr.len() > 32
        || argv_arr.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.is_empty() || s.chars().count() > 4096)
        })
    {
        return v4_bad_request(
            method,
            "argv must contain 1-32 strings of at most 4096 chars",
            path,
            request_id,
        );
    }
    let Some(globs_arr) = def.get("pathGlobs").and_then(Value::as_array) else {
        return v4_bad_request(
            method,
            "pathGlobs must contain 1-64 strings of at most 4096 chars",
            path,
            request_id,
        );
    };
    if globs_arr.is_empty()
        || globs_arr.len() > 64
        || globs_arr.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.is_empty() || s.chars().count() > 4096)
        })
    {
        return v4_bad_request(
            method,
            "pathGlobs must contain 1-64 strings of at most 4096 chars",
            path,
            request_id,
        );
    }
    if cwd.chars().count() > 4096 {
        return v4_bad_request(
            method,
            "cwd must contain at most 4096 chars",
            path,
            request_id,
        );
    }
    if !(100..=3_600_000).contains(&timeout_ms) {
        return v4_bad_request(
            method,
            "timeoutMs must be between 100 and 3600000",
            path,
            request_id,
        );
    }
    let enabled = match def.get("enabled") {
        None => true,
        Some(Value::Bool(b)) => *b,
        Some(Value::Null) => false,
        Some(Value::Number(n)) => n.as_i64() != Some(0),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    };
    let normalized = json!({
        "checkerId": checker_id,
        "version": version,
        "label": label,
        "argv": argv_arr,
        "cwd": cwd,
        "pathGlobs": globs_arr,
        "timeoutMs": timeout_ms,
        "enabled": enabled,
    });
    let canon = serde_json::to_string(&normalized).unwrap_or_default();
    let digest = &sha256_hex(canon.as_bytes())[..24];
    let mut extra = Map::new();
    extra.insert("definition".to_owned(), normalized.clone());
    match brain_command(
        routes,
        "project_brain.checker.register",
        &project_path,
        owner,
        format!("project-checker-register:{checker_id}:{version}:{digest}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"checker": normalized}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}

pub(super) async fn handle_decision_promote(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&[
            "checkerRef",
            "decisionId",
            "path",
            "sourceConversationId",
            "sourceTurnId",
            "text",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(checker_ref) = parsed.get("checkerRef").and_then(Value::as_object) else {
        return v4_bad_request(method, "checkerRef is required", path, request_id);
    };
    let project_path = match require_body_path(&parsed) {
        Ok(p) => p,
        Err(err) => return project_error_response(method, path, request_id, err),
    };
    let raw_id = value_as_string(parsed.get("decisionId")).trim().to_owned();
    let decision_id = if raw_id.is_empty() {
        format!(
            "pd_{}",
            random_hex(10).unwrap_or_else(|_| "00000000000000000000".to_owned())
        )
    } else {
        raw_id
    };
    let text = value_as_string(parsed.get("text")).trim().to_owned();
    let source_conv = value_as_string(parsed.get("sourceConversationId"))
        .trim()
        .to_owned();
    let source_turn = value_as_string(parsed.get("sourceTurnId"))
        .trim()
        .to_owned();
    let checker_id = value_as_string(checker_ref.get("id"));
    let checker_version = json_i64(checker_ref.get("version"));
    if text.is_empty() {
        return v4_bad_request(method, "decision text is required", path, request_id);
    }
    if source_conv.is_empty() || source_turn.is_empty() {
        return v4_bad_request(
            method,
            "decision source conversation and turn are required",
            path,
            request_id,
        );
    }
    if decision_id.chars().count() > 128
        || text.chars().count() > 4000
        || source_conv.chars().count() > 256
        || source_turn.chars().count() > 256
    {
        return v4_bad_request(
            method,
            "decision fields exceed their size limits",
            path,
            request_id,
        );
    }
    let projection = match read_brain_projection(routes, owner, &project_path).await {
        Ok(p) => p,
        Err(err) => return v4_storage_problem(method, &err, path, request_id, false),
    };
    let found_checker = projection
        .get("checkers")
        .and_then(Value::as_array)
        .is_some_and(|arr| {
            arr.iter().any(|c| {
                c.get("checkerId").and_then(Value::as_str) == Some(checker_id.as_str())
                    && json_i64(c.get("version")) == checker_version
            })
        });
    if !found_checker {
        return v4_bad_request(method, "unknown checker version", path, request_id);
    }
    let decision = json!({
        "decisionId": decision_id,
        "text": text,
        "checkerRef": {"id": checker_id, "version": checker_version},
        "sourceConversationId": source_conv,
        "sourceTurnId": source_turn,
        "latestVerification": Value::Null,
    });
    let mut extra = Map::new();
    extra.insert("decision".to_owned(), decision.clone());
    match brain_command(
        routes,
        "project_brain.decision.promote",
        &project_path,
        owner,
        format!("project-decision-promote:{decision_id}"),
        extra,
    )
    .await
    {
        Ok(_) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"decision": decision}),
            request_id,
        ),
        Err(err) => v4_storage_problem(method, &err, path, request_id, false),
    }
}
