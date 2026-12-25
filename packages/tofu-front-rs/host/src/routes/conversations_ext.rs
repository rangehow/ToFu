//! Native Rust handlers for remaining conversation & turn-command endpoints
//! (mirrors `packages/tofu-front-rs/host/src/routes/conversations.rs`, `packages/tofu-front-rs/host/src/routes/conversations.rs`, and
//! `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/conversations/pending-resume`
//! - `POST` `/api/v4/conversations/pending-resume/dismiss`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/debug-messages`
//! - `POST` `/api/v4/conversations/{conv_id}/generate-title`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/attempts`
//! - `POST` `/api/v4/attempts/{attempt_id}/abort`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/file-changes/undo`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/file-changes/redo`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/plan/execute`
//! - `POST` `/api/v4/chat/abort-conv/{conv_id}`

use super::conversations::{native_turn_command_error, raw_v3_ok};
use crate::auth::AuthContext;
use crate::routes::database_panel::read_regular_nofollow_to_string_bounded;
use crate::routes::{
    now_millis, parse_json_body, percent_decode_segment, require_owner_id, update_json_file_atomic,
    v4_bad_request, v4_conditional_read_response, v4_forbidden, v4_internal_error,
    v4_json_response, v4_not_found, v4_problem, v4_problem_with_code, v4_storage_problem,
    v4_unauthorized, JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const PENDING_RESUME_MAX_ITEMS: usize = 50;

mod debug_messages;
mod file_changes;
#[cfg(unix)]
mod managed_undo;
#[cfg(unix)]
pub(super) use managed_undo::attach_legacy_file_history_resume;
#[cfg(unix)]
pub(super) use managed_undo::{
    apply as apply_managed_file_history, replay_project_command as replay_managed_file_history,
    UndoError as ManagedFileHistoryError,
};
#[cfg(unix)]
mod managed_write_effect;
#[cfg(unix)]
pub(super) use managed_write_effect::inspect_managed_file_effect;
mod live_guidance;
mod plan_execute;
mod stop;
pub(crate) use stop::persist_conversation_stop_fence;
mod turn_attempt;
mod turn_submit;
#[cfg(unix)]
pub(crate) use turn_submit::{
    verify_managed_owner_workspace, verify_managed_owner_workspace_for_owner,
};
mod turn_references;

#[derive(Clone, Copy)]
pub(super) enum AttemptAbortView<'a> {
    Attempt,
    Task(&'a str),
}

enum ConvExtRoute {
    PendingResumeGet,
    PendingResumeDismiss,
    DebugMessages(String),
    GenerateTitle(String),
    TurnCreate(String),
    AttemptCreate {
        conv_id: String,
        turn_id: String,
    },
    AttemptAbort(String),
    FileChanges {
        conv_id: String,
        turn_id: String,
        operation: &'static str,
    },
    PlanExecute {
        conv_id: String,
        turn_id: String,
    },
    ChatAbortConv(String),
}

fn match_route(method: &Method, path: &str) -> Option<ConvExtRoute> {
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/api/v4/conversations/pending-resume") => {
            return Some(ConvExtRoute::PendingResumeGet);
        }
        (&Method::POST, "/api/v4/conversations/pending-resume/dismiss") => {
            return Some(ConvExtRoute::PendingResumeDismiss);
        }
        _ => {}
    }
    if *method == Method::POST {
        if let Some(rest) = path.strip_prefix("/api/v4/attempts/") {
            if let Some(raw_aid) = rest.strip_suffix("/abort") {
                if !raw_aid.is_empty() && !raw_aid.contains('/') {
                    return Some(ConvExtRoute::AttemptAbort(percent_decode_segment(raw_aid)?));
                }
            }
        }
        if let Some(raw_cid) = path.strip_prefix("/api/v4/chat/abort-conv/") {
            if !raw_cid.is_empty() && !raw_cid.contains('/') {
                return Some(ConvExtRoute::ChatAbortConv(percent_decode_segment(
                    raw_cid,
                )?));
            }
        }
    }
    let rest = path.strip_prefix("/api/v4/conversations/")?;
    let parts: Vec<&str> = rest.split('/').collect();
    let raw_cid = *parts.first()?;
    if raw_cid.is_empty()
        || matches!(
            raw_cid,
            "pending-resume" | "search" | "branches" | "config" | "settings"
        )
    {
        return None;
    }
    let conv_id = percent_decode_segment(raw_cid)?;
    match (method, parts.as_slice()) {
        (&Method::GET | &Method::HEAD, [_, "debug-messages"]) => {
            Some(ConvExtRoute::DebugMessages(conv_id))
        }
        (&Method::POST, [_, "generate-title"]) => Some(ConvExtRoute::GenerateTitle(conv_id)),
        (&Method::POST, [_, "turns"]) => Some(ConvExtRoute::TurnCreate(conv_id)),
        (&Method::POST, [_, "turns", raw_tid, "attempts"]) if !raw_tid.is_empty() => {
            Some(ConvExtRoute::AttemptCreate {
                conv_id,
                turn_id: percent_decode_segment(raw_tid)?,
            })
        }
        (&Method::POST, [_, "turns", raw_tid, "file-changes", operation @ ("undo" | "redo")])
            if !raw_tid.is_empty() =>
        {
            Some(ConvExtRoute::FileChanges {
                conv_id,
                turn_id: percent_decode_segment(raw_tid)?,
                operation: if *operation == "undo" { "undo" } else { "redo" },
            })
        }
        (&Method::POST, [_, "turns", raw_tid, "plan", "execute"]) if !raw_tid.is_empty() => {
            Some(ConvExtRoute::PlanExecute {
                conv_id,
                turn_id: percent_decode_segment(raw_tid)?,
            })
        }
        _ => None,
    }
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    !matches!(method, &Method::GET | &Method::HEAD) && match_route(method, path).is_some()
}

fn require_scope_opt(
    method: &Method,
    path: &str,
    principal: Option<&AuthContext>,
    scope: &str,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !principal.is_some_and(|p| p.has_scope(scope)) {
        return Err(v4_forbidden(
            method,
            &format!("Missing required scope: {scope}"),
            path,
            request_id,
        ));
    }
    Ok(owner)
}

async fn load_conversation_meta(
    routes: &NativeRoutes,
    owner: i64,
    conv_id: &str,
    include_messages: bool,
) -> Result<Option<Map<String, Value>>, crate::routes::RouteStorageError> {
    let mut payload = Map::new();
    payload.insert("conv_id".to_owned(), Value::String(conv_id.to_owned()));
    payload.insert("user_id".to_owned(), Value::from(owner));
    payload.insert("derive_messages".to_owned(), Value::Bool(include_messages));
    match routes.query("conversation.get", payload).await? {
        Value::Object(obj) => Ok(Some(obj)),
        _ => Ok(None),
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
    request_started_at_ms: i64,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes,
        method,
        path,
        query,
        headers,
        body,
        principal,
        request_id,
        request_started_at_ms,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
    request_started_at_ms: i64,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    match route {
        ConvExtRoute::PendingResumeGet => {
            let owner =
                match require_scope_opt(method, path, principal, "conversations", request_id) {
                    Ok(o) => o,
                    Err(r) => return Some(r),
                };
            let hint_path = routes.data_dir().join("pending_resume.json");
            let record = crate::spawn_blocking(move || {
                read_regular_nofollow_to_string_bounded(
                    &hint_path,
                    crate::MAX_NATIVE_JSON_BODY_BYTES,
                )
            })
            .await
            .ok()
            .and_then(Result::ok)
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
            .and_then(|v| v.as_object().cloned());
            let Some(rec) = record else {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "conversations": [] }),
                    request_id,
                ));
            };
            let pending_ids: Vec<String> = rec
                .get("conversationIds")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .take(PENDING_RESUME_MAX_ITEMS)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if pending_ids.is_empty() {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "conversations": [] }),
                    request_id,
                ));
            }
            let mut q = Map::new();
            q.insert("user_id".to_owned(), Value::from(owner));
            q.insert(
                "ids".to_owned(),
                Value::Array(pending_ids.iter().cloned().map(Value::String).collect()),
            );
            q.insert("limit".to_owned(), Value::from(pending_ids.len() as i64));
            q.insert("include_messages".to_owned(), Value::Bool(false));
            let rows = match routes.query("conversation.list", q).await {
                Ok(Value::Array(a)) => a,
                Ok(Value::Object(obj)) => obj
                    .get("conversations")
                    .or_else(|| obj.get("items"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
                Ok(_) => Vec::new(),
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            };
            let mut by_id: HashMap<String, Value> = HashMap::new();
            for row in rows {
                let meta = row
                    .get("metadata")
                    .and_then(Value::as_object)
                    .or_else(|| row.as_object());
                if let Some(m) = meta {
                    if let Some(cid) = m.get("id").and_then(Value::as_str) {
                        by_id.insert(
                            cid.to_owned(),
                            json!({
                                "id": cid,
                                "title": m.get("title").and_then(Value::as_str).unwrap_or(""),
                                "updatedAt": m.get("updated_at").or_else(|| m.get("updatedAt")).cloned().unwrap_or(Value::Null),
                            }),
                        );
                    }
                }
            }
            let items: Vec<Value> = pending_ids
                .iter()
                .filter_map(|cid| by_id.get(cid).cloned())
                .collect();
            if items.is_empty() {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({ "conversations": [] }),
                    request_id,
                ));
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "reason": rec.get("interruptedReason").and_then(Value::as_str).unwrap_or("server_restart"),
                    "recordedAt": rec.get("recordedAt").cloned().unwrap_or(Value::Null),
                    "conversations": items,
                }),
                request_id,
            ))
        }
        ConvExtRoute::PendingResumeDismiss => {
            if let Err(r) = require_scope_opt(method, path, principal, "conversations", request_id)
            {
                return Some(r);
            }
            let parsed =
                match parse_json_body(body, headers, false, false, Some(&["conversationIds"])) {
                    Ok(m) => m,
                    Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
                };
            let drop_ids: Option<HashSet<String>> = match parsed.get("conversationIds") {
                None | Some(Value::Null) => None,
                Some(Value::Array(arr)) => {
                    if arr.len() > 200 || !arr.iter().all(Value::is_string) {
                        return Some(v4_bad_request(
                            method,
                            "conversationIds must be a list of up to 200 strings",
                            path,
                            request_id,
                        ));
                    }
                    let set: HashSet<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    (!set.is_empty()).then_some(set)
                }
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "conversationIds must be an array",
                        path,
                        request_id,
                    ));
                }
            };
            let hint_path = routes.data_dir().join("pending_resume.json");
            let res = crate::spawn_blocking(move || -> Result<(), String> {
                if !hint_path.is_file() {
                    return Ok(());
                }
                let Some(set) = drop_ids else {
                    let _ = std::fs::remove_file(&hint_path);
                    return Ok(());
                };
                let upd = update_json_file_atomic(&hint_path, json!({}), false, |cur| {
                    let mut obj = cur.as_object().cloned().unwrap_or_default();
                    let remaining: Vec<Value> = obj
                        .get("conversationIds")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter(|v| {
                                    v.as_str().map(str::trim).is_some_and(|s| !set.contains(s))
                                })
                                .cloned()
                                .collect()
                        })
                        .unwrap_or_default();
                    obj.insert(
                        "conversationIds".to_owned(),
                        Value::Array(remaining.clone()),
                    );
                    Ok::<_, ()>((Some(Value::Object(obj)), remaining.is_empty()))
                });
                match upd {
                    Ok(true) => {
                        let _ = std::fs::remove_file(&hint_path);
                        Ok(())
                    }
                    Ok(false) => Ok(()),
                    Err(JsonFileError::Io(e)) => Err(e.to_string()),
                    Err(_) => Err("failed to update pending_resume.json".to_owned()),
                }
            })
            .await;
            match res {
                Ok(Ok(())) => Some(v4_json_response(
                    method,
                    StatusCode::OK,
                    &json!({ "dismissed": true }),
                    request_id,
                )),
                _ => Some(v4_internal_error(
                    method,
                    "internal_error",
                    path,
                    request_id,
                )),
            }
        }
        ConvExtRoute::DebugMessages(conv_id) => {
            let owner =
                match require_scope_opt(method, path, principal, "conversations", request_id) {
                    Ok(o) => o,
                    Err(r) => return Some(r),
                };
            let mut doc = match super::conversations::get_document(routes, &conv_id, owner, 0, None)
                .await
            {
                Ok(Some(d)) => d,
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Conversation not found",
                        path,
                        request_id,
                    ));
                }
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            };
            let Some(Value::Array(messages)) = doc.remove("messages") else {
                return Some(v4_internal_error(
                    method,
                    "Conversation messages are malformed",
                    path,
                    request_id,
                ));
            };
            let system_prompt = super::query_param(query, "systemPrompt").unwrap_or_default();
            let snapshot = crate::spawn_blocking(move || {
                debug_messages::reconstruct(&messages, owner, &system_prompt)
            })
            .await;
            Some(match snapshot {
                Ok(value) => v4_conditional_read_response(method, headers, &value, request_id),
                Err(_) => v4_internal_error(method, "Diagnostic snapshot failed", path, request_id),
            })
        }
        ConvExtRoute::GenerateTitle(conv_id) => {
            let owner =
                match require_scope_opt(method, path, principal, "conversations", request_id) {
                    Ok(o) => o,
                    Err(r) => return Some(r),
                };
            if let Err(detail) = parse_json_body(body, headers, false, false, Some(&["lang"])) {
                return Some(v4_bad_request(method, &detail, path, request_id));
            }
            match super::conversations::get_document(routes, &conv_id, owner, 0, None).await {
                Ok(None) => Some(v4_not_found(
                    method,
                    "Conversation not found",
                    path,
                    request_id,
                )),
                Ok(Some(mut document)) => {
                    let Some(Value::Array(messages)) = document.remove("messages") else {
                        return Some(v4_internal_error(
                            method,
                            "Conversation messages are malformed",
                            path,
                            request_id,
                        ));
                    };
                    if messages.is_empty() {
                        return Some(v4_bad_request(
                            method,
                            "Conversation has no messages",
                            path,
                            request_id,
                        ));
                    }
                    let title =
                        tofu_turn_lifecycle::search_title::fallback_title(&Value::Array(messages));
                    Some(
                        super::conversations::persist_title(
                            routes, owner, &conv_id, method, path, headers, title, request_id,
                        )
                        .await,
                    )
                }
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ConvExtRoute::TurnCreate(conv_id) => {
            let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(principal) = principal else {
                return Some(v4_unauthorized(method, path, request_id));
            };
            Some(
                turn_submit::submit(
                    routes,
                    method,
                    path,
                    request_id,
                    principal,
                    owner,
                    &conv_id,
                    parsed,
                    request_started_at_ms,
                )
                .await,
            )
        }
        ConvExtRoute::AttemptCreate { conv_id, turn_id } => {
            let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if parsed.get("operation").and_then(Value::as_str) == Some("answer_guidance")
                && parsed.get("guidanceId").is_some_and(|id| !id.is_null())
            {
                let Some(principal) = principal else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                return Some(
                    live_guidance::answer(
                        routes, method, path, request_id, principal, owner, &conv_id, &turn_id,
                        parsed,
                    )
                    .await,
                );
            }
            if matches!(
                parsed.get("operation").and_then(Value::as_str),
                Some("regenerate" | "continue" | "checkpoint_resume" | "answer_guidance")
            ) {
                let Some(principal) = principal else {
                    return Some(v4_unauthorized(method, path, request_id));
                };
                return Some(
                    turn_attempt::submit(
                        routes,
                        method,
                        path,
                        request_id,
                        principal,
                        owner,
                        &conv_id,
                        &turn_id,
                        parsed,
                        request_started_at_ms,
                    )
                    .await,
                );
            }
            let has_cmd = parsed
                .get("commandId")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let has_op = parsed
                .get("operation")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let has_rev = parsed
                .get("expectedProjectionRevision")
                .and_then(crate::routes::is_strict_int)
                .is_some_and(|v| v >= 0);
            if !has_cmd || !has_op || !has_rev {
                return Some(v4_bad_request(
                    method,
                    "CreateAttemptRequest contract violation: $.commandId, $.operation, $.expectedProjectionRevision required",
                    path,
                    request_id,
                ));
            }
            match load_conversation_meta(routes, owner, &conv_id, false).await {
                Ok(None) => {
                    return Some(v4_not_found(
                        method,
                        "Conversation not found",
                        path,
                        request_id,
                    ));
                }
                Ok(Some(_)) => {}
                Err(err) => return Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
            let mut turn_q = Map::new();
            turn_q.insert("conversation_id".to_owned(), Value::String(conv_id));
            turn_q.insert("turn_id".to_owned(), Value::String(turn_id));
            turn_q.insert("user_id".to_owned(), Value::from(owner));
            match routes.query("turn.get", turn_q).await {
                Ok(Value::Null) => Some(v4_not_found(method, "Turn not found", path, request_id)),
                Ok(_) => Some(execution_owned_mutation(method, path, request_id)),
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ConvExtRoute::PlanExecute { conv_id, turn_id } => Some(
            plan_execute::execute(
                routes,
                method,
                path,
                headers,
                body,
                principal,
                request_id,
                request_started_at_ms,
                &conv_id,
                &turn_id,
            )
            .await,
        ),
        ConvExtRoute::FileChanges {
            conv_id,
            turn_id,
            operation,
        } => Some(
            file_changes::mutate_or_replay(
                routes, method, path, headers, body, principal, request_id, &conv_id, &turn_id,
                operation,
            )
            .await,
        ),
        ConvExtRoute::AttemptAbort(attempt_id) => {
            let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if !parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Abort request does not accept fields",
                    path,
                    request_id,
                ));
            }
            Some(
                abort_attempt(
                    routes,
                    owner,
                    &attempt_id,
                    method,
                    path,
                    request_id,
                    AttemptAbortView::Attempt,
                )
                .await,
            )
        }
        ConvExtRoute::ChatAbortConv(conv_id) => {
            let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
                Ok(owner) => owner,
                Err(response) => return Some(response),
            };
            Some(stop::abort_before(routes, owner, &conv_id, method, path, request_id).await)
        }
    }
}

fn execution_owned_mutation(method: &Method, path: &str, request_id: &str) -> Response<BoxBody> {
    v4_problem_with_code(
        method,
        StatusCode::CONFLICT,
        "execution_operation_unsupported",
        "This Turn command needs the resident execution host",
        path,
        request_id,
    )
}

pub(super) async fn abort_attempt(
    routes: &NativeRoutes,
    owner: i64,
    attempt_id: &str,
    method: &Method,
    path: &str,
    request_id: &str,
    view: AttemptAbortView<'_>,
) -> Response<BoxBody> {
    let query = match json!({
        "attempt_id": attempt_id, "user_id": owner, "include_execution_config": false
    }) {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    let expected_task = |attempt: &Value| match view {
        AttemptAbortView::Attempt => true,
        AttemptAbortView::Task(task_id) => {
            attempt["attemptId"] == attempt_id && attempt["taskId"] == task_id
        }
    };
    let success = |body: Value, accepted: bool, already_terminal: bool| match view {
        AttemptAbortView::Attempt => raw_v3_ok(method, &body),
        AttemptAbortView::Task(task_id) => v4_json_response(
            method,
            StatusCode::OK,
            &json!({"aborted":accepted,"taskId":task_id,"alreadyCancelled":already_terminal}),
            request_id,
        ),
    };
    let not_found = || {
        if matches!(view, AttemptAbortView::Task(_)) {
            return v4_not_found(method, "Task not found", path, request_id);
        }
        crate::routes::json_bytes_response(
            method,
            StatusCode::NOT_FOUND,
            serde_json::to_vec(&json!({
                "ok": false, "error": "Attempt not found", "request_id": request_id,
            }))
            .expect("Attempt error is serializable"),
            Some("no-store"),
            &[],
        )
    };
    let conflict = || {
        v4_problem_with_code(
            method,
            StatusCode::CONFLICT,
            "attempt_abort_unconfirmed",
            "The execution owner could not confirm this Attempt was stopped.",
            path,
            request_id,
        )
    };
    let terminal_response = |attempt: &Value| {
        let status = attempt["status"].as_str()?;
        matches!(
            status,
            "completed" | "interrupted" | "truncated" | "failed" | "superseded"
        )
        .then(|| {
            success(
                json!({"attemptId": attempt_id, "status": status, "alreadyTerminal": true}),
                false,
                true,
            )
        })
    };
    let latest_terminal = || async {
        match routes.query("turn.attempt.get", query.clone()).await {
            Ok(latest) if expected_task(&latest) => {
                terminal_response(&latest).unwrap_or_else(conflict)
            }
            Ok(_) => not_found(),
            Err(error) => v4_storage_problem(method, &error, path, request_id, false),
        }
    };

    let attempt = match routes.query("turn.attempt.get", query.clone()).await {
        Ok(Value::Null) => return not_found(),
        Ok(value) => value,
        Err(error) if error.code == "database_not_found" => return not_found(),
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };
    if !expected_task(&attempt) {
        return not_found();
    }
    if let Some(response) = terminal_response(&attempt) {
        return response;
    }
    let Some(conversation_id) = attempt["conversationId"]
        .as_str()
        .filter(|id| !id.is_empty())
    else {
        return conflict();
    };
    if let Some(queue_id) = attempt["queueBinding"]["queueId"]
        .as_str()
        .filter(|id| !id.is_empty())
    {
        let payload = Map::from_iter([
            ("conversation_id".into(), json!(conversation_id)),
            ("queue_id".into(), json!(queue_id)),
            ("user_id".into(), json!(owner)),
            ("expected_attempt_id".into(), json!(attempt_id)),
        ]);
        let command_id = crate::routes::wire_helpers::bounded_receipt_command_id(
            "turn-queue-cancel",
            owner,
            format!("turn-queue-cancel:{conversation_id}:{queue_id}:{attempt_id}"),
            &[conversation_id, queue_id, attempt_id],
        );
        let result = match routes
            .command("turn.queue.cancel", payload, Some(command_id))
            .await
        {
            Ok(result) => result,
            Err(error) => {
                return native_turn_command_error(method, &error, "turn.queue.cancel", request_id)
            }
        };
        routes.notify_conv_changed(owner, conversation_id, None, false);
        let cancelled = result["cancelled"] == true;
        return success(
            json!({
                "attemptId": attempt_id, "status": "cancelled", "queueId": queue_id,
                "cancelled": cancelled,
                "deletedTurnIds": result["deletedTurnIds"].as_array().cloned().unwrap_or_default(),
            }),
            cancelled,
            false,
        );
    }

    let recover_orphaned_non_worker = |attempt: &Value| {
        let created_before_ms = attempt["createdAt"]
            .as_u64()
            .map(|ts| ts.saturating_add(1))
            .unwrap_or_else(|| u64::try_from(now_millis()).unwrap_or(1));
        let query_clone = query.clone();
        async move {
            let now = now_millis();
            let now_str = now.to_string();
            for batch in 0..16usize {
                let payload = Map::from_iter([
                    ("user_id".into(), json!(owner)),
                    ("max_rows".into(), json!(8)),
                    ("created_before_ms".into(), json!(created_before_ms)),
                    ("exclude_task_ids".into(), json!([])),
                ]);
                let batch_str = batch.to_string();
                let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
                    "attempt-orphan-recover",
                    owner,
                    format!("attempt-orphan-recover:{owner}:{attempt_id}:{now}:{batch}"),
                    &[attempt_id, now_str.as_str(), batch_str.as_str()],
                );
                let Ok(reply) = routes.command("turn.recover", payload, Some(cmd_id)).await else {
                    break;
                };
                let recovered = reply["recovered"].as_u64().unwrap_or(0);
                let remaining = reply["remaining"].as_u64().unwrap_or(0);
                if recovered == 0 || remaining == 0 {
                    break;
                }
            }
            match routes.query("turn.attempt.get", query_clone).await {
                Ok(latest) if expected_task(&latest) => {
                    if let Some(status) = latest["status"].as_str().filter(|status| {
                        matches!(
                            *status,
                            "completed" | "interrupted" | "truncated" | "failed" | "superseded"
                        )
                    }) {
                        routes.notify_conv_changed(owner, conversation_id, None, false);
                        if let Some(port) = routes.dispatch_effects() {
                            let _ = crate::spawn_blocking(move || port.wake_resident(owner)).await;
                        }
                        success(
                            json!({
                                "attemptId": attempt_id,
                                "status": status,
                                "recovered": true,
                            }),
                            true,
                            false,
                        )
                    } else {
                        conflict()
                    }
                }
                Ok(_) => not_found(),
                Err(error) => v4_storage_problem(method, &error, path, request_id, false),
            }
        }
    };

    let task_id = attempt["taskId"].as_str().unwrap_or("");
    if task_id.is_empty() {
        if routes.task_execution().is_some() {
            return recover_orphaned_non_worker(&attempt).await;
        }
        return conflict();
    }
    if task_id == format!("conversation-attempt:{attempt_id}") {
        let now = now_millis();
        let payload = Map::from_iter([
            ("task_id".into(), json!(task_id)),
            ("user_id".into(), json!(owner)),
            ("now_ms".into(), json!(now)),
            ("reason".into(), json!("attempt_stopped_by_user")),
        ]);
        let now_str = now.to_string();
        let command_id = crate::routes::wire_helpers::bounded_receipt_command_id(
            "turn-worker-cancel",
            owner,
            format!("turn-worker-cancel:{owner}:{attempt_id}:{now}"),
            &[attempt_id, now_str.as_str()],
        );
        match routes
            .command("worker_job.request_cancel", payload, Some(command_id))
            .await
        {
            Ok(result) if result["accepted"] == true => {
                // Immediately notify the resident execution host (`tofu-engine serve`
                // or embedded host) so cancellation does not wait for heartbeat poll.
                if let Some(execution) = routes.task_execution().cloned() {
                    let task_id_owned = task_id.to_owned();
                    let _ = crate::spawn_blocking(move || {
                        let _ = execution.abort_task(owner, &task_id_owned);
                    })
                    .await;
                }
            }
            Ok(result) if result["alreadyTerminal"] == true => {
                return latest_terminal().await;
            }
            Ok(_) => return conflict(),
            Err(error) => {
                return native_turn_command_error(
                    method,
                    &error,
                    "worker_job.request_cancel",
                    request_id,
                )
            }
        }
    } else if let Some(execution) = routes.task_execution().cloned() {
        let task_id_owned = task_id.to_owned();
        let abort_res =
            crate::spawn_blocking(move || execution.abort_task(owner, &task_id_owned)).await;
        match abort_res {
            Ok(Ok(_)) => {}
            Ok(Err(error)) if error.status == StatusCode::NOT_FOUND => {
                // Check if the attempt already settled; otherwise recover the
                // confirmed-orphaned non-worker attempt so legacy/pre-restart
                // pending turns cannot permanently brick the conversation.
                match routes.query("turn.attempt.get", query.clone()).await {
                    Ok(latest) if expected_task(&latest) => {
                        if let Some(resp) = terminal_response(&latest) {
                            return resp;
                        }
                        return recover_orphaned_non_worker(&latest).await;
                    }
                    Ok(_) => return not_found(),
                    Err(error) => {
                        return v4_storage_problem(method, &error, path, request_id, false)
                    }
                }
            }
            Ok(Err(error)) => {
                return v4_problem(
                    method,
                    error.status,
                    &error.code,
                    &error.title,
                    &error.detail,
                    path,
                    request_id,
                );
            }
            Err(_) => return conflict(),
        }
    } else {
        return conflict();
    }
    routes.notify_conv_changed(owner, conversation_id, None, false);
    success(
        json!({"attemptId": attempt_id, "status": "abort_signaled"}),
        true,
        false,
    )
}

impl NativeRoutes {
    /// Recover orphaned non-worker attempts (e.g. legacy `sched-wake:*` or
    /// pre-restart in-process turns) for every active owner before serving
    /// traffic. `turn.recover` inside TofuDB skips `conversation-attempt:*`
    /// jobs owned by the durable worker queue, so live engine executions are
    /// never disturbed.
    pub async fn recover_orphaned_turns_on_boot(
        &self,
        storage_owner_id: Option<u64>,
    ) -> Vec<(i64, Result<usize, crate::routes::RouteStorageError>)> {
        let boot_ms = u64::try_from(now_millis()).unwrap_or(0);
        if boot_ms == 0 {
            return Vec::new();
        }
        let mut owners: Vec<i64> = Vec::new();
        if let Some(owner) = storage_owner_id.and_then(|id| i64::try_from(id).ok()) {
            if owner > 0 {
                owners.push(owner);
            }
        }
        let mut list_payload = Map::new();
        list_payload.insert("limit".to_owned(), json!(500));
        list_payload.insert("offset".to_owned(), json!(0));
        list_payload.insert("status".to_owned(), json!("active"));
        if let Ok(Value::Array(rows)) = self.query("tenant.user.list", list_payload).await {
            for row in rows {
                if let Some(uid) = row
                    .get("id")
                    .or_else(|| row.get("user_id"))
                    .and_then(Value::as_i64)
                    .filter(|&id| id > 0)
                {
                    if !owners.contains(&uid) {
                        owners.push(uid);
                    }
                }
            }
        }

        let recoveries = owners.into_iter().map(|owner| async move {
            let mut total_recovered = 0usize;
            let mut err_out: Option<crate::routes::RouteStorageError> = None;
            let boot_ms_str = boot_ms.to_string();
            for batch in 0..128usize {
                let payload = Map::from_iter([
                    ("user_id".into(), json!(owner)),
                    ("max_rows".into(), json!(8)),
                    ("created_before_ms".into(), json!(boot_ms)),
                    ("exclude_task_ids".into(), json!([])),
                ]);
                let batch_str = batch.to_string();
                let cmd_id = crate::routes::wire_helpers::bounded_receipt_command_id(
                    "server-boot-turn-recover",
                    owner,
                    format!("server-boot-turn-recover:{owner}:{boot_ms}:{batch}"),
                    &[boot_ms_str.as_str(), batch_str.as_str()],
                );
                match self.command("turn.recover", payload, Some(cmd_id)).await {
                    Ok(reply) => {
                        let recovered = reply["recovered"].as_u64().unwrap_or(0) as usize;
                        let remaining = reply["remaining"].as_u64().unwrap_or(0);
                        total_recovered = total_recovered.saturating_add(recovered);
                        if recovered == 0 || remaining == 0 {
                            break;
                        }
                    }
                    Err(error) => {
                        err_out = Some(error);
                        break;
                    }
                }
            }
            match err_out {
                Some(error) => (owner, Err(error)),
                None => (owner, Ok(total_recovered)),
            }
        });
        futures_util::future::join_all(recoveries).await
    }
}

/// Admit a bound channel owner's command-chat message as a human Turn.
///
#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use bytes::Bytes;
    use http_body_util::BodyExt;
    use std::sync::{Arc, Mutex};

    struct StopStore {
        attempt: Value,
        reply: Value,
        writes: Mutex<Vec<(String, Map<String, Value>)>>,
    }

    impl ApiStoragePort for StopStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            assert_eq!(operation, "turn.attempt.get");
            assert_eq!(payload["attempt_id"], "att");
            Ok(if payload["user_id"] == 7 {
                self.attempt.clone()
            } else {
                Value::Null
            })
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            assert!(command_id.is_some());
            assert_eq!(payload["user_id"], 7);
            self.writes
                .lock()
                .unwrap()
                .push((operation.to_owned(), payload.clone()));
            Ok(self.reply.clone())
        }
    }

    async fn request_stop(
        routes: &NativeRoutes,
        owner: i64,
        scope: &str,
        body: &'static [u8],
    ) -> (StatusCode, Value) {
        let principal = AuthContext {
            key_id: "test".to_owned(),
            name: "test".to_owned(),
            scopes: [scope.to_owned()].into_iter().collect(),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner),
            account_user_id: owner.to_string(),
            tenant_id: Some("default".to_owned()),
        };
        let headers = [(
            http::header::CONTENT_TYPE,
            "application/json".parse().unwrap(),
        )]
        .into_iter()
        .collect();
        let response = routes
            .handle_with_peer(
                &Method::POST,
                "/api/v4/attempts/att/abort",
                None,
                &headers,
                Bytes::from_static(body),
                None,
                Some(&principal),
                "test",
            )
            .await
            .expect("Attempt Stop is handled by the native router");
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn attempt_stop_writes_owned_durable_worker_cancellation() {
        let store = Arc::new(StopStore {
            attempt: json!({"status": "running", "conversationId": "conv", "taskId": "conversation-attempt:att"}),
            reply: json!({"accepted": true}),
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let (status, body) = request_stop(&routes, 8, "chat", b"").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(body["ok"], false);
        assert_eq!(
            request_stop(&routes, 7, "agents:run", b"").await.0,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            request_stop(&routes, 7, "chat", br#"{"taskId":"other"}"#)
                .await
                .0,
            StatusCode::BAD_REQUEST
        );
        assert!(store.writes.lock().unwrap().is_empty());

        for _ in 0..2 {
            assert_eq!(
                request_stop(&routes, 7, "chat", b"{}").await,
                (
                    StatusCode::OK,
                    json!({"ok": true, "attemptId": "att", "status": "abort_signaled"})
                )
            );
        }
        let writes = store.writes.lock().unwrap();
        assert_eq!(writes.len(), 2);
        for (operation, payload) in writes.iter() {
            assert_eq!(operation, "worker_job.request_cancel");
            assert_eq!(payload["task_id"], "conversation-attempt:att");
            assert_eq!(payload["reason"], "attempt_stopped_by_user");
            assert!(payload["now_ms"].as_u64().unwrap() > 0);
        }
    }

    #[tokio::test]
    async fn attempt_stop_reports_terminal_and_queue_outcomes() {
        let terminal = Arc::new(StopStore {
            attempt: json!({"status": "completed", "conversationId": "conv"}),
            reply: Value::Null,
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(terminal.clone());
        assert_eq!(
            request_stop(&routes, 7, "chat", b"").await,
            (
                StatusCode::OK,
                json!({"ok": true, "attemptId": "att", "status": "completed", "alreadyTerminal": true})
            )
        );
        assert!(terminal.writes.lock().unwrap().is_empty());

        let queued = Arc::new(StopStore {
            attempt: json!({"status": "pending", "conversationId": "conv", "queueBinding": {"queueId": "q"}}),
            reply: json!({"cancelled": true, "deletedTurnIds": ["in", "out"]}),
            writes: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(queued.clone());
        assert_eq!(
            request_stop(&routes, 7, "chat", b"").await,
            (
                StatusCode::OK,
                json!({"ok": true, "attemptId": "att", "status": "cancelled",
                "cancelled": true, "queueId": "q", "deletedTurnIds": ["in","out"]})
            )
        );
        let writes = queued.writes.lock().unwrap();
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, "turn.queue.cancel");
        assert_eq!(writes[0].1["queue_id"], "q");
    }

    struct RecordingAbortExec {
        aborted: Mutex<Vec<(i64, String)>>,
    }

    impl crate::routes::execution::TaskExecutionPort for RecordingAbortExec {
        fn start_task(
            &self,
            _owner: i64,
            _body: &Value,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            unreachable!()
        }

        fn abort_task(
            &self,
            owner: i64,
            task_id: &str,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            self.aborted
                .lock()
                .unwrap()
                .push((owner, task_id.to_owned()));
            Ok(json!({"aborted": true, "taskId": task_id}))
        }

        fn remove_task(
            &self,
            _owner: i64,
            _task_id: &str,
        ) -> Result<Value, crate::routes::execution::TaskExecutionFailure> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn attempt_stop_cancels_durable_job_and_forwards_immediate_abort_to_execution_port() {
        let store = Arc::new(StopStore {
            attempt: json!({"status": "running", "conversationId": "conv", "taskId": "conversation-attempt:att"}),
            reply: json!({"accepted": true}),
            writes: Mutex::default(),
        });
        let exec = Arc::new(RecordingAbortExec {
            aborted: Mutex::default(),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_task_execution(exec.clone());
        let (status, body) = request_stop(&routes, 7, "chat", b"{}").await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(store.writes.lock().unwrap().len(), 1);
        assert_eq!(
            *exec.aborted.lock().unwrap(),
            vec![(7, "conversation-attempt:att".to_owned())]
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn recover_orphaned_turns_on_boot_runs_owners_concurrently_in_order() {
        use std::sync::Condvar;
        use std::time::Duration;

        struct ConcurrentRecoverStore {
            state: Mutex<(usize, bool)>,
            ready: Condvar,
        }

        impl ApiStoragePort for ConcurrentRecoverStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(operation, "tenant.user.list");
                Ok(json!([{"id": 10}, {"id": 20}, {"id": 30}]))
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                assert_eq!(operation, "turn.recover");
                assert!(command_id.is_some());
                let uid = payload["user_id"].as_i64().unwrap();
                {
                    let mut guard = self.state.lock().unwrap();
                    guard.0 += 1;
                    if guard.0 >= 2 {
                        guard.1 = true;
                        self.ready.notify_all();
                    } else {
                        let (g, _) = self
                            .ready
                            .wait_timeout_while(guard, Duration::from_secs(5), |s| !s.1)
                            .unwrap();
                        guard = g;
                    }
                    guard.0 = guard.0.saturating_sub(1);
                }
                Ok(json!({"recovered": uid / 10, "remaining": 0}))
            }
        }

        let store = Arc::new(ConcurrentRecoverStore {
            state: Mutex::new((0, false)),
            ready: Condvar::new(),
        });
        let routes = NativeRoutes::with_store(store.clone());
        let results = routes.recover_orphaned_turns_on_boot(Some(10)).await;
        assert!(
            store.state.lock().unwrap().1,
            "boot recovery must overlap independent owner turn.recover calls"
        );
        let summary: Vec<(i64, usize)> = results
            .into_iter()
            .map(|(owner, res)| (owner, res.unwrap()))
            .collect();
        assert_eq!(summary, vec![(10, 1), (20, 2), (30, 3)]);
    }

    #[tokio::test]
    async fn abort_attempt_and_boot_recovery_bound_command_ids() {
        use crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;

        struct CaptureStore {
            attempt: Value,
            commands: Mutex<Vec<(String, String)>>,
        }

        impl ApiStoragePort for CaptureStore {
            fn query(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "turn.attempt.get" => Ok(self.attempt.clone()),
                    "tenant.user.list" => Ok(json!([])),
                    other => panic!("unexpected query {other}"),
                }
            }

            fn command(
                &self,
                operation: &str,
                _payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                self.commands.lock().unwrap().push((
                    operation.to_owned(),
                    command_id.expect("command_id present").to_owned(),
                ));
                Ok(match operation {
                    "turn.queue.cancel" => json!({"cancelled": true, "deletedTurnIds": []}),
                    "worker_job.request_cancel" => json!({"accepted": true}),
                    "turn.recover" => json!({"recovered": 0, "remaining": 0}),
                    other => panic!("unexpected command {other}"),
                })
            }
        }

        let long_id = "a".repeat(220);
        let ctrl_id = "att\r\n1";
        let cases = [
            (
                "turn-queue-cancel:7:",
                long_id.as_str(),
                json!({"status": "pending", "conversationId": long_id, "queueBinding": {"queueId": "q-1"}}),
            ),
            (
                "turn-queue-cancel:7:",
                ctrl_id,
                json!({"status": "pending", "conversationId": "conv", "queueBinding": {"queueId": ctrl_id}}),
            ),
            (
                "turn-worker-cancel:7:",
                long_id.as_str(),
                json!({"status": "running", "conversationId": "conv", "taskId": format!("conversation-attempt:{long_id}")}),
            ),
            (
                "turn-worker-cancel:7:",
                ctrl_id,
                json!({"status": "running", "conversationId": "conv", "taskId": format!("conversation-attempt:{ctrl_id}")}),
            ),
            (
                "attempt-orphan-recover:7:",
                long_id.as_str(),
                json!({"status": "running", "conversationId": "conv", "taskId": ""}),
            ),
            (
                "attempt-orphan-recover:7:",
                ctrl_id,
                json!({"status": "running", "conversationId": "conv", "taskId": ""}),
            ),
        ];

        for (prefix, attempt_id, attempt) in cases {
            let store = Arc::new(CaptureStore {
                attempt,
                commands: Mutex::default(),
            });
            let exec = Arc::new(RecordingAbortExec {
                aborted: Mutex::default(),
            });
            let routes = NativeRoutes::with_store(store.clone()).with_task_execution(exec);
            let _ = abort_attempt(
                &routes,
                7,
                attempt_id,
                &Method::POST,
                "/api/v4/attempts/x/abort",
                "req",
                AttemptAbortView::Attempt,
            )
            .await;
            let cmds = store.commands.lock().unwrap();
            assert_eq!(cmds.len(), 1, "{prefix}");
            let cmd = &cmds[0].1;
            assert!(cmd.len() <= MAX_RECEIPT_COMMAND_ID_BYTES, "{cmd:?}");
            assert!(!cmd.bytes().any(|b| b.is_ascii_control()), "{cmd:?}");
            let rest = cmd
                .strip_prefix(prefix)
                .unwrap_or_else(|| panic!("expected {prefix}, got {cmd:?}"));
            assert_eq!(rest.len(), 64, "expected 64-hex digest, got {cmd:?}");
        }

        let boot_store = Arc::new(CaptureStore {
            attempt: Value::Null,
            commands: Mutex::default(),
        });
        let boot_routes = NativeRoutes::with_store(boot_store.clone());
        let _ = boot_routes.recover_orphaned_turns_on_boot(Some(7)).await;
        let cmds = boot_store.commands.lock().unwrap();
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].1.len() <= MAX_RECEIPT_COMMAND_ID_BYTES);
        assert!(!cmds[0].1.bytes().any(|b| b.is_ascii_control()));
        assert!(cmds[0].1.starts_with("server-boot-turn-recover:7:"));
    }

    #[tokio::test]
    async fn pending_resume_get_rejects_symlink_fifo_and_oversize() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingStore {
            list_calls: AtomicUsize,
        }
        impl ApiStoragePort for CountingStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "conversation.list" {
                    assert_eq!(payload["user_id"], 7);
                    self.list_calls.fetch_add(1, Ordering::SeqCst);
                }
                Ok(json!([]))
            }
            fn command(
                &self,
                _op: &str,
                _payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                Ok(Value::Null)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        std::fs::create_dir_all(&data_dir).unwrap();
        let store = Arc::new(CountingStore {
            list_calls: AtomicUsize::new(0),
        });
        let routes = NativeRoutes::with_store(store.clone()).with_data_dir(&data_dir);
        let principal = crate::auth::open_mode_admin_context(7, None).unwrap();
        let hint = data_dir.join("pending_resume.json");

        let call = || async {
            let resp = handle(
                &routes,
                &Method::GET,
                "/api/v4/conversations/pending-resume",
                None,
                &HeaderMap::new(),
                b"",
                Some(&principal),
                "req-pr",
                1_700_000_000_000,
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
        };

        // Missing -> no list call.
        call().await;
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 0);

        // Valid -> triggers owner-scoped conversation.list.
        std::fs::write(&hint, r#"{"conversationIds":["c1"]}"#).unwrap();
        call().await;
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);

        // Oversized -> ignored (no new list call).
        let prefix = r#"{"conversationIds":["c1"],"pad":""#;
        let suffix = r#""}"#;
        std::fs::write(
            &hint,
            format!(
                "{prefix}{}{suffix}",
                "a".repeat(crate::MAX_NATIVE_JSON_BODY_BYTES + 1 - prefix.len() - suffix.len())
            ),
        )
        .unwrap();
        call().await;
        assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);

        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside_hint.json");
            std::fs::write(&outside, r#"{"conversationIds":["c1"]}"#).unwrap();
            std::fs::remove_file(&hint).unwrap();
            std::os::unix::fs::symlink(&outside, &hint).unwrap();
            call().await;
            assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);

            std::fs::remove_file(&hint).unwrap();
            crate::test_fs_helpers::make_fifo(&hint);
            crate::test_fs_helpers::run_async_no_fifo_block(
                &hint,
                false,
                "pending_resume FIFO",
                call(),
            )
            .await;
            assert_eq!(store.list_calls.load(Ordering::SeqCst), 1);
        }
    }
}
