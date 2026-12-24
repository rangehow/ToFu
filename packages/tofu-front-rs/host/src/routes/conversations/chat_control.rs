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
    let queue_id = format!(
        "ap_{}",
        random_hex(8).unwrap_or_else(|_| now_millis().to_string())
    );
    let mut arm_payload = Map::new();
    arm_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    arm_payload.insert("user_id".to_owned(), Value::from(owner_id));
    arm_payload.insert("queue_id".to_owned(), Value::String(queue_id.clone()));
    arm_payload.insert("config".to_owned(), json!({ "source": "http_arm" }));
    let arm_cmd_id = http_idempotency_command_id(
        "queue.autopilot.arm",
        owner_id,
        &conv_id,
        headers,
        request_id,
    );
    let (marker_added, continuation_queued, resolved_queue_id, marker_error): (
        bool,
        bool,
        Value,
        Value,
    ) = match routes
        .command("queue.autopilot.arm", arm_payload, Some(arm_cmd_id))
        .await
    {
        Ok(val) => {
            let added = val
                .get("armed")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| val.get("ok").and_then(Value::as_bool) == Some(true));
            let qid = val
                .get("queueId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| added.then(|| queue_id.clone()));
            let queued = qid.is_some();
            (
                added,
                queued,
                qid.map(Value::String).unwrap_or(Value::Null),
                Value::Null,
            )
        }
        Err(err) => (false, false, Value::Null, Value::String(err.code)),
    };
    routes.notify_conv_changed(owner_id, &conv_id, None, false);
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "armed": true,
            "taskIds": [],
            "deferred": !continuation_queued,
            "continuationQueued": continuation_queued,
            "queueId": resolved_queue_id,
            "error": marker_error,
            "markerAdded": marker_added,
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
    if conversation_has_active_worker_job(routes, owner_id, &conv_id).await {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "autopilot_busy",
            "Autopilot cannot be disarmed while a worker or autopilot queue item is active",
            path,
            request_id,
        ));
    }
    let mut clear_marker_payload = Map::new();
    clear_marker_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    clear_marker_payload.insert("user_id".to_owned(), Value::from(owner_id));
    let clear_marker_cmd_id = http_idempotency_command_id(
        "queue.autopilot.clear",
        owner_id,
        &conv_id,
        headers,
        request_id,
    );
    let marker_cleared = routes
        .command(
            "queue.autopilot.clear",
            clear_marker_payload,
            Some(clear_marker_cmd_id),
        )
        .await
        .ok()
        .and_then(|v| v.get("cleared").and_then(Value::as_bool))
        .unwrap_or(false);

    let mut clear_kind_payload = Map::new();
    clear_kind_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    clear_kind_payload.insert("user_id".to_owned(), Value::from(owner_id));
    clear_kind_payload.insert("kind".to_owned(), Value::String("autopilot".to_owned()));
    let clear_kind_cmd_id =
        http_idempotency_command_id("queue.kind.clear", owner_id, &conv_id, headers, request_id);
    let queued_continuations_cleared = routes
        .command(
            "queue.kind.clear",
            clear_kind_payload,
            Some(clear_kind_cmd_id),
        )
        .await
        .ok()
        .and_then(|v| v.get("cleared").and_then(Value::as_u64))
        .unwrap_or(0);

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
    let disarmed = setting_persisted || marker_cleared || queued_continuations_cleared > 0;
    if disarmed {
        routes.notify_conv_changed(owner_id, &conv_id, None, false);
    }
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({
            "disarmed": disarmed,
            "markerCleared": marker_cleared,
            "queuedContinuationsCleared": queued_continuations_cleared,
            "taskIds": [],
            "legacyConfigTaskIds": [],
            "settingPersisted": setting_persisted,
            "modeEnabled": mode_enabled,
            "error": setting_error,
        }),
        request_id,
    ))
}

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
        let result = crate::spawn_blocking(move || {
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
        let result = crate::spawn_blocking(move || {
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
    if let Some(execution) = routes.task_execution().cloned() {
        let task_id_owned = task_id.to_owned();
        let abort_res =
            crate::spawn_blocking(move || execution.abort_task(owner_id, &task_id_owned)).await;
        match abort_res {
            Ok(Ok(data)) => {
                return Some(v4_json_response(method, StatusCode::OK, &data, request_id))
            }
            Ok(Err(error)) if error.status == StatusCode::NOT_FOUND => {}
            Ok(Err(error)) => {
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
            Err(_) => {}
        }
    }
    if task_id.starts_with("conversation-attempt:") || task_id.starts_with("conversation-plan:") {
        let now_ms = crate::routes::now_millis();
        let cancel_payload = Map::from_iter([
            ("task_id".to_owned(), Value::String(task_id.to_owned())),
            ("user_id".to_owned(), Value::from(owner_id)),
            ("now_ms".to_owned(), Value::from(now_ms)),
            (
                "reason".to_owned(),
                Value::String("chat_aborted_by_user".to_owned()),
            ),
        ]);
        let now_ms_str = now_ms.to_string();
        let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
            "chat-abort-cancel",
            owner_id,
            format!("chat-abort-cancel:{owner_id}:{task_id}:{now_ms}"),
            &[task_id, now_ms_str.as_str()],
        );
        if let Ok(result) = routes
            .command("worker_job.request_cancel", cancel_payload, Some(cmd_id))
            .await
        {
            if result.get("accepted") == Some(&Value::Bool(true)) {
                return Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({
                        "aborted": true,
                        "taskId": task_id,
                        "status": "abort_signaled",
                    }),
                    request_id,
                ));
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
        let result =
            crate::spawn_blocking(move || execution.interrupt_task_command(owner_id, &task_id))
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
        let result = crate::spawn_blocking(move || {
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

const AUTOPILOT_KICK_PROMPT: &str = "Continue advancing the current task autonomously.";

fn autopilot_identity_contract(
) -> &'static tofu_conversation_sync::execution_identity::IdentityContract {
    static CONTRACT: OnceLock<tofu_conversation_sync::execution_identity::IdentityContract> =
        OnceLock::new();
    CONTRACT.get_or_init(|| {
        let source =
            include_str!("../../../../../../contracts/conversation_execution_identity_v1.json");
        tofu_conversation_sync::execution_identity::IdentityContract::from_value(
            &serde_json::from_str(source).expect("execution identity JSON"),
        )
        .expect("execution identity contract")
    })
}

/// Creates missing managed workspace directories beneath `root`.
/// Performs blocking `std::fs` calls and must only run inside `crate::spawn_blocking`
/// (invoked from `handle_autopilot_kick`'s `spawn_blocking` closure below).
fn ensure_autopilot_managed_dir(
    root: &std::path::Path,
    directory: &std::path::Path,
) -> std::io::Result<()> {
    let relative = directory
        .strip_prefix(root)
        .map_err(std::io::Error::other)?;
    let mut current = root.to_path_buf();
    for part in relative.components() {
        let std::path::Component::Normal(part) = part else {
            return Err(std::io::Error::other("Invalid workspace path"));
        };
        current.push(part);
        match std::fs::create_dir(&current) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !std::fs::symlink_metadata(&current)?.is_dir() {
                    return Err(std::io::Error::other("Invalid workspace directory"));
                }
            }
            Err(error) => return Err(error),
        }
    }
    Ok(())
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
    let principal = match crate::routes::require_principal(principal, method, path, request_id) {
        Ok(p) => p,
        Err(resp) => return Some(resp),
    };
    let Some(owner_id) = require_owner_id(Some(principal)) else {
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
    let request_config = match parsed.get("config") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(cfg)) => cfg.clone(),
        Some(_) => {
            return Some(v4_bad_request(
                method,
                "config must be an object",
                path,
                request_id,
            ));
        }
    };
    let mut conv_payload = Map::new();
    conv_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
    conv_payload.insert("user_id".to_owned(), Value::from(owner_id));
    conv_payload.insert("derive_messages".to_owned(), Value::Bool(false));
    let conv_val = match routes.query("conversation.get", conv_payload).await {
        Ok(v) => v,
        Err(error) => {
            return Some(v4_storage_problem(method, &error, path, request_id, false));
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
    let metadata_count = conv_obj
        .get("metadata")
        .and_then(|m| m.get("msg_count").or_else(|| m.get("msgCount")))
        .or_else(|| conv_obj.get("msgCount"))
        .or_else(|| conv_obj.get("msg_count"))
        .and_then(Value::as_u64);
    let conversation_empty = match metadata_count {
        Some(count) => count == 0,
        None => {
            let inline_non_empty = conv_obj
                .get("messages")
                .and_then(Value::as_array)
                .is_some_and(|messages| !messages.is_empty());
            if inline_non_empty {
                false
            } else {
                // Fallback when a store omits `msg_count`: request a single-message
                // window so emptiness is never misreported without an unwindowed read.
                let mut probe_payload = Map::new();
                probe_payload.insert("conv_id".to_owned(), Value::String(conv_id.clone()));
                probe_payload.insert("user_id".to_owned(), Value::from(owner_id));
                probe_payload.insert("derive_messages".to_owned(), Value::Bool(true));
                probe_payload.insert("message_window".to_owned(), Value::from(1));
                let probe_val = match routes.query("conversation.get", probe_payload).await {
                    Ok(v) => v,
                    Err(error) => {
                        return Some(v4_storage_problem(method, &error, path, request_id, false));
                    }
                };
                let Some(probe_obj) = probe_val.as_object() else {
                    return Some(v4_conflict(
                        method,
                        "conversation_not_found",
                        path,
                        request_id,
                    ));
                };
                let probe_count = probe_obj
                    .get("metadata")
                    .and_then(|m| m.get("msg_count").or_else(|| m.get("msgCount")))
                    .or_else(|| probe_val.pointer("/message_page/total_count"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let probe_non_empty = probe_obj
                    .get("messages")
                    .and_then(Value::as_array)
                    .is_some_and(|messages| !messages.is_empty());
                probe_count == 0 && !probe_non_empty
            }
        }
    };
    if conversation_empty {
        return Some(v4_conflict(method, "conversation_empty", path, request_id));
    }
    if conversation_has_active_worker_job(routes, owner_id, &conv_id).await {
        return Some(v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "conversation_busy",
            "conversation_busy",
            path,
            request_id,
        ));
    }

    let authority_tenant = routes.store.bound_tenant_id().map(|id| id.to_string());
    let tenant: Option<String> = if let Some(bound_owner) = routes.store.bound_sqlite_owner() {
        if u64::try_from(owner_id).ok() != Some(bound_owner) || principal.tenant_id.is_some() {
            return Some(v4_forbidden(
                method,
                "Conversation tenant differs from the storage scope",
                path,
                request_id,
            ));
        }
        None
    } else {
        if authority_tenant
            .as_deref()
            .zip(principal.tenant_id.as_deref())
            .is_some_and(|(authority, authenticated)| authority != authenticated)
        {
            return Some(v4_forbidden(
                method,
                "Conversation tenant differs from the storage scope",
                path,
                request_id,
            ));
        }
        principal.tenant_id.clone().or(authority_tenant)
    };

    let metadata = conv_obj.get("metadata").and_then(Value::as_object);
    let stored_settings = conv_obj
        .get("settings")
        .or_else(|| metadata.and_then(|m| m.get("settings")))
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let expected_revision = metadata
        .and_then(|m| m.get("rev"))
        .or_else(|| conv_obj.get("rev"))
        .and_then(Value::as_u64);

    let now_ms = now_millis();
    let data_dir = routes.data_dir();
    let config_dir = routes.config_dir();
    let conv_id_clone = conv_id.clone();
    let tenant_clone = tenant.clone();
    let has_conversations_scope = principal.has_scope("conversations");
    let has_admin_scope = principal.has_scope("admin");

    let config_res = crate::spawn_blocking(move || -> Result<Map<String, Value>, (StatusCode, &'static str, &'static str)> {
        let default_model = tofu_core_utils::server_config::default_conversation_model(
            &tofu_core_utils::server_config::read_saved(&config_dir),
        );
        let mut defaults = Map::new();
        defaults.insert("serverModel".to_owned(), Value::String(default_model));
        for key in [
            "maxTokens",
            "systemPrompt",
            "systemPromptMode",
            "systemPromptBlocks",
            "temperature",
        ] {
            if let Some(val) = stored_settings.get(key) {
                defaults.insert(key.to_owned(), val.clone());
            }
        }
        let mut merged_conv = stored_settings.clone();
        for (k, v) in &request_config {
            if !v.is_null() {
                merged_conv.insert(k.clone(), v.clone());
            }
        }
        let mut config = super::settings_resolution::resolve_conv_config_map(
            &merged_conv,
            &request_config,
            &defaults,
            false,
        );
        if config
            .get("model")
            .and_then(Value::as_str)
            .is_none_or(|m| m.trim().is_empty())
        {
            return Err((
                StatusCode::BAD_REQUEST,
                "bad_request",
                "A conversation model is required",
            ));
        }
        if !has_admin_scope {
            config.remove("schedulerEnabled");
        }
        config.insert("autopilot".to_owned(), Value::Bool(true));
        config.insert("autopilotEnabled".to_owned(), Value::Bool(true));
        config.insert("planMode".to_owned(), Value::Bool(false));
        config.insert("imageGenMode".to_owned(), Value::Bool(false));
        config.insert("activeFlow".to_owned(), Value::String(String::new()));
        config.insert("chatMode".to_owned(), Value::String("chat".to_owned()));
        for key in ["flowDefinition", "flowBuiltin", "flowId"] {
            config.remove(key);
        }
        // Strip all reserved/attended-only identity keys so a synthetic autopilot
        // continuation never inherits human attended execution authority (R9).
        let mut config = tofu_conversation_sync::execution_identity::public_execution_fields(
            &config,
            &autopilot_identity_contract().reserved_fields,
        );
        for key in RESERVED_EXECUTION_FIELDS {
            config.remove(key);
        }
        for key in [
            tofu_contracts::coordinator_report::ATTEMPT_SCOPE,
            tofu_contracts::router_report_notice::ATTEMPT_DESTINATION,
            tofu_contracts::working_facts_records::ATTEMPT_SCOPE,
            "_automationAgentAttemptBinding",
        ] {
            config.remove(key);
        }
        config.insert(
            "_turnPrincipalTenantId".to_owned(),
            Value::String(tenant_clone.as_deref().unwrap_or("").to_owned()),
        );
        if let Ok(root) = data_dir.canonicalize() {
            let tenant_root = root.join("conversation-tenants").join(
                crate::routes::sha256_hex(tenant_clone.as_deref().unwrap_or_default().as_bytes()),
            );
            if let Ok(resolved) = tofu_conversation_sync::workspace::resolve_workspace_config(
                &config,
                &conv_id_clone,
                Some(owner_id),
                &tenant_root.to_string_lossy(),
                true,
            ) {
                if let Some(ws_cfg) = resolved.get("config").and_then(Value::as_object).cloned() {
                    config = ws_cfg;
                    if let Some(workspace) = config.get("projectPath").and_then(Value::as_str).map(str::to_owned) {
                        let ws_path = std::path::Path::new(&workspace);
                        if ws_path.starts_with(&root) {
                            let _ = ensure_autopilot_managed_dir(&root, ws_path);
                        } else if ws_path.is_absolute() {
                            if let Ok(canon) = ws_path.canonicalize() {
                                if canon.is_dir() {
                                    let canon_str = canon.to_string_lossy().into_owned();
                                    config.insert("projectPath".to_owned(), Value::String(canon_str.clone()));
                                    config.insert("workspace".to_owned(), Value::String(canon_str));
                                }
                            }
                        }
                    }
                }
            }
        }
        config.insert(
            tofu_conversation_sync::command_policy::ATTEMPT_DISPATCH_REQUEST_STARTED_AT_MS_CONFIG_KEY
                .to_owned(),
            json!(now_ms),
        );
        if has_conversations_scope {
            config.insert("_loadOwnedConversationReferences".to_owned(), Value::Bool(true));
        }
        Ok(config)
    })
    .await;

    let config = match config_res {
        Ok(Ok(cfg)) => cfg,
        Ok(Err((status, code, detail))) => {
            return Some(v4_problem_with_code(
                method, status, code, detail, path, request_id,
            ));
        }
        Err(_) => {
            return Some(v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "execution_host_unavailable",
                "Conversation execution scope is unavailable",
                path,
                request_id,
            ));
        }
    };

    let command_id =
        http_idempotency_command_id("autopilot.kick", owner_id, &conv_id, headers, request_id);
    let input_projection = json!({
        "role": "user",
        "content": AUTOPILOT_KICK_PROMPT,
        "timestamp": now_ms,
        "_msgId": command_id,
        "_isVirtualUser": true,
        "origin": {
            "blockId": "origin",
            "initiator": "autopilot",
        },
        "autopilotKick": true,
    });
    let mut pair_payload = Map::new();
    pair_payload.insert("conversation_id".to_owned(), Value::String(conv_id.clone()));
    pair_payload.insert("user_id".to_owned(), Value::from(owner_id));
    pair_payload.insert("command_id".to_owned(), Value::String(command_id.clone()));
    pair_payload.insert("lane_id".to_owned(), Value::String("main".to_owned()));
    pair_payload.insert(
        "input_actor".to_owned(),
        Value::String("virtual_user".to_owned()),
    );
    pair_payload.insert("input_kind".to_owned(), Value::String("input".to_owned()));
    pair_payload.insert(
        "output_actor".to_owned(),
        Value::String("assistant".to_owned()),
    );
    pair_payload.insert("kind".to_owned(), Value::String("reply".to_owned()));
    pair_payload.insert("input_projection".to_owned(), input_projection);
    pair_payload.insert(
        "dispatch_mode".to_owned(),
        Value::String(
            tofu_contracts::conversation_dispatch::CONVERSATION_EXECUTOR_DISPATCH_MODE.to_owned(),
        ),
    );
    pair_payload.insert("dispatch_worker".to_owned(), Value::Bool(true));
    pair_payload.insert("require_new_conversation".to_owned(), Value::Bool(false));
    pair_payload.insert("require_lane_idle".to_owned(), Value::Bool(true));
    pair_payload.insert("reject_if_human_queued".to_owned(), Value::Bool(true));
    if let Some(rev) = expected_revision {
        pair_payload.insert(
            "expected_conversation_revision".to_owned(),
            Value::from(rev),
        );
    }
    pair_payload.insert(
        "conversation_defaults".to_owned(),
        json!({
            "allowCreate": false,
            "settings": {"autopilotEnabled": true},
        }),
    );
    pair_payload.insert("config".to_owned(), Value::Object(config));

    match routes
        .command("turn.create_pair", pair_payload, Some(command_id))
        .await
    {
        Ok(Value::Object(result)) => {
            let Some(task_id) = result
                .get("attempt")
                .and_then(|a| a.get("taskId"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            else {
                return Some(v4_problem_with_code(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "execution_host_unavailable",
                    "Autopilot continuation did not produce a task",
                    path,
                    request_id,
                ));
            };
            routes.notify_conv_changed(owner_id, &conv_id, None, false);
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({ "taskId": task_id }),
                request_id,
            ))
        }
        Ok(_) => Some(v4_problem_with_code(
            method,
            StatusCode::SERVICE_UNAVAILABLE,
            "execution_host_unavailable",
            "Autopilot continuation did not produce a task",
            path,
            request_id,
        )),
        Err(error) if error.code == "database_not_found" => Some(v4_conflict(
            method,
            "conversation_not_found",
            path,
            request_id,
        )),
        Err(error)
            if matches!(
                error.code.as_str(),
                "turn_in_progress"
                    | "turn_parent_invalid"
                    | "turn_lane_advanced"
                    | "turn_superseded_by_human"
                    | "database_conflict"
            ) =>
        {
            Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "conversation_busy",
                "conversation_busy",
                path,
                request_id,
            ))
        }
        Err(error) => Some(v4_storage_problem(method, &error, path, request_id, false)),
    }
}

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
    let billing = if let Some(principal) = principal
        .filter(|principal| !principal.via_open_mode && !principal.account_user_id.is_empty())
    {
        let data_dir = routes.data_dir();
        if crate::routes::billing::billing_enabled_async(data_dir.clone()).await {
            Some(crate::routes::execution::CompactionBilling {
                wallet: principal.account_user_id.clone(),
                margin: crate::routes::billing::read_default_margin_async(data_dir).await,
            })
        } else {
            None
        }
    } else {
        None
    };
    let result = crate::spawn_blocking(move || {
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
            crate::spawn_blocking(move || {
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
    let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
        "working-view-compaction",
        owner_id,
        format!("working-view-compaction:{id}"),
        &[conv_id, id.as_str()],
    );
    Some(
        match routes.command("record.put", payload, Some(cmd_id)).await {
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
    Some(raw_v3_ok(method, &preview))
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
    let Some(expected_rev) = expected_rev.filter(|_| cmd_ok && confirmed_ok && budget_ok) else {
        return Some(native_error_response(
            method,
            StatusCode::BAD_REQUEST,
            "RecoverUsageRequest contract violation",
            None,
            request_id,
        ));
    };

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

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct AutopilotKickStore {
        conversations: Map<String, Value>,
        active_jobs: Vec<Value>,
        tenant: u64,
        strip_messages_when_underived: bool,
        queries: Mutex<Vec<(String, Map<String, Value>)>>,
        writes: Mutex<Vec<(String, String, Map<String, Value>)>>,
    }

    impl crate::routes::ApiStoragePort for AutopilotKickStore {
        fn bound_tenant_id(&self) -> Option<u64> {
            Some(self.tenant)
        }

        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            self.queries
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            match operation {
                "conversation.get" => {
                    let derive = payload
                        .get("derive_messages")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    let window = payload
                        .get("message_window")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    if derive && window == 0 {
                        return Err(RouteStorageError::new(
                            "database_resource_exhausted",
                            "unwindowed derive_messages: true is forbidden",
                            false,
                            None,
                            None,
                        ));
                    }
                    let cid = payload.get("conv_id").and_then(Value::as_str).unwrap_or("");
                    let mut doc = self.conversations.get(cid).cloned().unwrap_or(Value::Null);
                    if let Some(obj) = doc.as_object_mut() {
                        if !derive && self.strip_messages_when_underived {
                            obj.insert("messages".to_owned(), json!([]));
                        } else if derive && window > 0 {
                            if let Some(msgs) =
                                obj.get_mut("messages").and_then(Value::as_array_mut)
                            {
                                let keep = msgs.len().saturating_sub(window as usize);
                                msgs.drain(..keep);
                            }
                        }
                    }
                    Ok(doc)
                }
                "worker_job.active.list" => Ok(Value::Array(self.active_jobs.clone())),
                other => panic!("unexpected query {other}"),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            self.writes.lock().unwrap().push((
                operation.to_owned(),
                command_id.unwrap_or("").to_owned(),
                payload.clone(),
            ));
            assert_eq!(operation, "turn.create_pair");
            Ok(json!({
                "ok": true,
                "conversationRevision": 6,
                "attempt": {
                    "attemptId": "att-kick-1",
                    "taskId": "conversation-attempt:att-kick-1",
                }
            }))
        }
    }

    async fn post_kick(routes: &NativeRoutes, body: Value) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: ["chat", "conversations"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "account-seven".into(),
            tenant_id: Some("37".into()),
        };
        let headers = [(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        )]
        .into_iter()
        .collect();
        let response = routes
            .handle(
                &Method::POST,
                "/api/v4/chat/autopilot/kick",
                None,
                &headers,
                Bytes::from(body.to_string()),
                Some(&principal),
                "req-kick-1",
            )
            .await
            .expect("autopilot kick route must be claimed");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn autopilot_kick_creates_continuation_turn_pair_and_handles_busy_or_empty() {
        let data_dir = tempfile::tempdir().unwrap();
        let mut conversations = Map::new();
        conversations.insert(
            "conv-idle".to_owned(),
            json!({
                "metadata": {"rev": 5, "msg_count": 1, "settings": {"model": "mock-model"}},
                "messages": [{"role": "user", "content": "Finish the report"}],
            }),
        );
        conversations.insert(
            "conv-no-count".to_owned(),
            json!({
                "metadata": {"rev": 3, "settings": {"model": "mock-model", "planMode": true}},
                "messages": [{"role": "user", "content": "Legacy row without msg_count"}],
            }),
        );
        conversations.insert(
            "conv-empty".to_owned(),
            json!({
                "metadata": {"rev": 1, "msg_count": 0, "settings": {"model": "mock-model"}},
                "messages": [],
            }),
        );

        let store = Arc::new(AutopilotKickStore {
            conversations: conversations.clone(),
            active_jobs: Vec::new(),
            tenant: 37,
            strip_messages_when_underived: true,
            queries: Mutex::default(),
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(data_dir.path());

        let (status, body) = post_kick(
            &routes,
            json!({
                "convId": "conv-idle",
                "config": {
                    "planMode": true,
                    "_conversationExecutionIdentity": {"attended": true},
                    "_coordinatorReportScope": {"owner": 7},
                }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["data"]["taskId"], "conversation-attempt:att-kick-1");
        {
            let queries = store.queries.lock().unwrap();
            let conv_reads: Vec<_> = queries
                .iter()
                .filter(|(op, _)| op == "conversation.get")
                .collect();
            assert_eq!(conv_reads.len(), 1, "msg_count avoids a second read");
            assert_eq!(conv_reads[0].1.get("derive_messages"), Some(&json!(false)));
            assert!(conv_reads[0].1.get("message_window").is_none());
        }
        {
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes.len(), 1);
            assert_eq!(writes[0].0, "turn.create_pair");
            assert!(!writes[0].1.is_empty());
            let payload = &writes[0].2;
            assert_eq!(payload["conversation_id"], "conv-idle");
            assert_eq!(payload["user_id"], 7);
            assert_eq!(payload["input_actor"], "virtual_user");
            assert_eq!(payload["dispatch_worker"], true);
            assert_eq!(payload["dispatch_mode"], "conversation_executor");
            assert_eq!(payload["expected_conversation_revision"], 5);
            assert!(payload.get("dispatch_principal").is_none());
            assert!(payload.get("queue_binding").is_none());
            assert_eq!(payload["config"]["autopilot"], true);
            assert_eq!(payload["config"]["planMode"], false);
            assert_eq!(payload["config"]["_turnPrincipalTenantId"], "37");
            assert!(payload["config"]
                .get("_conversationExecutionIdentity")
                .is_none());
            assert!(payload["config"]
                .get(tofu_contracts::coordinator_report::ATTEMPT_SCOPE)
                .is_none());
            assert!(payload["config"]
                .get(tofu_contracts::working_facts_records::ATTEMPT_SCOPE)
                .is_none());
            assert_eq!(payload["input_projection"]["_isVirtualUser"], true);
            let origin = payload["input_projection"]["origin"]
                .as_object()
                .expect("origin object");
            assert_eq!(
                origin,
                json!({"blockId": "origin", "initiator": "autopilot"})
                    .as_object()
                    .unwrap()
            );
            assert!(origin.keys().all(|k| {
                tofu_contracts::turn_steer::VALID_ORIGIN_FIELDS.contains(&k.as_str())
            }));
            assert!(tofu_contracts::turn_steer::VALID_ORIGIN_INITIATORS
                .contains(&origin["initiator"].as_str().unwrap()));
            assert!(payload["input_projection"]["content"]
                .as_str()
                .is_some_and(|s| !s.trim().is_empty()));
        }

        // Missing `msg_count` falls back to a bounded `message_window: 1` probe
        // (never false-empty, never unwindowed) and clears stored `planMode: true`.
        let (status, legacy_body) = post_kick(&routes, json!({"convId": "conv-no-count"})).await;
        assert_eq!(status, StatusCode::OK, "{legacy_body}");
        {
            let queries = store.queries.lock().unwrap();
            let probe = queries
                .iter()
                .filter(|(op, p)| {
                    op == "conversation.get" && p.get("conv_id") == Some(&json!("conv-no-count"))
                })
                .collect::<Vec<_>>();
            assert_eq!(probe.len(), 2);
            assert_eq!(probe[0].1.get("derive_messages"), Some(&json!(false)));
            assert_eq!(probe[1].1.get("derive_messages"), Some(&json!(true)));
            assert_eq!(probe[1].1.get("message_window"), Some(&json!(1)));
            let writes = store.writes.lock().unwrap();
            assert_eq!(writes[1].2["config"]["planMode"], false);
            assert_eq!(writes[1].2["input_actor"], "virtual_user");
        }

        // Empty conversation -> 409 conversation_empty.
        let (status, empty_body) = post_kick(&routes, json!({"convId": "conv-empty"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{empty_body}");
        assert_eq!(empty_body["detail"], "conversation_empty");

        // Busy conversation -> 409 conversation_busy.
        let busy_store = Arc::new(AutopilotKickStore {
            conversations,
            active_jobs: vec![json!({"userId": 7, "conversationId": "conv-idle"})],
            tenant: 37,
            strip_messages_when_underived: true,
            queries: Mutex::default(),
            writes: Mutex::default(),
        });
        let busy_routes =
            NativeRoutes::with_store(busy_store.clone()).with_data_dir(data_dir.path());
        let (status, busy_body) = post_kick(&busy_routes, json!({"convId": "conv-idle"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{busy_body}");
        assert_eq!(busy_body["code"], "conversation_busy");
        assert!(busy_store.writes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn chat_abort_command_id_is_bounded_and_control_free() {
        use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
        use crate::routes::ApiStoragePort;

        struct AbortCaptureStore {
            commands: Mutex<Vec<String>>,
        }

        impl ApiStoragePort for AbortCaptureStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                panic!("unexpected query {operation}");
            }

            fn command(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(operation, "worker_job.request_cancel");
                self.commands
                    .lock()
                    .unwrap()
                    .push(command_id.expect("command_id present").to_owned());
                Ok(json!({"accepted": true}))
            }
        }

        let store = Arc::new(AbortCaptureStore {
            commands: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let principal = AuthContext {
            key_id: "test".into(),
            name: "test".into(),
            scopes: ["chat"].into_iter().map(str::to_owned).collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(7),
            account_user_id: "7".into(),
            tenant_id: Some("default".into()),
        };

        let long_task = format!("conversation-attempt:{}", "x".repeat(220));
        let ctrl_task = "conversation-attempt:bad\r\nid".to_owned();
        let short_task = "conversation-attempt:ok-1".to_owned();

        for task_id in [&long_task, &ctrl_task, &short_task] {
            let encoded = crate::routes::percent_encode_component(task_id);
            let resp = handle_chat_abort(
                &routes,
                task_id,
                &Method::POST,
                &format!("/api/v4/chat/abort/{encoded}"),
                Some(&principal),
                "req",
            )
            .await
            .expect("handled");
            assert_eq!(resp.status(), StatusCode::OK);
        }

        let cmds = store.commands.lock().unwrap();
        assert_eq!(cmds.len(), 3);
        for cmd in &cmds[..2] {
            assert!(cmd.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{cmd:?}");
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()), "{cmd:?}");
            let rest = cmd.strip_prefix("chat-abort-cancel:7:").unwrap();
            assert_eq!(rest.len(), 64, "{cmd:?}");
        }
        assert!(cmds[2].starts_with("chat-abort-cancel:7:conversation-attempt:ok-1:"));
        assert!(cmds[2].len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
    }
}
