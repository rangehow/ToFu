//! Chat queue CRUD, autopilot report, tool-state patch, branch classification, lane/turn deletion, and scheduled compaction cancel handlers.

use super::*;

// ── Chat queue read & delete routes (mirrors packages/tofu-front-rs/host/src/routes) ────

fn project_queue_preview(rows: &[Value]) -> Vec<Value> {
    rows.iter()
        .filter_map(|row| {
            let obj = row.as_object()?;
            let mut out = Map::new();
            for key in QUEUE_PREVIEW_KEYS {
                if let Some(val) = obj.get(*key) {
                    out.insert((*key).to_owned(), val.clone());
                }
            }
            Some(Value::Object(out))
        })
        .collect()
}

fn value_is_truthy_str(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::String(s)) if !s.is_empty())
}

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_chat_queue_remove(
    routes: &NativeRoutes,
    conv_id: &str,
    queue_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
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
    let _materialized = value_is_truthy_str(row.as_object().and_then(|o| o.get("attemptId")));
    let mut cmd_payload = Map::new();
    cmd_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    cmd_payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
    cmd_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let cmd_id = Some(format!("queue-remove:{conv_id}:{queue_id}"));
    let result = match routes.command("queue.remove", cmd_payload, cmd_id).await {
        Ok(val) => val,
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
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({}),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_chat_queue_clear(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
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
    let cmd_id = Some(format!("queue-clear:{conv_id}:{}", queue_ids.join(",")));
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

#[allow(clippy::too_many_arguments)]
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

#[allow(clippy::too_many_arguments)]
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
    let mut id_refs: Vec<&str> = Vec::with_capacity(sorted_ids.len() + 1);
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

#[allow(clippy::too_many_arguments)]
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
    let cmd_id = format!("turn-branch:{turn_id}:{expected}");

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

#[allow(clippy::too_many_arguments)]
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
    let cmd_id = delete_receipt_command_id("turn-branch-delete", &[conv_id, turn_id, lane_id]);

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

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_queue_cancel_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    queue_id: &str,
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
    if conversation_has_active_worker_job(routes, owner_id, conv_id).await {
        return Some(native_error_response(
            method,
            StatusCode::CONFLICT,
            "queue_busy",
            Some("The conversation has an active worker job"),
            request_id,
        ));
    }
    let mut payload = Map::new();
    payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    payload.insert("queue_id".to_owned(), Value::String(queue_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let cmd_id = format!("turn-queue-cancel:{conv_id}:{queue_id}");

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

#[allow(clippy::too_many_arguments)]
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
