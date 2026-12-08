//! Chat autopilot arm/disarm/kick, flow trace, stdin/human response, abort/interrupt/background, compaction, and usage recovery handlers.

use super::*;

// ── 13-15. Chat Autopilot Arm/Disarm + Flow Trace ─────────────────────

async fn queue_has_goal_or_autopilot_items(
    routes: &NativeRoutes,
    owner_id: i64,
    conv_id: &str,
) -> bool {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    let Ok(Value::Array(rows)) = routes.query("queue.list", payload).await else {
        return false;
    };
    rows.iter().any(|row| {
        row.get("kind")
            .and_then(Value::as_str)
            .is_some_and(|k| k.contains("autopilot") || k.contains("goal"))
    })
}

pub(super) async fn handle_autopilot_arm(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["convId"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = py_truthy_str(parsed.get("convId")).trim().to_owned();
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "convId is required",
            path,
            request_id,
        ));
    }
    if conversation_has_active_worker_job(routes, owner_id, &conv_id).await
        || queue_has_goal_or_autopilot_items(routes, owner_id, &conv_id).await
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "autopilot_busy",
            "Autopilot cannot be armed while a worker or autopilot queue item is active",
            path,
            request_id,
        ));
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), json!({"autopilotEnabled": true}));
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        &conv_id,
        headers,
        request_id,
    );
    let result = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(v) => v,
        Err(_) => {
            return Some(v4_problem(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable",
                "Service unavailable",
                "goal_setting_unavailable",
                path,
                request_id,
            ));
        }
    };
    let applied = result.as_object().is_some_and(|obj| {
        obj.get("applied").and_then(Value::as_bool) == Some(true)
            && obj.get("missing").and_then(Value::as_bool) != Some(true)
    });
    if !applied {
        return Some(v4_not_found(
            method,
            "conversation_not_found",
            path,
            request_id,
        ));
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "armed": true,
            "taskIds": [],
            "deferred": true,
            "continuationQueued": false,
            "queueId": Value::Null,
            "error": Value::Null,
            "markerAdded": false,
            "markerCleared": false,
            "settingPersisted": true,
            "modeEnabled": true,
        }),
        request_id,
    ))
}

pub(super) async fn handle_autopilot_disarm(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, true, Some(&["convId"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = py_truthy_str(parsed.get("convId")).trim().to_owned();
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "convId is required",
            path,
            request_id,
        ));
    }
    if conversation_has_active_worker_job(routes, owner_id, &conv_id).await
        || queue_has_goal_or_autopilot_items(routes, owner_id, &conv_id).await
    {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "autopilot_busy",
            "Autopilot cannot be disarmed while a worker or autopilot queue item is active",
            path,
            request_id,
        ));
    }
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("updates".to_owned(), json!({"autopilotEnabled": false}));
    let cmd_id = http_idempotency_command_id(
        "conversation.settings.update",
        owner_id,
        &conv_id,
        headers,
        request_id,
    );
    let (setting_persisted, setting_error): (bool, Value) = match routes
        .command("conversation.settings.update", payload, Some(cmd_id))
        .await
    {
        Ok(v) => {
            let ok = v.as_object().is_some_and(|obj| {
                obj.get("applied").and_then(Value::as_bool) == Some(true)
                    && obj.get("missing").and_then(Value::as_bool) != Some(true)
            });
            if ok {
                (true, Value::Null)
            } else {
                (false, Value::String("conversation_not_found".to_owned()))
            }
        }
        Err(_) => (false, Value::String("goal_setting_unavailable".to_owned())),
    };
    let mode_enabled = if setting_persisted {
        Value::Bool(false)
    } else {
        Value::Null
    };
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "disarmed": false,
            "markerCleared": false,
            "queuedContinuationsCleared": 0,
            "taskIds": [],
            "legacyConfigTaskIds": [],
            "settingPersisted": setting_persisted,
            "modeEnabled": mode_enabled,
            "error": setting_error,
        }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_chat_flow_trace(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let checkpoint = match crate::routes::tasks::owned_task_replay_record(
        routes, task_id, owner_id, false, true,
    )
    .await
    {
        Ok(Some((checkpoint, _))) => checkpoint,
        Ok(None) => return Some(v4_not_found(method, "Task not found", path, request_id)),
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(meta) = checkpoint
        .get("metadata")
        .filter(|value| json_val_truthy(Some(value)))
    else {
        return Some(v4_not_found(method, "Task not found", path, request_id));
    };
    let flow_label = meta
        .get("flowLabel")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let trace = meta
        .get("flowTrace")
        .filter(|v| json_val_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::Array(Vec::new()));
    Some(v4_conditional_read_response(
        method,
        headers,
        &json!({
            "taskId": task_id,
            "flowLabel": flow_label,
            "trace": trace,
        }),
        request_id,
    ))
}

// ── Wave 6 Chat Control, Compaction & Turn Usage Recovery ─────────────

use crate::routes::execution::{MAX_HUMAN_GATE_REQUEST_ID_LENGTH, MAX_HUMAN_GATE_RESPONSE_LENGTH};

pub(super) async fn handle_chat_stdin_response(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["eof", "input", "stdinId"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let stdin_id = match optional_str(
        &parsed,
        "stdinId",
        "",
        Some(MAX_HUMAN_GATE_REQUEST_ID_LENGTH),
    ) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let eof = match optional_bool(&parsed, "eof", false) {
        Ok(eof) => eof,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    if let Some(raw_input) = parsed.get("input") {
        if !raw_input.is_null() {
            let Some(s) = raw_input.as_str() else {
                return Some(v4_bad_request(
                    method,
                    "'input' must be a string",
                    path,
                    request_id,
                ));
            };
            if s.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH {
                return Some(v4_bad_request(
                    method,
                    &format!("'input' exceeds {MAX_HUMAN_GATE_RESPONSE_LENGTH} characters"),
                    path,
                    request_id,
                ));
            }
        }
    }
    if stdin_id.is_empty() {
        return Some(v4_bad_request(method, "No stdinId", path, request_id));
    }
    if let Some(execution) = routes.task_execution().cloned() {
        let line = (!eof).then(|| {
            parsed
                .get("input")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned()
        });
        let result = tokio::task::spawn_blocking(move || {
            execution.answer_command_stdin(owner_id, &stdin_id, line.as_deref())
        })
        .await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(
                method,
                error.status,
                &error.code,
                &error.title,
                &error.detail,
                path,
                request_id,
            ),
            Err(_) => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The execution owner did not confirm stdin input.",
                path,
                request_id,
            ),
        });
    }
    Some(v4_not_found(
        method,
        "Stdin request not found or expired",
        path,
        request_id,
    ))
}

pub(super) async fn handle_chat_human_response(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        false,
        false,
        Some(&["guidanceId", "response"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let guidance_id = match optional_str(
        &parsed,
        "guidanceId",
        "",
        Some(MAX_HUMAN_GATE_REQUEST_ID_LENGTH),
    ) {
        Ok(s) => s,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let response_text = match parsed.get("response") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => {
            if s.chars().count() > MAX_HUMAN_GATE_RESPONSE_LENGTH {
                return Some(v4_bad_request(
                    method,
                    &format!("'response' exceeds {MAX_HUMAN_GATE_RESPONSE_LENGTH} characters"),
                    path,
                    request_id,
                ));
            }
            s.clone()
        }
        _ => {
            return Some(v4_bad_request(
                method,
                "'response' must be a string",
                path,
                request_id,
            ));
        }
    };
    if guidance_id.is_empty() {
        return Some(v4_bad_request(method, "No guidanceId", path, request_id));
    }
    if response_text.trim().is_empty() {
        return Some(v4_bad_request(method, "No response text", path, request_id));
    }
    if let Some(execution) = routes.task_execution().cloned() {
        let result = tokio::task::spawn_blocking(move || {
            execution.answer_human_guidance(owner_id, &guidance_id, &response_text)
        })
        .await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(
                method,
                error.status,
                &error.code,
                &error.title,
                &error.detail,
                path,
                request_id,
            ),
            Err(_) => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The execution owner did not confirm the guidance response.",
                path,
                request_id,
            ),
        });
    }
    Some(v4_not_found(
        method,
        "Guidance request not found or expired",
        path,
        request_id,
    ))
}

pub(super) async fn handle_chat_abort(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(execution) = routes.task_execution() {
        match execution.abort_task(owner_id, task_id) {
            Ok(data) => return Some(v4_json_response(method, StatusCode::OK, &data, request_id)),
            Err(error) if error.status == StatusCode::NOT_FOUND => {}
            Err(error) => {
                return Some(v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                ))
            }
        }
    }
    let mut payload = Map::new();
    payload.insert("key".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner_id));
    payload.insert("include_terminal_payload".to_owned(), Value::Bool(false));
    payload.insert("include_metadata".to_owned(), Value::Bool(false));
    match routes.query("task_results.replay_get", payload).await {
        Ok(Value::Object(obj)) => {
            let status = obj
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if status == "running" || status == "pending" {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::CONFLICT,
                    "task_abort_unavailable",
                    "The running task is owned by the resident execution host",
                    path,
                    request_id,
                ));
            }
            Some(v4_not_found(method, "Not found", path, request_id))
        }
        Ok(_) => Some(v4_not_found(method, "Not found", path, request_id)),
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
}

pub(super) async fn handle_chat_interrupt_command(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if let Some(execution) = routes.task_execution().cloned() {
        let task_id = task_id.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            execution.interrupt_task_command(owner_id, &task_id)
        })
        .await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(
                method,
                error.status,
                &error.code,
                &error.title,
                &error.detail,
                path,
                request_id,
            ),
            Err(_) => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The execution owner did not confirm the interrupt.",
                path,
                request_id,
            ),
        });
    }
    Some(v4_not_found(method, "Not found", path, request_id))
}

pub(super) async fn handle_chat_background_command(
    routes: &NativeRoutes,
    task_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(&["roundNum", "toolCallId"]),
    ) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let Some(round_num) = parsed.get("roundNum").and_then(is_strict_int) else {
        return Some(v4_bad_request(
            method,
            "'roundNum' must be an integer",
            path,
            request_id,
        ));
    };
    if round_num < 1 {
        return Some(v4_bad_request(
            method,
            "'roundNum' must be >= 1",
            path,
            request_id,
        ));
    }
    let tool_call_id = match parsed.get("toolCallId") {
        Some(Value::String(s)) if !s.trim().is_empty() && s.trim().chars().count() <= 256 => {
            s.trim()
        }
        Some(Value::String(s)) if s.trim().chars().count() > 256 => {
            return Some(v4_bad_request(
                method,
                "'toolCallId' exceeds 256 characters",
                path,
                request_id,
            ));
        }
        _ => {
            return Some(v4_bad_request(
                method,
                "'toolCallId' is required",
                path,
                request_id,
            ));
        }
    };
    let Ok(round_num) = u32::try_from(round_num) else {
        return Some(v4_bad_request(
            method,
            "'roundNum' exceeds supported range",
            path,
            request_id,
        ));
    };
    if let Some(execution) = routes.task_execution().cloned() {
        let task_id = task_id.to_owned();
        let tool_call_id = tool_call_id.to_owned();
        let result = tokio::task::spawn_blocking(move || {
            execution.background_task_command(owner_id, &task_id, round_num, &tool_call_id)
        })
        .await;
        return Some(match result {
            Ok(Ok(data)) => v4_json_response(method, StatusCode::OK, &data, request_id),
            Ok(Err(error)) => v4_problem(
                method,
                error.status,
                &error.code,
                &error.title,
                &error.detail,
                path,
                request_id,
            ),
            Err(_) => v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "The execution owner did not confirm the command handoff.",
                path,
                request_id,
            ),
        });
    }
    Some(v4_not_found(method, "Not found", path, request_id))
}

pub(super) async fn handle_autopilot_kick(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    let parsed = match parse_json_body(body, headers, false, false, Some(&["config", "convId"])) {
        Ok(m) => m,
        Err(detail) => return Some(v4_bad_request(method, &detail, path, request_id)),
    };
    let conv_id = py_truthy_str(parsed.get("convId")).trim().to_owned();
    if conv_id.is_empty() {
        return Some(v4_bad_request(
            method,
            "convId is required",
            path,
            request_id,
        ));
    }
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(true));
    let conv_val = match routes.query("conversation.get", conv_payload).await {
        Ok(v) => v,
        Err(error) => {
            return Some(crate::routes::v4_storage_problem(
                method, &error, path, request_id, false,
            ));
        }
    };
    let Some(conv_obj) = conv_val.as_object() else {
        return Some(v4_conflict(
            method,
            "conversation_not_found",
            path,
            request_id,
        ));
    };
    let messages = conv_obj
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    if messages.is_empty() {
        return Some(v4_conflict(method, "conversation_empty", path, request_id));
    }
    Some(crate::routes::v4_native_route_unavailable(
        method,
        "Autopilot kick execution is not implemented in the native host.",
        path,
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_compact_conversation(
    routes: &NativeRoutes,
    conv_id: &str,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };
    if !body.is_empty() {
        let Ok(raw_str) = std::str::from_utf8(body) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "invalid_json",
                path,
                request_id,
            ));
        };
        let Ok(parsed_val) = serde_json::from_str::<Value>(raw_str) else {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "invalid_json",
                path,
                request_id,
            ));
        };
        if !parsed_val.is_object() {
            return Some(v4_problem_with_code(
                method,
                StatusCode::BAD_REQUEST,
                "invalid_body",
                "invalid_body",
                path,
                request_id,
            ));
        }
    }
    let _ = headers;

    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_val = match routes.query("conversation.get", conv_payload).await {
        Ok(v) => v,
        Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
    };
    let Some(conv_obj) = conv_val.as_object() else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::NOT_FOUND,
            "not_found",
            "not_found",
            path,
            request_id,
        ));
    };
    let settings = conv_obj
        .get("settings")
        .or_else(|| conv_obj.get("metadata").and_then(|m| m.get("settings")));
    let mut protection: Option<(&'static str, &'static str)> = None;
    if conv_id.starts_with("coordinator-") {
        protection = Some(("coordinator_context_compaction_unsupported", "coordinator"));
    } else if let Some(project_path) = settings
        .and_then(Value::as_object)
        .and_then(|s| s.get("projectPath"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        protection = match crate::routes::projects::project_compaction_protection(
            routes,
            owner_id,
            project_path,
            conv_id,
        )
        .await
        {
            Ok(protection) => protection,
            Err(error) => {
                return Some(crate::routes::projects::project_error_response(
                    method, path, request_id, error,
                ));
            }
        };
    }

    // The owned metadata count is available even without the execution host.
    let metadata_count = conv_obj
        .get("metadata")
        .and_then(|metadata| metadata.get("msg_count"))
        .or_else(|| conv_obj.get("msgCount"))
        .or_else(|| conv_obj.get("msg_count"))
        .and_then(Value::as_i64);
    let tenant = crate::routes::tenant_id_str(principal);
    if let Some(response) = schedule_compaction_or_get_pending(
        routes,
        conv_id,
        owner_id,
        &tenant,
        protection.map(|(reason, _)| reason),
        method,
        path,
        request_id,
    )
    .await
    {
        return Some(response);
    }
    if metadata_count == Some(0) {
        return Some(v4_problem_with_code(
            method,
            StatusCode::UNPROCESSABLE_ENTITY,
            "nothing_to_compact",
            "nothing_to_compact",
            path,
            request_id,
        ));
    }

    let Some(execution) = routes.task_execution().cloned() else {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "compaction_requires_execution_host",
            "Compaction unavailable",
            path,
            request_id,
        ));
    };
    let document = match get_document(routes, conv_id, owner_id, 0, None).await {
        Ok(Some(document)) => Value::Object(document),
        Ok(None) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::NOT_FOUND,
                "not_found",
                "not_found",
                path,
                request_id,
            ))
        }
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    };
    let conversation = conv_id.to_owned();
    let execution_tenant = tenant.clone();
    let billing = principal
        .filter(|principal| !principal.via_open_mode && !principal.account_user_id.is_empty())
        .filter(|_| crate::routes::billing::billing_enabled(&routes.data_dir()))
        .map(|principal| crate::routes::execution::CompactionBilling {
            wallet: principal.account_user_id.clone(),
            margin: crate::routes::billing::read_default_margin(&routes.data_dir()),
        });
    let result = tokio::task::spawn_blocking(move || {
        execution.compact_idle_conversation(
            owner_id,
            &execution_tenant,
            &conversation,
            &document,
            billing.as_ref(),
        )
    })
    .await;
    Some(match result {
        Ok(Ok(value)) => v4_json_response(method, StatusCode::OK, &value, request_id),
        Ok(Err(error))
            if error.status == StatusCode::CONFLICT
                && error.code == "compaction_conversation_busy" =>
        {
            return schedule_compaction_or_get_pending(
                routes,
                conv_id,
                owner_id,
                &tenant,
                Some("compaction_conversation_busy"),
                method,
                path,
                request_id,
            )
            .await;
        }
        Ok(Err(error)) => v4_problem(
            method,
            error.status,
            &error.code,
            &error.title,
            &error.detail,
            path,
            request_id,
        ),
        Err(_) => v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "compaction_execution_failed",
            "Compaction execution failed",
            path,
            request_id,
        ),
    })
}

async fn schedule_compaction_or_get_pending(
    routes: &NativeRoutes,
    conv_id: &str,
    owner_id: i64,
    tenant: &str,
    reason: Option<&str>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let response = |id: String, requested_at: i64, reason: Option<String>, already_scheduled| async move {
        let protection = match reason.as_deref() {
            Some("coordinator_context_compaction_unsupported") => Some("coordinator"),
            Some("project_context_compaction_unsupported") => Some("project"),
            _ => None,
        };
        let attached = if let Some(execution) = routes
            .task_execution()
            .cloned()
            .filter(|_| protection.is_none())
        {
            let (conversation, tenant, request) =
                (conv_id.to_owned(), tenant.to_owned(), id.clone());
            tokio::task::spawn_blocking(move || {
                execution.hint_scheduled_compaction(owner_id, &tenant, &conversation, &request)
            })
            .await
            .unwrap_or(false)
        } else {
            false
        };
        v4_json_response(
            method,
            StatusCode::OK,
            &json!({
                "scheduled": true,
                "alreadyScheduled": already_scheduled,
                "requestId": id,
                "requestedAt": requested_at,
                "protection": protection,
                "appliesAt": if attached { "next_model_call" } else { "next_reply" },
            }),
            request_id,
        )
    };
    let existing_marker = |row: &Value| -> Option<(String, i64, Option<String>)> {
        let marker = row.get("value")?;
        if row["version"].as_u64().is_none_or(|version| version == 0)
            || marker["owner"].as_i64() != Some(owner_id)
            || marker["conversationId"].as_str() != Some(conv_id)
        {
            return None;
        }
        let id = marker["requestId"].as_str()?;
        let requested_at = marker["requestedAt"].as_i64()?;
        Some((
            id.to_owned(),
            requested_at,
            marker["reason"].as_str().map(str::to_owned),
        ))
    };
    let conflict = || {
        v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "compaction_schedule_conflict",
            "The scheduled compaction changed; reload before retrying",
            path,
            request_id,
        )
    };
    let respond_existing = |row: Value| async move {
        match existing_marker(&row) {
            Some((id, requested_at, reason)) => response(id, requested_at, reason, true).await,
            None => conflict(),
        }
    };

    let selector = scheduled_compaction_selector(conv_id, owner_id);
    match routes.query("record.get", selector.clone()).await {
        Ok(Value::Null) => {}
        Ok(row) => return Some(respond_existing(row).await),
        Err(error) => return Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
    let reason = reason?;
    let Ok(id) = random_hex(16) else {
        return Some(crate::routes::v4_internal_error(
            method,
            "Cannot assign a compaction request identity",
            path,
            request_id,
        ));
    };
    let requested_at = now_millis();
    let mut payload = selector.clone();
    payload.insert(
        "value".to_owned(),
        json!({
            "owner": owner_id,
            "conversationId": conv_id,
            "requestId": id,
            "requestedAt": requested_at,
            "reason": reason,
        }),
    );
    payload.insert("expected_version".to_owned(), Value::from(0));
    Some(
        match routes
            .command(
                "record.put",
                payload,
                Some(format!("working-view-compaction:{id}")),
            )
            .await
        {
            Ok(acknowledged) if acknowledged["version"].as_u64() == Some(1) => {
                response(id, requested_at, Some(reason.to_owned()), false).await
            }
            Ok(_) => crate::routes::v4_internal_error(
                method,
                "Storage did not acknowledge the compaction schedule",
                path,
                request_id,
            ),
            Err(error) if error.code == "database_conflict" => {
                match routes.query("record.get", selector).await {
                    Ok(row) => respond_existing(row).await,
                    Err(error) => v4_storage_problem(method, &error, path, request_id, false),
                }
            }
            Err(error) => v4_storage_problem(method, &error, path, request_id, false),
        },
    )
}

async fn load_usage_recovery_source_and_attempt(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    owner_id: i64,
) -> Result<(Map<String, Value>, Map<String, Value>), RouteStorageError> {
    let mut turn_payload = Map::new();
    turn_payload.insert(
        "conversation_id".to_owned(),
        Value::String(conv_id.to_owned()),
    );
    turn_payload.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
    turn_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let turn_val = routes.query("turn.get", turn_payload).await?;
    let Some(source) = turn_val.as_object().cloned() else {
        return Err(RouteStorageError::new(
            "database_not_found",
            "Turn not found",
            false,
            None,
            None,
        ));
    };
    let attempt = if let Some(att_id) = source
        .get("currentAttemptId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        let mut att_payload = Map::new();
        att_payload.insert("attempt_id".to_owned(), Value::String(att_id.to_owned()));
        att_payload.insert("user_id".to_owned(), Value::from(owner_id));
        att_payload.insert("include_execution_config".to_owned(), Value::Bool(true));
        match routes.query("turn.attempt.get", att_payload).await {
            Ok(Value::Object(m)) if m.get("attemptId").and_then(Value::as_str) == Some(att_id) => m,
            Ok(_) => Map::new(),
            Err(err) => return Err(err),
        }
    } else {
        Map::new()
    };
    Ok((source, attempt))
}

pub(super) async fn handle_usage_recovery_get_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let Some(owner_id) = require_owner_id(principal) else {
        let mut resp = native_error_response(
            method,
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            None,
            request_id,
        );
        resp.headers_mut()
            .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
        return Some(resp);
    };
    let (source, attempt) =
        match load_usage_recovery_source_and_attempt(routes, conv_id, turn_id, owner_id).await {
            Ok(pair) => pair,
            Err(err) => {
                let mut resp = native_turn_command_error(
                    method,
                    &err,
                    "turn.usage_recovery.inspect",
                    request_id,
                );
                resp.headers_mut()
                    .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
                return Some(resp);
            }
        };
    let (reason, budget) =
        usage_recovery_preview::blocked_reason(conv_id, turn_id, &source, &attempt);
    let proj_rev = source
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let preview = tofu_conversation_sync::usage_recovery::build_recovery_preview(
        conv_id, turn_id, proj_rev, reason, &budget,
    );
    let mut resp = raw_v3_ok(method, &preview);
    resp.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    Some(resp)
}

fn raw_v3_lifecycle_conflict(
    method: &Method,
    code: &str,
    message: &str,
    source: &Map<String, Value>,
) -> Response<BoxBody> {
    let mut conflict_turn = Map::new();
    for field in [
        "conversationId",
        "turnId",
        "currentAttemptId",
        "projectionRevision",
    ] {
        if let Some(v) = source.get(field) {
            conflict_turn.insert(field.to_owned(), v.clone());
        }
    }
    let mut payload = Map::new();
    payload.insert("ok".to_owned(), Value::Bool(false));
    payload.insert(
        "error".to_owned(),
        json!({ "kind": code, "message": message }),
    );
    if !conflict_turn.is_empty() {
        payload.insert("conflictTurn".to_owned(), Value::Object(conflict_turn));
    }
    let bytes =
        serde_json::to_vec(&Value::Object(payload)).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    json_bytes_response(method, StatusCode::CONFLICT, bytes, None, &[])
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_usage_recovery_post_v3(
    routes: &NativeRoutes,
    conv_id: &str,
    turn_id: &str,
    method: &Method,
    headers: &HeaderMap,
    body: &[u8],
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
    let parsed = match parse_json_body(
        body,
        headers,
        true,
        false,
        Some(&[
            "commandId",
            "expectedProjectionRevision",
            "confirmed",
            "budget",
        ]),
    ) {
        Ok(m) => m,
        Err(detail) => {
            return Some(native_error_response(
                method,
                StatusCode::BAD_REQUEST,
                &detail,
                None,
                request_id,
            ));
        }
    };
    let cmd_ok = parsed
        .get("commandId")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty() && s.chars().count() <= 256);
    let expected_rev = parsed
        .get("expectedProjectionRevision")
        .and_then(is_strict_int)
        .filter(|&v| v >= 0);
    let confirmed_ok = parsed.get("confirmed") == Some(&Value::Bool(true));
    let budget_ok = parsed
        .get("budget")
        .and_then(Value::as_object)
        .is_some_and(|b| {
            b.len() == 3
                && b.get("maxTokens")
                    .and_then(is_strict_int)
                    .is_some_and(|v| (1..=9_007_199_254_740_991).contains(&v))
                && b.get("maxToolCalls")
                    .and_then(is_strict_int)
                    .is_some_and(|v| (0..=9_007_199_254_740_991).contains(&v))
                && b.get("durationSeconds")
                    .and_then(is_strict_int)
                    .is_some_and(|v| (1..=86_400).contains(&v))
        });
    if !cmd_ok || expected_rev.is_none() || !confirmed_ok || !budget_ok {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "RecoverUsageRequest contract violation",
            None,
            request_id,
        ));
    }
    let expected_rev = expected_rev.unwrap();

    let (source, attempt) =
        match load_usage_recovery_source_and_attempt(routes, conv_id, turn_id, owner_id).await {
            Ok(pair) => pair,
            Err(err) => {
                return Some(native_turn_command_error(
                    method,
                    &err,
                    "turn.usage_recovery",
                    request_id,
                ));
            }
        };
    let source_rev = source
        .get("projectionRevision")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    if expected_rev != source_rev {
        return Some(raw_v3_lifecycle_conflict(
            method,
            "projection_conflict",
            "Saved progress changed. Check recovery again.",
            &source,
        ));
    }
    let (reason, _) = usage_recovery_preview::blocked_reason(conv_id, turn_id, &source, &attempt);
    Some(raw_v3_lifecycle_conflict(
        method,
        "usage_recovery_blocked",
        reason,
        &source,
    ))
}
