//! Chat queue CRUD, autopilot report, tool-state patch, branch classification, lane/turn deletion, and scheduled compaction cancel handlers.

use super::*;

fn expected_row_instance_query(query: Option<&str>) -> Result<Option<String>, ()> {
    let params = parse_query_multi(query);
    let Some(value) = query_first(&params, "rowInstanceId") else {
        return Ok(None);
    };
    let value = value.trim();
    if value.is_empty()
        || value.chars().count() > 512
        || value.bytes().any(|byte| byte.is_ascii_control())
    {
        return Err(());
    }
    Ok(Some(value.to_owned()))
}

// ── Chat queue read & delete routes (mirrors packages/tofu-front-rs/host/src/routes) ────

fn canonical_source_kind(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "watch" => Some("watch"),
        "worker_settled" => Some("worker_settled"),
        "human" => Some("human"),
        "project_message" => Some("project_message"),
        "report_relay" => Some("report_relay"),
        "lead_inbox" => Some("lead_inbox"),
        "scheduler" => Some("scheduler"),
        "other" => Some("other"),
        _ => None,
    }
}

/// Classify a queue row into a canonical operational source kind:
/// `watch | worker_settled | human | project_message | report_relay | lead_inbox | scheduler | other`.
pub(in crate::routes) fn classify_queue_source_kind(obj: &Map<String, Value>) -> &'static str {
    let payload = obj.get("payload").and_then(Value::as_object);
    if let Some(explicit) = obj
        .get("sourceKind")
        .or_else(|| payload.and_then(|p| p.get("sourceKind")))
        .or_else(|| payload.and_then(|p| p.get("_sourceKind")))
        .and_then(Value::as_str)
        .and_then(canonical_source_kind)
    {
        return explicit;
    }

    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("");
    let queue_id = obj.get("queueId").and_then(Value::as_str).unwrap_or("");
    let source_msg_id = obj
        .get("sourceMessageId")
        .and_then(Value::as_str)
        .unwrap_or("");
    let text = obj
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim_start();
    let is_peer_msg = obj
        .get("isPeerMessage")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || json_val_truthy(payload.and_then(|p| p.get("_peerMessage")));
    let is_peer_human = obj
        .get("isPeerHuman")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || json_val_truthy(payload.and_then(|p| p.get("_peerHuman")));
    let is_virtual = json_val_truthy(payload.and_then(|p| p.get("_isVirtualUser")));
    let payload_initiator = payload
        .and_then(|p| p.get("origin"))
        .and_then(Value::as_object)
        .and_then(|o| o.get("initiator"))
        .and_then(Value::as_str);

    if payload
        .and_then(|p| p.get("_watchEvent"))
        .is_some_and(|v| !v.is_null())
        || queue_id.starts_with("cw-wake:")
        || source_msg_id.starts_with("cw-wake:")
        || text.starts_with("[Conversation Watch Event:")
    {
        return "watch";
    }
    if text.starts_with("[Worker Settlement Notice")
        || queue_id.starts_with("worker-settle")
        || source_msg_id.starts_with("worker-settle")
    {
        return "worker_settled";
    }
    if text.starts_with("[Project report relay:")
        || text.starts_with("[Coordinator report relay:")
        || text.starts_with("[Project question relay:")
        || queue_id.starts_with("relay-q-")
    {
        return "report_relay";
    }
    if text.starts_with("[Lead Inbox")
        || text.starts_with("[Lead inbox")
        || text.starts_with("[Inbox")
        || queue_id.starts_with("lead-inbox:")
        || queue_id.starts_with("inbox-")
    {
        return "lead_inbox";
    }
    if text.starts_with("Scheduled ")
        || text.starts_with("[Watchdog Scheduled Recheck]")
        || text.starts_with("[Coordinator commitment due]")
        || text.starts_with("Periodic Router Watchdog review")
        || text.starts_with("[Quiet-hours release:")
        || queue_id.starts_with("sched-")
        || source_msg_id.starts_with("sched-")
    {
        return "scheduler";
    }
    if text.starts_with("[Project message wake:") || (is_peer_msg && !is_peer_human) {
        return "project_message";
    }
    if is_peer_human || payload_initiator == Some("human") || (kind == "real" && !is_virtual) {
        return "human";
    }
    "other"
}

fn derive_queue_lease_state(obj: &Map<String, Value>, now_ms: i64) -> String {
    if let Some(explicit) = obj
        .get("leaseState")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return explicit.to_owned();
    }
    if value_is_truthy_str(obj.get("leaseTaskId")) {
        return "leased".to_owned();
    }
    if let Some(until_ms) = obj.get("leasedUntilMs").and_then(is_strict_int) {
        if until_ms > now_ms {
            return "leased".to_owned();
        }
        if until_ms > 0 {
            return "expired".to_owned();
        }
    }
    if value_is_truthy_str(obj.get("attemptId")) {
        return "running".to_owned();
    }
    "pending".to_owned()
}

fn derive_origin_conv_id(obj: &Map<String, Value>) -> Option<String> {
    let payload = obj.get("payload").and_then(Value::as_object);
    for candidate in [
        obj.get("originConvId").and_then(Value::as_str),
        obj.get("fromConv").and_then(Value::as_str),
        payload
            .and_then(|p| p.get("originConvId"))
            .and_then(Value::as_str),
        payload
            .and_then(|p| p.get("_fromConv"))
            .and_then(Value::as_str),
        payload
            .and_then(|p| p.get("origin"))
            .and_then(Value::as_object)
            .and_then(|o| o.get("sourceConversationId"))
            .and_then(Value::as_str),
        payload
            .and_then(|p| p.get("_watchEvent"))
            .and_then(Value::as_object)
            .and_then(|w| w.get("conv_id"))
            .and_then(Value::as_str),
    ] {
        if let Some(val) = candidate.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(val.to_owned());
        }
    }
    None
}

fn derive_coalesced_count(obj: &Map<String, Value>) -> Option<i64> {
    let payload = obj.get("payload").and_then(Value::as_object);
    obj.get("coalescedCount")
        .or_else(|| payload.and_then(|p| p.get("coalescedCount")))
        .or_else(|| payload.and_then(|p| p.get("_coalescedCount")))
        .and_then(is_strict_int)
        .filter(|&n| n > 0)
}

fn project_queue_preview(rows: &[Value]) -> Vec<Value> {
    let now_ms = now_millis();
    rows.iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            let mut out = Map::new();
            for key in QUEUE_PREVIEW_KEYS {
                if let Some(val) = obj.get(*key) {
                    out.insert((*key).to_owned(), val.clone());
                }
            }
            out.entry("leaseState".to_owned())
                .or_insert_with(|| Value::String(derive_queue_lease_state(obj, now_ms)));
            out.entry("sourceKind".to_owned())
                .or_insert_with(|| Value::String(classify_queue_source_kind(obj).to_owned()));
            if !out.contains_key("originConvId") {
                if let Some(origin_conv) = derive_origin_conv_id(obj) {
                    out.insert("originConvId".to_owned(), Value::String(origin_conv));
                }
            }
            if !out.contains_key("coalescedCount") {
                if let Some(count) = derive_coalesced_count(obj) {
                    out.insert("coalescedCount".to_owned(), Value::from(count));
                }
            }
            Some(Value::Object(out))
        })
        .collect()
}

fn value_is_truthy_str(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::String(s)) if !s.is_empty())
}

pub(super) async fn handle_chat_queue_get(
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
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let items = match routes.query("queue.list", payload).await {
        Ok(Value::Array(rows)) => project_queue_preview(&rows),
        Ok(_) => Vec::new(),
        Err(_) => Vec::new(), // Mirrors chat_queue_get degraded empty-list fallback.
    };
    v4_conditional_read_response(method, headers, &json!({"items": items}), request_id)
}

pub(super) async fn handle_chat_queue_remove(
    routes: &NativeRoutes,
    conv_id: &str,
    queue_id: &str,
    query: Option<&str>,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let expected_row_instance = match expected_row_instance_query(query) {
        Ok(value) => value,
        Err(()) => {
            return Some(v4_bad_request(
                method,
                "Invalid rowInstanceId query parameter",
                path,
                request_id,
            ))
        }
    };
    let mut list_payload = Map::new();
    list_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    list_payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let rows = match routes.query("queue.list", list_payload).await {
        Ok(Value::Array(rows)) => rows,
        Ok(_) => Vec::new(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let matching = rows.iter().find(|row| {
        row.as_object()
            .and_then(|o| o.get("queueId"))
            .and_then(Value::as_str)
            == Some(queue_id)
    });
    let Some(row) = matching else {
        return Some(v4_not_found(method, "Not found", path, request_id));
    };
    let inspected_row_instance = row
        .as_object()
        .and_then(|object| object.get("rowInstanceId"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    if let Some(expected) = &expected_row_instance {
        if inspected_row_instance.as_deref() != Some(expected.as_str()) {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "database_conflict",
                "Queue row identity changed",
                path,
                request_id,
            ));
        }
    }
    let effective_row_instance = expected_row_instance.or(inspected_row_instance);
    let materialized = value_is_truthy_str(row.as_object().and_then(|o| o.get("attemptId")));
    if materialized {
        let mut cancel_payload = Map::new();
        cancel_payload.insert(
            "conversation_id".to_owned(),
            Value::String(conv_id.to_owned()),
        );
        cancel_payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
        cancel_payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Some(instance) = &effective_row_instance {
            cancel_payload.insert(
                "expected_row_instance_id".to_owned(),
                Value::String(instance.clone()),
            );
        }
        if let Some(attempt_id) = row
            .as_object()
            .and_then(|object| object.get("attemptId"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
        {
            cancel_payload.insert(
                "expected_attempt_id".to_owned(),
                Value::String(attempt_id.to_owned()),
            );
        }
        let (candidate, scope_parts): (String, Vec<&str>) = match effective_row_instance.as_deref()
        {
            Some(instance) => (
                format!("turn-queue-cancel:{conv_id}:{queue_id}:{instance}"),
                vec![conv_id, queue_id, instance],
            ),
            None => (
                format!("turn-queue-cancel:{conv_id}:{queue_id}"),
                vec![conv_id, queue_id],
            ),
        };
        let cmd_id = Some(crate::routes::wire_helpers::bounded_receipt_command_id(
            "turn-queue-cancel",
            owner_id,
            candidate,
            &scope_parts,
        ));
        match routes
            .command("turn.queue.cancel", cancel_payload, cmd_id)
            .await
        {
            Ok(_) => {
                routes.notify_conv_changed(owner_id, conv_id, None, false);
                routes.notify_attention_changed(owner_id, "queue_removed");
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({"cancelled": true}),
                    request_id,
                ));
            }
            Err(error) if error.code == "database_not_found" => {
                return Some(v4_not_found(method, "Not found", path, request_id));
            }
            Err(error)
                if matches!(
                    error.code.as_str(),
                    "turn_in_progress" | "database_conflict" | "queue_busy"
                ) =>
            {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    &error.code,
                    &error.message,
                    path,
                    request_id,
                ));
            }
            Err(error) => {
                return Some(v4_storage_problem(method, &error, path, request_id, false));
            }
        }
    }
    let mut cmd_payload = Map::new();
    cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cmd_payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
    cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
    if let Some(instance) = &effective_row_instance {
        cmd_payload.insert(
            "expected_row_instance_id".to_owned(),
            Value::String(instance.clone()),
        );
    }
    let (candidate, scope_parts): (String, Vec<&str>) = match effective_row_instance.as_deref() {
        Some(instance) => (
            format!("queue-remove:{conv_id}:{queue_id}:{instance}"),
            vec![conv_id, queue_id, instance],
        ),
        None => (
            format!("queue-remove:{conv_id}:{queue_id}"),
            vec![conv_id, queue_id],
        ),
    };
    let cmd_id = Some(crate::routes::wire_helpers::bounded_receipt_command_id(
        "queue-remove",
        owner_id,
        candidate,
        &scope_parts,
    ));
    let result = match routes.command("queue.remove", cmd_payload, cmd_id).await {
        Ok(val) => val,
        Err(error) if error.code == "database_conflict" => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                &error.code,
                &error.message,
                path,
                request_id,
            ))
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let removed = result
        .as_object()
        .and_then(|o| o.get("removed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !removed {
        return Some(v4_not_found(method, "Not found", path, request_id));
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    routes.notify_attention_changed(owner_id, "queue_removed");
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({}),
        request_id,
    ))
}

/// Remove every unmaterialized (pending) queue item for `(owner_id, conv_id)`
/// while skipping rows with a live/materialized `attemptId`. Emits PushHub
/// invalidation and returns `(removed_count, remaining_active_count)`.
pub(in crate::routes) async fn clear_pending_queue_items(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) -> Result<(usize, usize), RouteStorageError> {
    let mut list_payload = Map::new();
    list_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    list_payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let rows = match routes.query("queue.list", list_payload).await? {
        Value::Array(rows) => rows,
        _ => Vec::new(),
    };
    let mut remaining_active_count = 0usize;
    let mut pending_ids: Vec<(String, Option<String>)> = Vec::new();
    for row in &rows {
        let Some(obj) = row.as_object() else {
            continue;
        };
        if value_is_truthy_str(obj.get("attemptId")) {
            remaining_active_count += 1;
            continue;
        }
        if let Some(qid) = obj
            .get("queueId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            let instance = obj
                .get("rowInstanceId")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned);
            pending_ids.push((qid.to_owned(), instance));
        }
    }
    let mut removed_count = 0usize;
    for (queue_id, row_instance) in &pending_ids {
        let mut cmd_payload = Map::new();
        cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
        cmd_payload.insert("queue_id".to_owned(), Value::String(queue_id.clone()));
        cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
        if let Some(instance) = row_instance {
            cmd_payload.insert(
                "expected_row_instance_id".to_owned(),
                Value::String(instance.clone()),
            );
        }
        let (candidate, scope_parts): (String, Vec<&str>) = match row_instance.as_deref() {
            Some(instance) => (
                format!("queue-remove:{conv_id}:{queue_id}:{instance}"),
                vec![conv_id, queue_id.as_str(), instance],
            ),
            None => (
                format!("queue-remove:{conv_id}:{queue_id}"),
                vec![conv_id, queue_id.as_str()],
            ),
        };
        let cmd_id = Some(crate::routes::wire_helpers::bounded_receipt_command_id(
            "queue-remove",
            owner_id,
            candidate,
            &scope_parts,
        ));
        let res = routes.command("queue.remove", cmd_payload, cmd_id).await?;
        if res
            .as_object()
            .and_then(|o| o.get("removed"))
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            removed_count += 1;
        }
    }
    if removed_count > 0 {
        routes.notify_conv_changed(owner_id, conv_id, None, false);
    }
    routes.notify_attention_changed(owner_id, "queue_cleared");
    Ok((removed_count, remaining_active_count))
}

pub(super) async fn handle_chat_queue_clear(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    query: Option<&str>,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let params = parse_query_multi(query);
    let scope = query_first(&params, "scope").map(str::trim);
    match scope {
        Some("pending") => {
            return match clear_pending_queue_items(routes, owner_id, conv_id).await {
                Ok((removed_count, remaining_active_count)) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "ok": true,
                        "scope": "pending",
                        "removedCount": removed_count,
                        "remainingActiveCount": remaining_active_count,
                    }),
                    request_id,
                )),
                Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
            };
        }
        None | Some("") | Some("all") => {}
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "Invalid scope query parameter; expected 'pending' or 'all'",
                path,
                request_id,
            ));
        }
    }
    let mut list_payload = Map::new();
    list_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    list_payload.insert("user_id".to_owned(), Value::from(owner_id));
    list_payload.insert("mode".to_owned(), Value::String("preview".to_owned()));
    let rows = match routes.query("queue.list", list_payload).await {
        Ok(Value::Array(rows)) => rows,
        Ok(_) => Vec::new(),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    if rows.is_empty() {
        return Some(v4_json_response(
            method,
            StatusCode::OK,
            &json!({"cleared": 0}),
            request_id,
        ));
    }
    if rows
        .iter()
        .any(|row| value_is_truthy_str(row.as_object().and_then(|o| o.get("attemptId"))))
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "queue_busy",
            "Queued work is already running",
            path,
            request_id,
        ));
    }
    let queue_ids: Vec<&str> = rows
        .iter()
        .filter_map(|row| {
            row.as_object()
                .and_then(|o| o.get("queueId"))
                .and_then(Value::as_str)
        })
        .collect();
    let mut cmd_payload = Map::new();
    cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let mut scope_parts = Vec::with_capacity(queue_ids.len() + 1);
    scope_parts.push(conv_id);
    scope_parts.extend(queue_ids.iter().copied());
    let cmd_id = Some(crate::routes::wire_helpers::bounded_receipt_command_id(
        "queue-clear",
        owner_id,
        format!("queue-clear:{conv_id}:{}", queue_ids.join(",")),
        &scope_parts,
    ));
    let result = match routes.command("queue.clear", cmd_payload, cmd_id).await {
        Ok(val) => val,
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let cleared = result
        .as_object()
        .map(|o| int_field(o, "cleared"))
        .unwrap_or(0);
    if cleared > 0 {
        routes.notify_conv_changed(owner_id, conv_id, None, false);
        routes.notify_attention_changed(owner_id, "queue_cleared");
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({"cleared": cleared}),
        request_id,
    ))
}

pub(super) async fn handle_autopilot_report(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return v4_unauthorized(method, path, request_id);
    };
    let params = parse_query_multi(query);
    let conv_id = query_first(&params, "convId")
        .unwrap_or("")
        .trim()
        .to_owned();
    let run_id = query_first(&params, "runId")
        .unwrap_or("")
        .trim()
        .to_owned();
    if conv_id.is_empty() {
        return v4_bad_request(method, "convId is required", path, request_id);
    }
    if run_id.is_empty() {
        return v4_bad_request(method, "runId is required", path, request_id);
    }
    let tenant_id = crate::routes::tenant_id_str(principal);
    let mut payload = Map::new();
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("tenant_id".to_owned(), Value::String(tenant_id));
    payload.insert("run_id".to_owned(), Value::String(run_id));

    let raw = match routes.query("goal.run.get", payload).await {
        Ok(v) => v,
        Err(_) => {
            return crate::routes::v4_service_unavailable(
                method,
                "report_unavailable",
                path,
                request_id,
            );
        }
    };
    let Some(obj) = raw.as_object() else {
        return v4_not_found(method, "goal_run_report", path, request_id);
    };
    let got_run = obj.get("runId").and_then(Value::as_str).unwrap_or("");
    let got_conv = obj
        .get("conversationId")
        .and_then(Value::as_str)
        .unwrap_or("");
    if got_run.is_empty() || got_conv != conv_id {
        return v4_not_found(method, "goal_run_report", path, request_id);
    }
    let report = obj.get("stopReport").and_then(Value::as_str).unwrap_or("");
    v4_conditional_read_response(
        method,
        headers,
        &json!({
            "runId": got_run,
            "report": report,
        }),
        request_id,
    )
}

pub(super) async fn handle_chat_tool_state(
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
    let missing = result
        .as_object()
        .is_none_or(|obj| obj.get("missing").and_then(Value::as_bool) == Some(true));
    if missing {
        return v4_json_response(
            method,
            StatusCode::OK,
            &json!({"skipped": true}),
            request_id,
        );
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    v4_json_response(method, StatusCode::OK, &json!({}), request_id)
}

fn classify_branch_kind(title: &str) -> &'static str {
    let lower = title.to_lowercase();
    if lower.contains("paper") || lower.contains("论文") || lower.contains("arxiv") {
        "paper"
    } else if lower.contains("code")
        || lower.contains("代码")
        || lower.contains("实现")
        || lower.contains("implement")
    {
        "code"
    } else if lower.contains("data") || lower.contains("数据") || lower.contains("dataset") {
        "data"
    } else if lower.contains("math")
        || lower.contains("公式")
        || lower.contains("proof")
        || lower.contains("证明")
    {
        "math"
    } else if lower.contains("image")
        || lower.contains("图")
        || lower.contains("visual")
        || lower.contains("vision")
    {
        "image"
    } else if lower.contains("compare") || lower.contains("对比") || lower.contains("vs") {
        "compare"
    } else if lower.contains("bug")
        || lower.contains("error")
        || lower.contains("issue")
        || lower.contains("问题")
    {
        "bug"
    } else if lower.contains("todo") || lower.contains("plan") || lower.contains("计划") {
        "todo"
    } else if lower.contains("idea") || lower.contains("想法") || lower.contains("thought") {
        "idea"
    } else if lower.contains("summary") || lower.contains("总结") || lower.contains("概述") {
        "summary"
    } else {
        "generic"
    }
}

pub(super) fn handle_classify_branch(
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    if require_owner_id(principal).is_none() {
        return v4_unauthorized(method, path, request_id);
    }
    let parsed = match parse_json_body(body, headers, false, false, Some(&["title"])) {
        Ok(map) => map,
        Err(detail) => return v4_bad_request(method, &detail, path, request_id),
    };
    let Some(raw_title) = parsed.get("title") else {
        return v4_bad_request(method, "title is required", path, request_id);
    };
    let Some(title) = raw_title.as_str() else {
        return v4_bad_request(method, "title must be a string", path, request_id);
    };
    let trimmed = title.trim();
    if trimmed.chars().count() > 200 {
        return v4_bad_request(method, "title exceeds 200 characters", path, request_id);
    }
    let kind = classify_branch_kind(trimmed);
    v4_json_response(
        method,
        StatusCode::OK,
        &json!({"icon": "", "kind": kind}),
        request_id,
    )
}

pub(super) async fn handle_delete_turns_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["turnIds"])) {
        Ok(map) => map,
        Err(detail) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            )
        }
    };
    let Some(raw_ids) = parsed.get("turnIds").and_then(Value::as_array) else {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "turnIds required",
            Some("turnIds"),
            request_id,
        );
    };
    if raw_ids.is_empty() || raw_ids.len() > 256 {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "turnIds must contain 1..=256 items",
            Some("turnIds"),
            request_id,
        );
    }
    let mut wanted: BTreeSet<String> = BTreeSet::new();
    for item in raw_ids {
        let Some(s) = item.as_str().filter(|s| !s.is_empty() && s.len() <= 128) else {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "turnIds entries must be non-empty strings",
                Some("turnIds"),
                request_id,
            );
        };
        wanted.insert(s.to_owned());
    }
    let sorted_ids: Vec<String> = wanted.into_iter().collect();
    let tenant = crate::routes::tenant_id_str(principal);
    let owner_str = owner_id.to_string();
    let mut id_refs: Vec<&str> = Vec::with_capacity(sorted_ids.len() + 3);
    id_refs.push(tenant.as_str());
    id_refs.push(owner_str.as_str());
    id_refs.push(conv_id);
    for id in &sorted_ids {
        id_refs.push(id.as_str());
    }
    let cmd_id = delete_receipt_command_id("turn-delete", &id_refs);

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "turn_ids".to_owned(),
        Value::Array(sorted_ids.into_iter().map(Value::String).collect()),
    );

    let mut result = match routes.command("turn.delete", payload, Some(cmd_id)).await {
        Ok(val) => val,
        Err(err) => return native_turn_command_error(method, &err, "turn.delete", request_id),
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    raw_v3_ok(method, &result)
}

pub(super) async fn handle_create_lane_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        true,
        Some(&[
            "expectedProjectionRevision",
            "title",
            "anchorText",
            "parentSelection",
            "kind",
        ]),
    ) {
        Ok(map) => map,
        Err(detail) => {
            return native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            )
        }
    };
    let Some(expected) = parsed
        .get("expectedProjectionRevision")
        .and_then(crate::routes::is_strict_int)
        .filter(|&v| v >= 0)
    else {
        return native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "expectedProjectionRevision required",
            Some("expectedProjectionRevision"),
            request_id,
        );
    };
    let title = parsed
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Branch")
        .to_owned();
    let anchor_text = parsed
        .get("anchorText")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let parent_selection = parsed
        .get("parentSelection")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let kind = parsed
        .get("kind")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("branch")
        .to_owned();

    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "parent_turn_id".to_owned(),
        Value::String(turn_id.to_owned()),
    );
    payload.insert("title".to_owned(), Value::String(title));
    payload.insert("anchor_text".to_owned(), Value::String(anchor_text));
    payload.insert(
        "parent_selection".to_owned(),
        Value::String(parent_selection),
    );
    payload.insert("kind".to_owned(), Value::String(kind));
    payload.insert(
        "expected_projection_revision".to_owned(),
        Value::from(expected),
    );
    let expected_str = expected.to_string();
    let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
        "turn-branch",
        owner_id,
        format!("turn-branch:{turn_id}:{expected}"),
        &[conv_id, turn_id, expected_str.as_str()],
    );

    let mut result = match routes
        .command("turn.branch.create", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => return native_turn_command_error(method, &err, "turn.lane.create", request_id),
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    raw_v3_ok(method, &result)
}

pub(super) async fn handle_delete_lane_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    lane_id: &str,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(owner_id) = require_owner_id(principal) else {
        return native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
    };
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "parent_turn_id".to_owned(),
        Value::String(turn_id.to_owned()),
    );
    payload.insert("lane_id".to_owned(), Value::String(lane_id.to_owned()));
    let tenant = crate::routes::tenant_id_str(principal);
    let owner_str = owner_id.to_string();
    let cmd_id = delete_receipt_command_id(
        "turn-branch-delete",
        &[
            tenant.as_str(),
            owner_str.as_str(),
            conv_id,
            turn_id,
            lane_id,
        ],
    );

    let mut result = match routes
        .command("turn.branch.delete", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => return native_turn_command_error(method, &err, "turn.lane.delete", request_id),
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    raw_v3_ok(method, &result)
}

pub(super) async fn handle_queue_cancel_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    queue_id: &str,
    query: Option<&str>,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        ));
    };
    if queue_id.is_empty() || queue_id.chars().count() > 256 {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "Invalid queue identity",
            None,
            request_id,
        ));
    }
    let expected_row_instance = match expected_row_instance_query(query) {
        Ok(value) => value,
        Err(()) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                "Invalid rowInstanceId query parameter",
                None,
                request_id,
            ))
        }
    };
    // Note: Do NOT reject cancellation simply because the conversation has an
    // active worker job on another turn — users specifically enqueue follow-ups
    // while the current turn is running. `turn.queue.cancel` atomically guards
    // against cancelling an item that has already activated.
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    if let Some(instance) = &expected_row_instance {
        payload.insert(
            "expected_row_instance_id".to_owned(),
            Value::String(instance.clone()),
        );
    }
    let cmd_id = match expected_row_instance.as_deref() {
        Some(instance) => crate::routes::wire_helpers::bounded_receipt_command_id(
            "turn-queue-cancel",
            owner_id,
            format!("turn-queue-cancel:{conv_id}:{queue_id}:{instance}"),
            &[conv_id, queue_id, instance],
        ),
        None => crate::routes::wire_helpers::bounded_receipt_command_id(
            "turn-queue-cancel",
            owner_id,
            format!("turn-queue-cancel:{conv_id}:{queue_id}"),
            &[conv_id, queue_id],
        ),
    };

    let mut result = match routes
        .command("turn.queue.cancel", payload, Some(cmd_id))
        .await
    {
        Ok(val) => val,
        Err(err) => {
            return Some(native_turn_command_error(
                method,
                &err,
                "turn.queue.cancel",
                request_id,
            ))
        }
    };
    if let Some(turn) = result.get_mut("turn") {
        adapt_turn_read(turn);
        normalize_public_turn(turn);
    }
    routes.notify_conv_changed(owner_id, conv_id, None, false);
    Some(raw_v3_ok(method, &result))
}

pub(super) async fn handle_cancel_scheduled_compaction(
    routes: &NativeRoutes,
    conv_id: &str,
    compaction_req_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let valid_req_id = (1..=128).contains(&compaction_req_id.len())
        && compaction_req_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
    if !valid_req_id {
        return Some(v4_problem_with_code(
            method,
            StatusCode::BAD_REQUEST,
            "invalid_request_id",
            "invalid_request_id",
            path,
            request_id,
        ));
    }
    let get_payload = scheduled_compaction_selector(conv_id, owner_id);

    let row = match routes.query("record.get", get_payload.clone()).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let mut cancelled = false;
    let mut applying = false;
    if let Some(obj) = row.as_object() {
        let ver = obj.get("version").and_then(Value::as_i64).unwrap_or(0);
        if let Some(val) = obj.get("value").and_then(Value::as_object) {
            if val.get("owner").and_then(Value::as_i64) == Some(owner_id)
                && val.get("conversationId").and_then(Value::as_str) == Some(conv_id)
                && val.get("requestId").and_then(Value::as_str) == Some(compaction_req_id)
                && ver >= 1
            {
                let mut del_payload = get_payload;
                del_payload.insert("expected_version".to_owned(), Value::from(ver));
                del_payload.insert("expected_value".to_owned(), Value::Object(val.clone()));
                let cmd_id = if val.contains_key("claim") {
                    // A later cancellation can observe the same marker after
                    // its worker settles. Give that request its own receipt.
                    let Ok(nonce) = random_hex(16) else {
                        return Some(crate::routes::v4_internal_error(
                            method,
                            "Cannot assign a compaction cancellation identity",
                            path,
                            request_id,
                        ));
                    };
                    format!("working-view-compaction-clear:{compaction_req_id}:{nonce}")
                } else {
                    format!("working-view-compaction-clear:{compaction_req_id}")
                };
                match routes
                    .command("record.delete", del_payload, Some(cmd_id))
                    .await
                {
                    Ok(res) => {
                        cancelled = res.get("deleted").and_then(Value::as_bool).unwrap_or(false);
                        applying = res["applying"] == true;
                    }
                    Err(err) if err.code == "database_conflict" => {
                        cancelled = false;
                    }
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                }
            }
        }
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "cancelled": cancelled,
            "applying": applying,
        }),
        request_id,
    ))
}

pub(super) fn scheduled_compaction_selector(conv_id: &str, owner_id: i64) -> Map<String, Value> {
    Map::from_iter([
        (
            "namespace".to_owned(),
            Value::from(SCHEDULED_COMPACTION_NAMESPACE),
        ),
        (
            "key".to_owned(),
            Value::from(tofu_turn_lifecycle::diagnostic::scheduled_compaction_key(
                conv_id, owner_id,
            )),
        ),
        ("conversation_id".to_owned(), Value::from(conv_id)),
        ("user_id".to_owned(), Value::from(owner_id)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use std::sync::{Arc, Mutex};

    struct QueueBranchStore {
        queue_rows: Value,
        commands: Mutex<Vec<(String, String, Map<String, Value>)>>,
    }

    impl ApiStoragePort for QueueBranchStore {
        fn query(
            &self,
            operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "queue.list" => Ok(self.queue_rows.clone()),
                other => panic!("unexpected query {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.commands.lock().unwrap().push((
                operation.to_owned(),
                command_id.expect("command_id present").to_owned(),
                payload.clone(),
            ));
            Ok(match operation {
                "queue.remove" => json!({"removed": true}),
                "queue.clear" => json!({"cleared": 1}),
                "turn.branch.create" => json!({"ok": true}),
                "turn.queue.cancel" => json!({"ok": true, "cancelled": true}),
                other => panic!("unexpected command {other}"),
            })
        }
    }

    fn test_principal(owner: i64) -> AuthContext {
        AuthContext {
            key_id: "test".to_owned(),
            name: "test".to_owned(),
            scopes: ["chat", "conversations"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: owner.to_string(),
            tenant_id: Some("default".to_owned()),
        }
    }

    fn assert_bounded_clean(cmd_id: &str) {
        assert!(
            cmd_id.len() <= MAX_RECEIPT_COMMAND_ID_BYTES,
            "command_id exceeded {MAX_RECEIPT_COMMAND_ID_BYTES} bytes (len={}): {cmd_id:?}",
            cmd_id.len()
        );
        assert!(
            !cmd_id.bytes().any(|b| b.is_ascii_control()),
            "command_id contained ASCII control byte: {cmd_id:?}"
        );
    }

    #[tokio::test]
    async fn queue_clear_with_many_uuids_is_bounded_and_deterministic() {
        let rows: Vec<Value> = (0..24)
            .map(|i| json!({"queueId": format!("00000000-0000-4000-8000-{i:012}")}))
            .collect();
        let store = Arc::new(QueueBranchStore {
            queue_rows: Value::Array(rows),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let p7 = test_principal(7);
        let p8 = test_principal(8);

        for principal in [&p7, &p7, &p8] {
            let resp = handle_chat_queue_clear(
                &routes,
                "conv-1",
                &Method::DELETE,
                "/api/v4/chat/queue/conv-1",
                None,
                Some(principal),
                "req-1",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
        }

        {
            let cmds = store.commands.lock().unwrap();
            assert_eq!(cmds.len(), 3);
            assert_eq!(cmds[0].0, "queue.clear");
            assert_eq!(cmds[0].1, cmds[1].1);
            assert_bounded_clean(&cmds[0].1);
            assert!(cmds[0].1.starts_with("queue-clear:7:"));
            assert_bounded_clean(&cmds[2].1);
            assert!(cmds[2].1.starts_with("queue-clear:8:"));
            assert_ne!(cmds[0].1, cmds[2].1);
        }

        // Short single item retains legacy format.
        let short_store = Arc::new(QueueBranchStore {
            queue_rows: json!([{"queueId": "q-1"}]),
            commands: Mutex::default(),
        });
        let short_routes = NativeRoutes::with_store(short_store.clone());
        let resp = handle_chat_queue_clear(
            &short_routes,
            "conv-1",
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1",
            None,
            Some(&p7),
            "req-2",
        )
        .await
        .expect("handled");
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            short_store.commands.lock().unwrap()[0].1,
            "queue-clear:conv-1:q-1"
        );

        // Overflowing comma-separated queue IDs remain distinct as JSON-array elements.
        let pad = "p".repeat(200);
        let store_a = Arc::new(QueueBranchStore {
            queue_rows: json!([{"queueId": pad}, {"queueId": "a,b"}, {"queueId": "c"}]),
            commands: Mutex::default(),
        });
        let store_b = Arc::new(QueueBranchStore {
            queue_rows: json!([{"queueId": pad}, {"queueId": "a"}, {"queueId": "b,c"}]),
            commands: Mutex::default(),
        });
        for st in [&store_a, &store_b] {
            let r = NativeRoutes::with_store(st.clone());
            let resp = handle_chat_queue_clear(
                &r,
                "conv-1",
                &Method::DELETE,
                "/api/v4/chat/queue/conv-1",
                None,
                Some(&p7),
                "req-3",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_ne!(
            store_a.commands.lock().unwrap()[0].1,
            store_b.commands.lock().unwrap()[0].1
        );
    }

    #[tokio::test]
    async fn queue_remove_branch_create_and_queue_cancel_bound_command_ids() {
        let long_id = "q".repeat(220);
        let ctrl_id = "id\r\n1";
        let store = Arc::new(QueueBranchStore {
            queue_rows: json!([
                {"queueId": long_id},
                {"queueId": ctrl_id},
                {"queueId": "q-1"}
            ]),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let p7 = test_principal(7);

        let mut headers = HeaderMap::new();
        headers.insert(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        );

        for (conv, qid, expected_legacy) in [
            ("conv-1", "q-1", Some("queue-remove:conv-1:q-1")),
            ("conv-1", long_id.as_str(), None),
            ("conv-1", ctrl_id, None),
        ] {
            let resp = handle_chat_queue_remove(
                &routes,
                conv,
                qid,
                None,
                &Method::DELETE,
                "/api/v4/chat/queue/x/y",
                Some(&p7),
                "req",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
            let cmd = store.commands.lock().unwrap().last().unwrap().1.clone();
            assert_bounded_clean(&cmd);
            if let Some(exact) = expected_legacy {
                assert_eq!(cmd, exact);
            } else {
                assert!(cmd.starts_with("queue-remove:7:"));
            }
        }

        for (turn_id, expected_legacy) in [
            ("t-1", Some("turn-branch:t-1:3")),
            (long_id.as_str(), None),
            (ctrl_id, None),
        ] {
            let resp = handle_create_lane_v3(
                &routes,
                "conv-1",
                turn_id,
                &Method::POST,
                &headers,
                br#"{"expectedProjectionRevision":3}"#,
                Some(&p7),
                "req",
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
            let cmd = store.commands.lock().unwrap().last().unwrap().1.clone();
            assert_bounded_clean(&cmd);
            if let Some(exact) = expected_legacy {
                assert_eq!(cmd, exact);
            } else {
                assert!(cmd.starts_with("turn-branch:7:"));
            }
        }

        for (qid, expected_legacy) in [
            ("q-1", Some("turn-queue-cancel:conv-1:q-1")),
            (long_id.as_str(), None),
            (ctrl_id, None),
        ] {
            let resp = handle_queue_cancel_v3(
                &routes,
                "conv-1",
                qid,
                None,
                &Method::DELETE,
                Some(&p7),
                "req",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
            let cmd = store.commands.lock().unwrap().last().unwrap().1.clone();
            assert_bounded_clean(&cmd);
            if let Some(exact) = expected_legacy {
                assert_eq!(cmd, exact);
            } else {
                assert!(cmd.starts_with("turn-queue-cancel:7:"));
            }
        }
    }

    #[tokio::test]
    async fn queue_clear_scope_pending_clears_backlog_without_409_and_preserves_running_head() {
        use http_body_util::BodyExt;

        let mut rows = vec![json!({
            "queueId": "q-head-live",
            "attemptId": "att-live-1",
            "kind": "real",
            "text": "running head turn"
        })];
        for i in 0..5 {
            rows.push(json!({
                "queueId": format!("q-watch-{i}"),
                "kind": "peer_msg",
                "text": "[Conversation Watch Event: completed] done"
            }));
        }
        let store = Arc::new(QueueBranchStore {
            queue_rows: Value::Array(rows),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let p7 = test_principal(7);

        // Legacy clear without scope still returns 409 queue_busy when head has attemptId.
        let busy_resp = handle_chat_queue_clear(
            &routes,
            "conv-1",
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1",
            None,
            Some(&p7),
            "req-busy",
        )
        .await
        .expect("handled");
        assert_eq!(busy_resp.status(), StatusCode::CONFLICT);
        assert!(store.commands.lock().unwrap().is_empty());

        // ?scope=pending skips materialized head and clears all 5 pending items via queue.remove.
        let resp = handle_chat_queue_clear(
            &routes,
            "conv-1",
            &Method::DELETE,
            "/api/v4/conversations/conv-1/queue",
            Some("scope=pending"),
            Some(&p7),
            "req-pending",
        )
        .await
        .expect("handled");
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["data"]["ok"], json!(true));
        assert_eq!(body["data"]["scope"], json!("pending"));
        assert_eq!(body["data"]["removedCount"], json!(5));
        assert_eq!(body["data"]["remainingActiveCount"], json!(1));

        let cmds = store.commands.lock().unwrap();
        assert_eq!(cmds.len(), 5);
        assert!(cmds.iter().all(|(op, _, _)| op == "queue.remove"));
        assert!(cmds.iter().all(|(_, id, _)| !id.contains("q-head-live")));
    }

    #[tokio::test]
    async fn queue_remove_cancels_materialized_row_via_turn_queue_cancel() {
        let store = Arc::new(QueueBranchStore {
            queue_rows: json!([
                {"queueId": "q-live", "attemptId": "att-42"},
                {"queueId": "q-pending"}
            ]),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let p7 = test_principal(7);

        let live_resp = handle_chat_queue_remove(
            &routes,
            "conv-1",
            "q-live",
            None,
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1/q-live",
            Some(&p7),
            "req-live",
        )
        .await
        .expect("handled");
        assert_eq!(live_resp.status(), StatusCode::OK);

        let pend_resp = handle_chat_queue_remove(
            &routes,
            "conv-1",
            "q-pending",
            None,
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1/q-pending",
            Some(&p7),
            "req-pend",
        )
        .await
        .expect("handled");
        assert_eq!(pend_resp.status(), StatusCode::OK);

        let cmds = store.commands.lock().unwrap();
        assert_eq!(cmds[0].0, "turn.queue.cancel");
        assert_eq!(cmds[1].0, "queue.remove");
    }

    #[test]
    fn queue_preview_enriches_source_kind_lease_state_origin_and_coalesced_count() {
        let future_ms = now_millis() + 60_000;
        let rows = vec![
            json!({
                "queueId": "cw-wake:w1:sig1",
                "kind": "peer_msg",
                "text": "[Conversation Watch Event: idle]\nConversation `worker-9`",
                "fromConv": "worker-9",
                "leasedUntilMs": future_ms,
                "coalescedCount": 4,
                "secretExtra": "must-strip"
            }),
            json!({
                "queueId": "q-settle",
                "kind": "peer_msg",
                "text": "[Worker Settlement Notice · assignment_id=asgn-1]",
                "attemptId": "att-1"
            }),
            json!({
                "queueId": "q-human",
                "kind": "real",
                "text": "Please check tests"
            }),
            json!({
                "queueId": "relay-q-abc",
                "kind": "peer_msg",
                "text": "[Coordinator report relay: proj]"
            }),
            json!({
                "queueId": "lead-inbox:1",
                "kind": "peer_msg",
                "text": "[Lead Inbox] 3 unread items"
            }),
            json!({
                "queueId": "sched-daily-1",
                "kind": "peer_msg",
                "text": "Scheduled Watchdog review: check all"
            }),
        ];
        let projected = project_queue_preview(&rows);
        assert_eq!(projected.len(), 6);
        assert_eq!(projected[0]["sourceKind"], json!("watch"));
        assert_eq!(projected[0]["leaseState"], json!("leased"));
        assert_eq!(projected[0]["originConvId"], json!("worker-9"));
        assert_eq!(projected[0]["coalescedCount"], json!(4));
        assert!(projected[0].get("secretExtra").is_none());

        assert_eq!(projected[1]["sourceKind"], json!("worker_settled"));
        assert_eq!(projected[1]["leaseState"], json!("running"));

        assert_eq!(projected[2]["sourceKind"], json!("human"));
        assert_eq!(projected[2]["leaseState"], json!("pending"));

        assert_eq!(projected[3]["sourceKind"], json!("report_relay"));
        assert_eq!(projected[4]["sourceKind"], json!("lead_inbox"));
        assert_eq!(projected[5]["sourceKind"], json!("scheduler"));
    }

    #[tokio::test]
    async fn queue_remove_and_cancel_fence_expected_instance_and_isolate_receipts() {
        let store = Arc::new(QueueBranchStore {
            queue_rows: json!([
                {"queueId": "q-cancel", "rowInstanceId": "instance-a"},
                {
                    "queueId": "q-remove",
                    "rowInstanceId": "instance-b",
                    "attemptId": "att-1"
                },
                {"queueId": "q-pending", "rowInstanceId": "instance-c"}
            ]),
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let p7 = test_principal(7);

        // The caller-supplied expected identity is forwarded and scopes the
        // cancel receipt away from the legacy queue-id-only command ID.
        let resp = handle_queue_cancel_v3(
            &routes,
            "conv-1",
            "q-cancel",
            Some("rowInstanceId=instance-a"),
            &Method::DELETE,
            Some(&p7),
            "req-1",
        )
        .await
        .expect("handled");
        assert_eq!(resp.status(), StatusCode::OK);
        {
            let cmds = store.commands.lock().unwrap();
            let (op, cmd_id, payload) = cmds.last().unwrap();
            assert_eq!(op, "turn.queue.cancel");
            assert!(cmd_id.contains("instance-a"), "{cmd_id}");
            assert_bounded_clean(cmd_id);
            assert_eq!(payload["expected_row_instance_id"], json!("instance-a"));
        }

        // A legacy caller without the query keeps the legacy receipt identity.
        let legacy = handle_queue_cancel_v3(
            &routes,
            "conv-1",
            "q-cancel",
            None,
            &Method::DELETE,
            Some(&p7),
            "req-2",
        )
        .await
        .expect("handled");
        assert_eq!(legacy.status(), StatusCode::OK);
        {
            let cmds = store.commands.lock().unwrap();
            let (_, cmd_id, payload) = cmds.last().unwrap();
            assert_eq!(cmd_id, "turn-queue-cancel:conv-1:q-cancel");
            assert!(payload.get("expected_row_instance_id").is_none());
        }

        let before_invalid = store.commands.lock().unwrap().len();
        let invalid = handle_queue_cancel_v3(
            &routes,
            "conv-1",
            "q-cancel",
            Some("rowInstanceId="),
            &Method::DELETE,
            Some(&p7),
            "req-3",
        )
        .await
        .expect("handled");
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert_eq!(store.commands.lock().unwrap().len(), before_invalid);

        // Materialized removal forwards both the inspected row instance and
        // bound attempt, and scopes its receipt to that instance.
        let matching = handle_chat_queue_remove(
            &routes,
            "conv-1",
            "q-remove",
            Some("rowInstanceId=instance-b"),
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1/q-remove",
            Some(&p7),
            "req-4",
        )
        .await
        .expect("handled");
        assert_eq!(matching.status(), StatusCode::OK);
        {
            let cmds = store.commands.lock().unwrap();
            let (op, cmd_id, payload) = cmds.last().unwrap();
            assert_eq!(op, "turn.queue.cancel");
            assert!(cmd_id.contains("instance-b"), "{cmd_id}");
            assert_bounded_clean(cmd_id);
            assert_eq!(payload["expected_row_instance_id"], json!("instance-b"));
            assert_eq!(payload["expected_attempt_id"], json!("att-1"));
        }

        // A stale expected identity conflicts before any storage command and
        // never touches the replacement row.
        let before_stale = store.commands.lock().unwrap().len();
        let stale = handle_chat_queue_remove(
            &routes,
            "conv-1",
            "q-remove",
            Some("rowInstanceId=instance-old"),
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1/q-remove",
            Some(&p7),
            "req-5",
        )
        .await
        .expect("handled");
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert_eq!(store.commands.lock().unwrap().len(), before_stale);

        let pending = handle_chat_queue_remove(
            &routes,
            "conv-1",
            "q-pending",
            Some("rowInstanceId=instance-c"),
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1/q-pending",
            Some(&p7),
            "req-6",
        )
        .await
        .expect("handled");
        assert_eq!(pending.status(), StatusCode::OK);
        {
            let cmds = store.commands.lock().unwrap();
            let (op, cmd_id, payload) = cmds.last().unwrap();
            assert_eq!(op, "queue.remove");
            assert!(cmd_id.contains("instance-c"), "{cmd_id}");
            assert_eq!(payload["expected_row_instance_id"], json!("instance-c"));
        }

        // Pending backlog clear isolates each row-scoped remove receipt.
        let cleared = handle_chat_queue_clear(
            &routes,
            "conv-1",
            &Method::DELETE,
            "/api/v4/chat/queue/conv-1",
            Some("scope=pending"),
            Some(&p7),
            "req-7",
        )
        .await
        .expect("handled");
        assert_eq!(cleared.status(), StatusCode::OK);
        let cmds = store.commands.lock().unwrap();
        for (op, cmd_id, payload) in cmds.iter().skip(before_stale) {
            if op == "queue.remove" {
                let expected = payload["expected_row_instance_id"]
                    .as_str()
                    .expect("pending clear forwards row instance");
                assert!(cmd_id.contains(expected), "{cmd_id} vs {expected}");
            }
        }
    }
}
