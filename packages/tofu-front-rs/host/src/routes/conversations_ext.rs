//! Native Rust handlers for remaining conversation & turn-command endpoints
//! (mirrors `routes/conversations.py`, `routes/conversation_sync_v3.py`, and
//! `routes/chat_poll_abort.py`):
//! - `GET` / `HEAD` `/api/v4/conversations/pending-resume`
//! - `POST` `/api/v4/conversations/pending-resume/dismiss`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/debug-messages`
//! - `GET` / `HEAD` `/api/v4/conversations/{conv_id}/export` (`format=text` + validation)
//! - `POST` `/api/v4/conversations/{conv_id}/generate-title`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/attempts`
//! - `POST` `/api/v4/attempts/{attempt_id}/abort`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/file-changes/undo`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/file-changes/redo`
//! - `POST` `/api/v4/conversations/{conversation_id}/turns/{turn_id}/plan/execute`
//! - `POST` `/api/v4/chat/abort-conv/{conv_id}`

use crate::auth::AuthContext;
use crate::routes::{
    now_seconds, parse_json_body, percent_decode_segment, query_param, require_owner_id,
    update_json_file_atomic, v4_bad_request, v4_conditional_read_response, v4_forbidden,
    v4_internal_error, v4_json_response, v4_not_found, v4_storage_problem, v4_unauthorized,
    JsonFileError, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};

const PENDING_RESUME_MAX_ITEMS: usize = 50;

enum ConvExtRoute {
    PendingResumeGet,
    PendingResumeDismiss,
    DebugMessages(String),
    ExportText(String),
    GenerateTitle(String),
    TurnCreate(String),
    AttemptCreate { conv_id: String, turn_id: String },
    AttemptAbort(String),
    FileChangesUndo { conv_id: String, turn_id: String },
    FileChangesRedo { conv_id: String, turn_id: String },
    PlanExecute { conv_id: String, turn_id: String },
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
        (&Method::GET | &Method::HEAD, [_, "export"]) => Some(ConvExtRoute::ExportText(conv_id)),
        (&Method::POST, [_, "generate-title"]) => Some(ConvExtRoute::GenerateTitle(conv_id)),
        (&Method::POST, [_, "turns"]) => Some(ConvExtRoute::TurnCreate(conv_id)),
        (&Method::POST, [_, "turns", raw_tid, "attempts"]) if !raw_tid.is_empty() => {
            Some(ConvExtRoute::AttemptCreate {
                conv_id,
                turn_id: percent_decode_segment(raw_tid)?,
            })
        }
        (&Method::POST, [_, "turns", raw_tid, "file-changes", "undo"]) if !raw_tid.is_empty() => {
            Some(ConvExtRoute::FileChangesUndo {
                conv_id,
                turn_id: percent_decode_segment(raw_tid)?,
            })
        }
        (&Method::POST, [_, "turns", raw_tid, "file-changes", "redo"]) if !raw_tid.is_empty() => {
            Some(ConvExtRoute::FileChangesRedo {
                conv_id,
                turn_id: percent_decode_segment(raw_tid)?,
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

#[allow(clippy::result_large_err)]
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
    payload.insert("include_messages".to_owned(), Value::Bool(include_messages));
    match routes.query("conversation.get", payload).await? {
        Value::Object(obj) => Ok(Some(obj)),
        _ => Ok(None),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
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
            let record = std::fs::read_to_string(&hint_path)
                .ok()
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
            let res = tokio::task::spawn_blocking(move || -> Result<(), String> {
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
            let doc = match load_conversation_meta(routes, owner, &conv_id, true).await {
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
            let msgs = doc
                .get("messages")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if msgs.is_empty() {
                return Some(v4_conditional_read_response(
                    method,
                    headers,
                    &json!({
                        "messages": [],
                        "count": 0,
                        "approx": true,
                        "contextManifest": {
                            "totalMessages": 0,
                            "includedMessages": 0,
                        },
                    }),
                    request_id,
                ));
            }
            None
        }
        ConvExtRoute::ExportText(conv_id) => {
            let owner =
                match require_scope_opt(method, path, principal, "conversations", request_id) {
                    Ok(o) => o,
                    Err(r) => return Some(r),
                };
            let fmt = query_param(query, "format")
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "text".to_owned());
            if !matches!(fmt.as_str(), "text" | "markdown") {
                return Some(v4_bad_request(
                    method,
                    "format must be one of text, markdown",
                    path,
                    request_id,
                ));
            }
            let doc = match load_conversation_meta(routes, owner, &conv_id, true).await {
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
            if fmt == "markdown" {
                return None;
            }
            let title = doc
                .get("metadata")
                .and_then(Value::as_object)
                .and_then(|m| m.get("title"))
                .and_then(Value::as_str)
                .unwrap_or("Untitled");
            let mut buf = format!("# {title}\n");
            if let Some(msgs) = doc.get("messages").and_then(Value::as_array) {
                for m in msgs {
                    let role = m.get("role").and_then(Value::as_str).unwrap_or("unknown");
                    let content = m.get("content").and_then(Value::as_str).unwrap_or("");
                    if !content.is_empty() {
                        buf.push_str(&format!("\n[{role}]\n{content}\n"));
                    }
                }
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({ "text": buf }),
                request_id,
            ))
        }
        ConvExtRoute::GenerateTitle(conv_id) => {
            let owner =
                match require_scope_opt(method, path, principal, "conversations", request_id) {
                    Ok(o) => o,
                    Err(r) => return Some(r),
                };
            match load_conversation_meta(routes, owner, &conv_id, false).await {
                Ok(None) => Some(v4_not_found(
                    method,
                    "Conversation not found",
                    path,
                    request_id,
                )),
                Ok(Some(_)) => None,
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
            let has_cmd = parsed
                .get("commandId")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            let has_cfg = parsed.get("config").is_some_and(Value::is_object);
            if !has_cmd || !has_cfg {
                return Some(v4_bad_request(
                    method,
                    "CreateTurnRequest contract violation: $.commandId and $.config are required",
                    path,
                    request_id,
                ));
            }
            match load_conversation_meta(routes, owner, &conv_id, false).await {
                Ok(None) => Some(v4_not_found(
                    method,
                    "Conversation not found",
                    path,
                    request_id,
                )),
                Ok(Some(_)) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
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
                Ok(_) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ConvExtRoute::FileChangesUndo { conv_id, turn_id }
        | ConvExtRoute::FileChangesRedo { conv_id, turn_id }
        | ConvExtRoute::PlanExecute { conv_id, turn_id } => {
            let owner = match require_scope_opt(method, path, principal, "chat", request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            if let Err(msg) = parse_json_body(body, headers, false, false, None) {
                return Some(v4_bad_request(method, &msg, path, request_id));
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
                Ok(_) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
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
            let mut q = Map::new();
            q.insert("attempt_id".to_owned(), Value::String(attempt_id));
            q.insert("user_id".to_owned(), Value::from(owner));
            q.insert("include_execution_config".to_owned(), Value::Bool(false));
            match routes.query("turn.attempt.get", q).await {
                Ok(Value::Null) => Some(crate::routes::json_bytes_response(
                    method,
                    StatusCode::NOT_FOUND,
                    serde_json::to_vec(&json!({
                        "ok": false,
                        "error": "Attempt not found",
                        "request_id": request_id,
                    }))
                    .unwrap_or_else(|_| b"{}".to_vec()),
                    Some("no-store"),
                    &[],
                )),
                Err(err) if err.code == "database_not_found" => {
                    Some(crate::routes::json_bytes_response(
                        method,
                        StatusCode::NOT_FOUND,
                        serde_json::to_vec(&json!({
                            "ok": false,
                            "error": "Attempt not found",
                            "request_id": request_id,
                        }))
                        .unwrap_or_else(|_| b"{}".to_vec()),
                        Some("no-store"),
                        &[],
                    ))
                }
                Ok(_) => None,
                Err(err) => Some(v4_storage_problem(method, &err, path, request_id, false)),
            }
        }
        ConvExtRoute::ChatAbortConv(conv_id) => {
            if require_owner_id(principal).is_none() {
                return Some(v4_unauthorized(method, path, request_id));
            }
            if routes.has_execution_activity() {
                return None;
            }
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({
                    "aborted": 0,
                    "convId": conv_id,
                    "timestamp": now_seconds(),
                }),
                request_id,
            ))
        }
    }
}
