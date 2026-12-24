//! Task durable replay paging and live SSE stream handlers.

use super::*;

pub(in crate::routes) fn safe_replay_cursor(query: Option<&str>) -> i64 {
    query_param(query, "cursor")
        .filter(|s| !s.is_empty())
        .and_then(|s| s.trim().parse::<i64>().ok())
        .unwrap_or(0)
        .max(0)
}

pub(in crate::routes) const MAX_DURABLE_EVENT_READ: i64 = 100_000;

pub(in crate::routes) async fn read_durable_events(
    routes: &NativeRoutes,
    task_id: &str,
    since_event_id: i64,
    limit: i64,
) -> Result<Vec<(i64, Value)>, RouteStorageError> {
    let mut out = Vec::new();
    let mut after = since_event_id;
    let requested = limit.clamp(1, MAX_DURABLE_EVENT_READ) as usize;
    while out.len() < requested {
        let page_limit = (requested - out.len()).min(1000) as i64;
        let mut payload = Map::new();
        payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
        payload.insert("after_sequence".to_owned(), Value::from(after));
        payload.insert("limit".to_owned(), Value::from(page_limit));
        let raw = routes.query("event.list", payload).await?;
        let Some(rows) = raw.as_array() else {
            break;
        };
        if rows.is_empty() {
            break;
        }
        for row in rows {
            let seq = json_i64(row.get("sequence"));
            let ev = row.get("event").cloned().unwrap_or_else(|| json!({}));
            out.push((seq, ev));
        }
        after = json_i64(rows.last().and_then(|r| r.get("sequence")));
        if (rows.len() as i64) < page_limit {
            break;
        }
    }
    Ok(out)
}

pub(in crate::routes) fn project_bounded_replay_payload(
    payload: &Map<String, Value>,
) -> Map<String, Value> {
    let source_events = payload
        .get("events")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut delivered: Vec<Value> = Vec::new();
    let mut encoded_bytes: usize = 2; // "[]"
    for event in source_events.iter().take(TASK_REPLAY_HTTP_PAGE_MAX_EVENTS) {
        let event_bytes = serde_json::to_string(event).map(|s| s.len()).unwrap_or(2);
        let sep_bytes = usize::from(!delivered.is_empty());
        if !delivered.is_empty()
            && encoded_bytes + sep_bytes + event_bytes > TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES
        {
            break;
        }
        delivered.push(event.clone());
        encoded_bytes += sep_bytes + event_bytes;
    }

    let full_next_cursor = nonneg_i64(payload.get("next_cursor"));
    let page_start_cursor = (full_next_cursor - source_events.len() as i64).max(0);
    let caught_up = delivered.len() == source_events.len();
    let page_next_cursor = if caught_up {
        full_next_cursor
    } else {
        let delivered_seq = delivered
            .last()
            .and_then(Value::as_object)
            .and_then(|e| e.get("seq"))
            .and_then(Value::as_i64)
            .filter(|s| *s >= 0);
        match delivered_seq {
            Some(seq) => seq + 1,
            None => page_start_cursor + delivered.len() as i64,
        }
    };

    let mut projected = payload.clone();
    projected.insert("events".to_owned(), Value::Array(delivered));
    projected.insert("next_cursor".to_owned(), Value::from(page_next_cursor));
    projected.insert("caught_up".to_owned(), Value::Bool(caught_up));
    if let Some(Value::Object(mut cursor_state)) = projected.get("cursor").cloned() {
        cursor_state.insert("next".to_owned(), Value::from(page_next_cursor));
        projected.insert("cursor".to_owned(), Value::Object(cursor_state));
    }

    if !caught_up {
        projected.insert("done".to_owned(), Value::Bool(false));
        for field in [
            "finishedAt",
            "artifact_quality",
            "error",
            "result",
            "content",
            "thinking",
        ] {
            projected.remove(field);
        }
    }
    projected
}

fn enrich_terminal_replay(
    snapshot: &DurableSnapshot,
    payload: &Map<String, Value>,
) -> Map<String, Value> {
    if !snapshot.is_terminal() {
        return payload.clone();
    }
    let mut enriched = payload.clone();
    if !snapshot.content.is_empty() {
        enriched.insert(
            "content".to_owned(),
            Value::String(snapshot.content.clone()),
        );
    }
    if !snapshot.thinking.is_empty() {
        enriched.insert(
            "thinking".to_owned(),
            Value::String(snapshot.thinking.clone()),
        );
    }
    if let Some(err) = &snapshot.error {
        enriched.insert("error".to_owned(), err.clone());
    }
    if let Some(events) = payload.get("events").and_then(Value::as_array) {
        let mut out_events = Vec::with_capacity(events.len());
        for ev in events {
            if let Some(obj) = ev.as_object() {
                let mut cloned = obj.clone();
                if obj
                    .get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| TERMINAL_EVENT_TYPES.contains(&t))
                {
                    if !snapshot.content.is_empty() && !cloned.contains_key("content") {
                        cloned.insert(
                            "content".to_owned(),
                            Value::String(snapshot.content.clone()),
                        );
                    }
                    if !snapshot.thinking.is_empty() && !cloned.contains_key("thinking") {
                        cloned.insert(
                            "thinking".to_owned(),
                            Value::String(snapshot.thinking.clone()),
                        );
                    }
                    if let Some(err) = &snapshot.error {
                        if !cloned.contains_key("error") {
                            cloned.insert("error".to_owned(), err.clone());
                        }
                    }
                }
                out_events.push(Value::Object(cloned));
            } else {
                out_events.push(ev.clone());
            }
        }
        enriched.insert("events".to_owned(), Value::Array(out_events));
    }
    enriched
}

pub(super) async fn handle_task_events(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let durable_only = match parse_task_read_view(query) {
        Ok(flag) => flag,
        Err(detail) => return Some(v4_bad_request(method, detail, path, request_id)),
    };
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let requested_cursor = safe_replay_cursor(query);
    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(task_id) {
        let view = if durable_only {
            current_attempt::View::Durable
        } else {
            current_attempt::View::CurrentOrDurable
        };
        match current_attempt::read(routes, owner, task_id, attempt, view).await {
            Ok(current_attempt::Read::Snapshot(snapshot)) => {
                return read_task_event_page(
                    routes,
                    method,
                    path,
                    headers,
                    request_id,
                    requested_cursor,
                    TaskEventSnapshot::Native(*snapshot),
                )
                .await;
            }
            Ok(current_attempt::Read::Missing) if !durable_only => {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
            Ok(current_attempt::Read::Missing | current_attempt::Read::Fallback) => {}
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }

    if tofu_contracts::headless_client_sqlite::is_task_id(task_id)
        && (routes.route_store().bound_sqlite_owner().is_some()
            || routes.route_store().bound_tofudb_tenant().is_some())
    {
        return match read_headless_event_snapshot(routes, task_id, owner, requested_cursor).await {
            Ok(Some(snapshot)) => {
                read_task_event_page(
                    routes,
                    method,
                    path,
                    headers,
                    request_id,
                    requested_cursor,
                    snapshot,
                )
                .await
            }
            Ok(None) => Some(v4_not_found(method, "Task not found", path, request_id)),
            Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
        };
    }

    if !durable_only && has_active_worker_for_task(routes, owner, task_id).await {
        return Some(v4_native_runtime_unavailable(
            method,
            "Live task state is unavailable without an attached execution host.",
            path,
            request_id,
        ));
    }

    let owned = match owned_task_replay_record(routes, task_id, owner, false, false).await {
        Ok(res) => res,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Some((record, updated_at_ms)) = owned else {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let bounds = match read_event_bounds(routes, task_id).await {
        Ok(b) => b,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        }
    };
    let Ok(mut snapshot) =
        DurableSnapshot::from_record(task_id, owner, &record, updated_at_ms, bounds)
    else {
        return Some(v4_problem(
            method,
            StatusCode::INTERNAL_SERVER_ERROR,
            "task_snapshot_invalid",
            "Invalid task snapshot",
            "The stored task snapshot is malformed",
            path,
            request_id,
        ));
    };

    if !snapshot.is_terminal() && !snapshot.conv_id.is_empty() {
        if let Ok(Some((meta_rec, _))) =
            owned_task_replay_record(routes, task_id, owner, false, true).await
        {
            let metadata = json_object(meta_rec.get("metadata"));
            if let Some(attempt) = bound_attempt(routes, &snapshot, &metadata).await {
                if let Some(st) = attempt.get("status").and_then(Value::as_str) {
                    snapshot.status = st.to_owned();
                }
            }
        }
    }

    read_task_event_page(
        routes,
        method,
        path,
        headers,
        request_id,
        requested_cursor,
        TaskEventSnapshot::Legacy(snapshot),
    )
    .await
}

fn sse_bytes_response(body: Bytes, request_id: &str) -> Response<BoxBody> {
    let mut response = Response::new(full_body(body));
    *response.status_mut() = StatusCode::OK;
    response.headers_mut().insert(
        CONTENT_TYPE,
        http::header::HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    response.headers_mut().insert(
        CACHE_CONTROL,
        http::header::HeaderValue::from_static("no-cache"),
    );
    response.headers_mut().insert(
        http::header::HeaderName::from_static("x-accel-buffering"),
        http::header::HeaderValue::from_static("no"),
    );
    if let Ok(val) = http::header::HeaderValue::from_str(request_id) {
        response
            .headers_mut()
            .insert(http::header::HeaderName::from_static("x-request-id"), val);
    }
    response
}

enum TaskEventSnapshot {
    Native(DurableSnapshot),
    Legacy(DurableSnapshot),
    Headless {
        snapshot: DurableSnapshot,
        rows: Vec<(i64, Value)>,
        record_version: u64,
    },
}

async fn read_headless_event_snapshot(
    routes: &NativeRoutes,
    task_id: &str,
    owner: i64,
    cursor: i64,
) -> Result<Option<TaskEventSnapshot>, RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("cursor".to_owned(), Value::from(cursor));
    payload.insert(
        "limit".to_owned(),
        Value::from(DURABLE_CHAT_REPLAY_FETCH_LIMIT),
    );
    let raw = routes
        .query(
            tofu_contracts::headless_client_sqlite::REPLAY_PAGE_OPERATION,
            payload,
        )
        .await?;
    if raw.is_null() {
        return Ok(None);
    }
    let invalid = || {
        RouteStorageError::new(
            "database_protocol_error",
            "Invalid headless task replay page.",
            false,
            None,
            None,
        )
    };
    let record = raw["record"].as_object().ok_or_else(invalid)?;
    let record_version = raw["record"]["version"].as_u64().ok_or_else(invalid)?;
    let bounds = raw
        .get("bounds")
        .filter(|bounds| bounds.is_object())
        .ok_or_else(invalid)?;
    let snapshot = DurableSnapshot::from_record(
        task_id,
        owner,
        record,
        nonneg_i64(record.get("updated_at_ms")),
        event_bounds(bounds),
    )
    .map_err(|_| invalid())?;
    let rows = raw["events"]
        .as_array()
        .ok_or_else(invalid)?
        .iter()
        .map(|row| {
            let sequence = row["sequence"].as_i64().ok_or_else(invalid)?;
            let event = row
                .get("event")
                .filter(|event| event.is_object())
                .ok_or_else(invalid)?;
            Ok((sequence, event.clone()))
        })
        .collect::<Result<Vec<_>, RouteStorageError>>()?;
    Ok(Some(TaskEventSnapshot::Headless {
        snapshot,
        rows,
        record_version,
    }))
}

async fn read_task_event_page(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    request_id: &str,
    requested_cursor: i64,
    snapshot: TaskEventSnapshot,
) -> Option<Response<BoxBody>> {
    let (snapshot, needs_terminal_payload, snapshot_rows, record_version) = match snapshot {
        TaskEventSnapshot::Native(snapshot) => (snapshot, false, None, None),
        TaskEventSnapshot::Legacy(snapshot) => (snapshot, true, None, None),
        TaskEventSnapshot::Headless {
            snapshot,
            rows,
            record_version,
        } => (snapshot, true, Some(rows), Some(record_version)),
    };
    let task_id = snapshot.task_id.as_str();
    let base_cursor = snapshot.base_cursor;
    let boundary = snapshot.next_cursor;
    let effective = requested_cursor.min(boundary).max(base_cursor);
    let rows = if let Some(rows) = snapshot_rows {
        rows
    } else if effective < boundary {
        match read_durable_events(
            routes,
            task_id,
            effective - 1,
            DURABLE_CHAT_REPLAY_FETCH_LIMIT,
        )
        .await
        {
            Ok(items) => items,
            Err(_) => {
                return Some(v4_problem(
                    method,
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal_error",
                    "Internal server error",
                    "Internal server error",
                    path,
                    request_id,
                ));
            }
        }
    } else {
        Vec::new()
    };

    let mut events = Vec::new();
    for (seq, ev_val) in rows {
        if seq < effective || seq >= boundary {
            continue;
        }
        let Some(mut ev_obj) = ev_val.as_object().cloned() else {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                "Internal server error",
                "Internal server error",
                path,
                request_id,
            ));
        };
        ev_obj.insert("seq".to_owned(), Value::from(seq));
        events.push(Value::Object(ev_obj));
    }

    let mut replay = Map::new();
    replay.insert(
        "format".to_owned(),
        Value::String(TASK_REPLAY_FORMAT.to_owned()),
    );
    replay.insert("events".to_owned(), Value::Array(events));
    replay.insert("next_cursor".to_owned(), Value::from(boundary.max(0)));
    replay.insert("status".to_owned(), Value::String(snapshot.status.clone()));
    replay.insert("done".to_owned(), Value::Bool(snapshot.is_terminal()));
    replay.insert(
        "cursor".to_owned(),
        json!({
            "requested": requested_cursor.max(0),
            "next": boundary.max(0),
            "reset": effective != requested_cursor,
        }),
    );
    replay.insert("taskId".to_owned(), Value::String(snapshot.task_id.clone()));
    replay.insert("createdAt".to_owned(), Value::from(snapshot.created_at_ms));
    let updated_val = if snapshot.updated_at_ms != 0 {
        snapshot.updated_at_ms
    } else {
        snapshot.created_at_ms
    };
    replay.insert("updatedAt".to_owned(), Value::from(updated_val));
    if let Some(req_id) = snapshot
        .metadata
        .get("requestId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        replay.insert("requestId".to_owned(), Value::String(req_id.to_owned()));
    }
    if let Some(model) = snapshot
        .metadata
        .get("model")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        replay.insert("model".to_owned(), Value::String(model.to_owned()));
    }
    if snapshot.is_terminal() {
        replay.insert(
            "finishedAt".to_owned(),
            Value::from(snapshot.completed_at_ms),
        );
        if let Some(err) = &snapshot.error {
            replay.insert("error".to_owned(), err.clone());
        }
    }

    let mut projected = project_bounded_replay_payload(&replay);
    let terminal_caught_up = snapshot.is_terminal()
        && projected
            .get("caught_up")
            .and_then(Value::as_bool)
            .unwrap_or(false);
    if terminal_caught_up && !needs_terminal_payload {
        let enriched = enrich_terminal_replay(&snapshot, &replay);
        projected = project_bounded_replay_payload(&enriched);
    }
    if terminal_caught_up && needs_terminal_payload {
        let retired_conv =
            snapshot.status == RECOVERY_RETIRED_STATUS && !snapshot.conv_id.is_empty();
        let owner = snapshot.user_id;
        let bounds = (snapshot.retained_count, base_cursor, boundary);
        let full_owned =
            match owned_task_replay_record(routes, task_id, owner, true, retired_conv).await {
                Ok(Some(res)) => res,
                _ => {
                    return Some(v4_problem(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "Internal server error",
                        "Internal server error",
                        path,
                        request_id,
                    ));
                }
            };
        if record_version.is_some_and(|version| {
            full_owned.0.get("version").and_then(Value::as_u64) != Some(version)
        }) {
            return Some(super::super::v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "task_replay_changed",
                "The terminal task changed during replay.",
                path,
                request_id,
            ));
        }
        let Ok(full_snap) =
            DurableSnapshot::from_record(task_id, owner, &full_owned.0, full_owned.1, bounds)
        else {
            return Some(v4_problem(
                method,
                StatusCode::INTERNAL_SERVER_ERROR,
                "task_snapshot_invalid",
                "Invalid task snapshot",
                "The stored task snapshot is malformed",
                path,
                request_id,
            ));
        };
        let full_snap = if retired_conv {
            apply_turn_projection(routes, full_snap).await
        } else {
            full_snap
        };
        let enriched = enrich_terminal_replay(&full_snap, &replay);
        projected = project_bounded_replay_payload(&enriched);
    }

    Some(v4_conditional_read_response(
        method,
        headers,
        &Value::Object(projected),
        request_id,
    ))
}

fn synthesize_terminal_sse_line(snapshot: &DurableSnapshot) -> String {
    let mut terminal_payload = Map::new();
    terminal_payload.insert("type".to_owned(), Value::String("done".to_owned()));
    terminal_payload.insert("status".to_owned(), Value::String(snapshot.status.clone()));
    if !snapshot.content.is_empty() {
        terminal_payload.insert(
            "content".to_owned(),
            Value::String(snapshot.content.clone()),
        );
    }
    if !snapshot.thinking.is_empty() {
        terminal_payload.insert(
            "thinking".to_owned(),
            Value::String(snapshot.thinking.clone()),
        );
    }
    if let Some(err) = &snapshot.error {
        terminal_payload.insert("error".to_owned(), err.clone());
    }
    if snapshot.completed_at_ms != 0 {
        terminal_payload.insert(
            "finishedAt".to_owned(),
            json!((snapshot.completed_at_ms as f64) / 1000.0),
        );
    }
    if let Some(reason) = snapshot
        .metadata
        .get("finishReason")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        terminal_payload.insert("finishReason".to_owned(), Value::String(reason.to_owned()));
    }
    let line = serde_json::to_string(&Value::Object(terminal_payload))
        .unwrap_or_else(|_| "{\"type\":\"done\"}".into());
    format!("data: {line}\n\n")
}

pub(in crate::routes) async fn handle_task_stream(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    task_id: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let requested_cursor = safe_replay_cursor(query);
    let mut native_snapshot = None;
    if let Some(attempt) = tofu_contracts::conversation_task_read::attempt_id(task_id) {
        match current_attempt::read(
            routes,
            owner,
            task_id,
            attempt,
            current_attempt::View::CurrentOrDurable,
        )
        .await
        {
            Ok(current_attempt::Read::Snapshot(snapshot)) => native_snapshot = Some(*snapshot),
            Ok(current_attempt::Read::Missing) => {
                return Some(v4_not_found(method, "Task not found", path, request_id));
            }
            Ok(current_attempt::Read::Fallback) => {}
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }
    let (owned, is_active, native_terminal, stream_conv_id) = match native_snapshot {
        Some(snapshot) if snapshot.is_terminal() => {
            let cid = snapshot.conv_id.clone();
            (None, false, Some(snapshot), cid)
        }
        Some(snapshot) => (None, true, None, snapshot.conv_id),
        None => {
            let owned = match owned_task_replay_record(routes, task_id, owner, true, true).await {
                Ok(res) => res,
                Err(_) => {
                    return Some(v4_problem(
                        method,
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "internal_error",
                        "Internal server error",
                        "Internal server error",
                        path,
                        request_id,
                    ));
                }
            };
            let cid = owned
                .as_ref()
                .and_then(|(record, _)| {
                    record
                        .get("conv_id")
                        .and_then(Value::as_str)
                        .or_else(|| {
                            record
                                .get("metadata")
                                .and_then(Value::as_object)
                                .and_then(|m| m.get("convId").or_else(|| m.get("conv_id")))
                                .and_then(Value::as_str)
                        })
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .unwrap_or_default();
            let is_active = has_active_worker_for_task(routes, owner, task_id).await;
            (owned, is_active, None, cid)
        }
    };
    if owned.is_none() && !is_active && native_terminal.is_none() {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    }

    if *method == Method::HEAD {
        return Some(sse_bytes_response(Bytes::new(), request_id));
    }

    // Fast path for terminal tasks with small replay windows: emit directly without spawning.
    if !is_active {
        if let Some((ref record, updated_at_ms)) = owned {
            let bounds = read_event_bounds(routes, task_id)
                .await
                .unwrap_or((0, 0, 0));
            if let Ok(snapshot) =
                DurableSnapshot::from_record(task_id, owner, record, updated_at_ms, bounds)
            {
                if snapshot.is_terminal() && snapshot.retained_count <= 128 {
                    let base_cursor = snapshot.base_cursor;
                    let boundary = snapshot.next_cursor;
                    let effective = requested_cursor.min(boundary).max(base_cursor);
                    let mut sse_out = String::new();
                    let mut saw_terminal_event = false;
                    if effective < boundary {
                        if let Ok(rows) = read_durable_events(
                            routes,
                            task_id,
                            effective - 1,
                            DURABLE_CHAT_REPLAY_FETCH_LIMIT,
                        )
                        .await
                        {
                            for (seq, val) in rows {
                                let Some(obj) = val.as_object() else {
                                    continue;
                                };
                                let mut ev = obj.clone();
                                ev.insert("seq".to_owned(), Value::from(seq));
                                let is_term = ev
                                    .get("type")
                                    .and_then(Value::as_str)
                                    .is_some_and(|t| TERMINAL_EVENT_TYPES.contains(&t));
                                let line = serde_json::to_string(&Value::Object(ev))
                                    .unwrap_or_else(|_| "{}".into());
                                sse_out.push_str(&format!("id: {seq}\ndata: {line}\n\n"));
                                if is_term {
                                    saw_terminal_event = true;
                                    break;
                                }
                            }
                        }
                    }
                    if !saw_terminal_event {
                        sse_out.push_str(&synthesize_terminal_sse_line(&snapshot));
                    }
                    return Some(sse_bytes_response(
                        Bytes::from(sse_out.into_bytes()),
                        request_id,
                    ));
                }
            }
        }
    }

    // Live streaming SSE path: tail `event.list` + commit-driven wake broker until terminal or disconnect.
    let (tx, rx) = mpsc::channel::<Bytes>(32);
    let store = routes.store_arc();
    let has_wake_broker = routes.wake_broker.is_some();
    let mut shutdown_rx = routes.subscribe_shutdown();
    let task_id_owned = task_id.to_owned();
    crate::spawn_task(async move {
        struct TaskNotifierGuard {
            task_id: String,
            owner: i64,
            conv_id: String,
            notifier: Option<Arc<Notify>>,
        }

        impl TaskNotifierGuard {
            fn new(task_id: String, owner: i64, conv_id: String) -> Self {
                let notifier = task_notifier(owner, &task_id);
                crate::routes::register_scoped_task_notifier(owner, &conv_id, &notifier);
                Self {
                    task_id,
                    owner,
                    conv_id,
                    notifier: Some(notifier),
                }
            }

            fn notify(&self) -> &Notify {
                self.notifier.as_deref().expect("notifier held until drop")
            }
        }

        impl Drop for TaskNotifierGuard {
            fn drop(&mut self) {
                self.notifier.take();
                prune_dead_task_notifier(self.owner, &self.task_id);
                crate::routes::prune_scoped_task_notifier(self.owner, &self.conv_id);
            }
        }

        let notifier_guard = TaskNotifierGuard::new(task_id_owned.clone(), owner, stream_conv_id);
        let mut cursor = native_terminal
            .as_ref()
            .map_or(requested_cursor, |snapshot| {
                requested_cursor
                    .min(snapshot.next_cursor)
                    .max(snapshot.base_cursor)
            });
        let mut settled = false;
        let mut last_heartbeat = tokio::time::Instant::now();
        // When a durable commit wake broker is wired, commits wake matching
        // `(owner, conv_id)` streams via `ConversationWakeBroker` ->
        // `wake_task_streams_for_scopes(...)`, so the cross-process safety
        // fallback runs at 1s instead of hot 200ms double-RPC polling.
        let poll_interval = if has_wake_broker {
            Duration::from_secs(1)
        } else {
            Duration::from_millis(200)
        };
        let heartbeat_interval = Duration::from_secs(15);

        loop {
            if tx.is_closed() || *shutdown_rx.borrow() {
                break;
            }
            if let Some(snapshot) = &native_terminal {
                if cursor >= snapshot.next_cursor {
                    let _ = tx
                        .send(Bytes::from(synthesize_terminal_sse_line(snapshot)))
                        .await;
                    break;
                }
            }
            // Register the wake future BEFORE reading storage so any commit
            // arriving while `event.list` is in flight wakes us immediately.
            let wake_fut = notifier_guard.notify().notified();
            tokio::pin!(wake_fut);
            wake_fut.as_mut().enable();

            let mut p = Map::new();
            p.insert("task_id".to_owned(), Value::String(task_id_owned.clone()));
            p.insert("after_sequence".to_owned(), Value::from(cursor - 1));
            p.insert("limit".to_owned(), Value::from(64));
            let page = crate::routes::storage_port::port_query_async(&store, "event.list", p).await;

            let read_succeeded = matches!(&page, Ok(Value::Array(_) | Value::Object(_)));
            let mut saw_any = false;
            let mut saw_terminal = false;
            if let Ok(raw) = page {
                let rows: Vec<Value> = match raw {
                    Value::Array(arr) => arr,
                    Value::Object(obj) => obj
                        .get("events")
                        .or_else(|| obj.get("items"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    _ => Vec::new(),
                };
                for row in rows {
                    let Some(obj) = row.as_object() else { continue };
                    let seq = obj
                        .get("sequence")
                        .or_else(|| obj.get("seq"))
                        .and_then(Value::as_i64)
                        .unwrap_or(cursor);
                    if native_terminal
                        .as_ref()
                        .is_some_and(|snapshot| seq >= snapshot.next_cursor)
                    {
                        break;
                    }
                    let payload = obj
                        .get("event")
                        .or_else(|| obj.get("payload"))
                        .and_then(Value::as_object)
                        .cloned()
                        .unwrap_or_else(|| obj.clone());
                    let mut ev = payload;
                    ev.insert("seq".to_owned(), Value::from(seq));
                    let is_term = ev
                        .get("type")
                        .and_then(Value::as_str)
                        .is_some_and(|t| TERMINAL_EVENT_TYPES.contains(&t));
                    let line =
                        serde_json::to_string(&Value::Object(ev)).unwrap_or_else(|_| "{}".into());
                    if tx
                        .send(Bytes::from(format!("id: {seq}\ndata: {line}\n\n")))
                        .await
                        .is_err()
                    {
                        return;
                    }
                    cursor = seq + 1;
                    saw_any = true;
                    last_heartbeat = tokio::time::Instant::now();
                    if is_term {
                        saw_terminal = true;
                        break;
                    }
                }
            }
            if saw_terminal {
                break;
            }
            if saw_any {
                continue;
            }

            if let Some(snapshot) = &native_terminal {
                if read_succeeded {
                    let _ = tx
                        .send(Bytes::from(synthesize_terminal_sse_line(snapshot)))
                        .await;
                }
                break;
            }

            if tx.is_closed() {
                break;
            }

            // Lightweight status-only probe while running (`include_terminal_payload: false`,
            // `include_metadata: false`); fetch the terminal payload only once after
            // observing a terminal status and completing the final tail event read.
            let want_payload = settled;
            let mut p = Map::new();
            p.insert("key".to_owned(), Value::String(task_id_owned.clone()));
            p.insert("user_id".to_owned(), Value::from(owner));
            p.insert(
                "include_terminal_payload".to_owned(),
                Value::Bool(want_payload),
            );
            p.insert("include_metadata".to_owned(), Value::Bool(false));
            let rec_res =
                crate::routes::storage_port::port_query_async(&store, "task_results.replay_get", p)
                    .await;

            if let Ok(Value::Object(wrapper)) = rec_res {
                let rec = wrapper
                    .get("record")
                    .and_then(Value::as_object)
                    .unwrap_or(&wrapper);
                let st = rec
                    .get("status")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if TERMINAL_STATUSES.contains(&st.as_str()) {
                    if !settled {
                        settled = true;
                        continue;
                    }
                    let mut term = Map::new();
                    term.insert("type".to_owned(), Value::String("done".to_owned()));
                    term.insert("status".to_owned(), Value::String(st));
                    if let Some(c) = rec.get("content").and_then(Value::as_str) {
                        if !c.is_empty() {
                            term.insert("content".to_owned(), Value::String(c.to_owned()));
                        }
                    }
                    if let Some(err) = rec.get("error").filter(|v| !v.is_null()) {
                        term.insert("error".to_owned(), err.clone());
                    }
                    let line = serde_json::to_string(&Value::Object(term))
                        .unwrap_or_else(|_| "{\"type\":\"done\"}".into());
                    let _ = tx.send(Bytes::from(format!("data: {line}\n\n"))).await;
                    break;
                }
            }

            if last_heartbeat.elapsed() >= heartbeat_interval {
                if tx
                    .send(Bytes::from_static(b": heartbeat\n\n"))
                    .await
                    .is_err()
                {
                    return;
                }
                last_heartbeat = tokio::time::Instant::now();
            }

            tokio::select! {
                biased;
                _ = tx.closed() => break,
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                _ = &mut wake_fut => {}
                _ = tokio::time::sleep(poll_interval) => {}
            }
        }
    });

    Some(sse_channel_response(rx, request_id, &[]))
}
