//! Native Rust handlers for Translate & Agent Façade endpoints
//! (mirrors `routes/api_v1/translate.py`, `routes/_task_routes.py`, and
//! `routes/api_v1/agents.py`):
//! - `GET` / `HEAD` `/api/v4/translate/poll/{task_id}`
//! - `POST` `/api/v4/translate/poll-batch`
//! - `POST` `/api/v4/translate/abort/{task_id}`
//! - `POST` `/api/v4/translate`
//! - `POST` `/api/v4/translate/start`
//! - `POST` `/api/v4/translate/mt-test`
//! - `GET` / `HEAD` `/api/v4/agents/translate/poll/{task_id}`
//! - `POST` `/api/v4/agents/translate/poll/batch`
//! - `POST` `/api/v4/agents/translate`
//! - `POST` `/api/v4/agents/browser/fetch`
//! - `POST` `/api/v4/agents/image-gen`
//! - `POST` `/api/v4/agents/search`
//! - `POST` `/api/v4/agents/search/async`
//! - `POST` `/api/v4/agents/paper/report`
//! - `POST` `/api/v4/agents/paper/translate`

use crate::auth::AuthContext;
use crate::routes::{
    is_strict_int, json_bytes_response, parse_json_body, percent_decode_segment, require_owner_id,
    v4_bad_request, v4_forbidden, v4_json_response, v4_native_route_unavailable, v4_not_found,
    v4_storage_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};

const SYNC_TRANSLATE_MAX_CHARS: usize = 8000;

enum TranslateAgentsRoute {
    TranslateSync,
    TranslateStart,
    TranslatePoll,
    TranslatePollBatch,
    TranslateAbort,
    TranslateMtTest,
    AgentsTranslateStart,
    AgentsTranslatePoll,
    AgentsTranslatePollBatch,
    AgentsBrowserFetch,
    AgentsImageGen,
    AgentsSearch,
    AgentsSearchAsync,
    AgentsPaperReport,
    AgentsPaperTranslate,
}

fn match_route(method: &Method, path: &str) -> Option<TranslateAgentsRoute> {
    match (method, path) {
        (&Method::POST, "/api/v4/translate") => Some(TranslateAgentsRoute::TranslateSync),
        (&Method::POST, "/api/v4/translate/start") => Some(TranslateAgentsRoute::TranslateStart),
        (&Method::POST, "/api/v4/translate/poll-batch") => {
            Some(TranslateAgentsRoute::TranslatePollBatch)
        }
        (&Method::POST, "/api/v4/translate/mt-test") => Some(TranslateAgentsRoute::TranslateMtTest),
        (&Method::POST, "/api/v4/agents/translate") => {
            Some(TranslateAgentsRoute::AgentsTranslateStart)
        }
        (&Method::POST, "/api/v4/agents/translate/poll/batch") => {
            Some(TranslateAgentsRoute::AgentsTranslatePollBatch)
        }
        (&Method::POST, "/api/v4/agents/browser/fetch") => {
            Some(TranslateAgentsRoute::AgentsBrowserFetch)
        }
        (&Method::POST, "/api/v4/agents/image-gen") => Some(TranslateAgentsRoute::AgentsImageGen),
        (&Method::POST, "/api/v4/agents/search") => Some(TranslateAgentsRoute::AgentsSearch),
        (&Method::POST, "/api/v4/agents/search/async") => {
            Some(TranslateAgentsRoute::AgentsSearchAsync)
        }
        (&Method::POST, "/api/v4/agents/paper/report") => {
            Some(TranslateAgentsRoute::AgentsPaperReport)
        }
        (&Method::POST, "/api/v4/agents/paper/translate") => {
            Some(TranslateAgentsRoute::AgentsPaperTranslate)
        }
        (&Method::GET | &Method::HEAD, _) => {
            if let Some(raw_id) = path.strip_prefix("/api/v4/translate/poll/") {
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let _ = percent_decode_segment(raw_id)?;
                    return Some(TranslateAgentsRoute::TranslatePoll);
                }
            }
            if let Some(raw_id) = path.strip_prefix("/api/v4/agents/translate/poll/") {
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let _ = percent_decode_segment(raw_id)?;
                    return Some(TranslateAgentsRoute::AgentsTranslatePoll);
                }
            }
            None
        }
        (&Method::POST, _) => {
            if let Some(raw_id) = path.strip_prefix("/api/v4/translate/abort/") {
                if !raw_id.is_empty() && !raw_id.contains('/') {
                    let _ = percent_decode_segment(raw_id)?;
                    return Some(TranslateAgentsRoute::TranslateAbort);
                }
            }
            None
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
    scope: Option<&str>,
    request_id: &str,
) -> Result<i64, Response<BoxBody>> {
    let Some(owner) = require_owner_id(principal) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if let Some(sc) = scope {
        if !principal.is_some_and(|p| p.has_scope(sc)) {
            return Err(v4_forbidden(
                method,
                &format!("Missing required scope: {sc}"),
                path,
                request_id,
            ));
        }
    }
    Ok(owner)
}

fn raw_json_status(
    method: &Method,
    status: StatusCode,
    payload: &Value,
    _request_id: &str,
) -> Response<BoxBody> {
    let bytes = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    json_bytes_response(method, status, bytes, Some("no-store"), &[])
}

fn handle_poll_batch_inner(
    _routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let parsed = match parse_json_body(body, headers, false, false, Some(&["taskIds"])) {
        Ok(m) => m,
        Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
    };
    let task_ids = match parsed.get("taskIds") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(arr)) => arr.clone(),
        _ => {
            return Some(v4_bad_request(
                method,
                "taskIds must be an array",
                path,
                request_id,
            ));
        }
    };
    let items: Vec<Value> = task_ids
        .into_iter()
        .map(|tid| json!({ "taskId": tid, "status": "not_found" }))
        .collect();
    Some(v4_json_response(
        method,
        StatusCode::OK,
        &json!({ "items": items }),
        request_id,
    ))
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(method, path)?;
    match route {
        TranslateAgentsRoute::TranslatePoll => {
            if let Err(r) = require_scope_opt(method, path, principal, None, request_id) {
                return Some(r);
            }
            Some(raw_json_status(
                method,
                StatusCode::NOT_FOUND,
                &json!({ "error": "Task not found", "status": "not_found" }),
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsTranslatePoll => {
            if let Err(r) = require_scope_opt(
                method,
                path,
                principal,
                Some("agents:translate"),
                request_id,
            ) {
                return Some(r);
            }
            Some(raw_json_status(
                method,
                StatusCode::NOT_FOUND,
                &json!({ "error": "Task not found", "status": "not_found" }),
                request_id,
            ))
        }
        TranslateAgentsRoute::TranslatePollBatch => {
            if let Err(r) = require_scope_opt(method, path, principal, None, request_id) {
                return Some(r);
            }
            handle_poll_batch_inner(routes, method, path, headers, body, request_id)
        }
        TranslateAgentsRoute::AgentsTranslatePollBatch => {
            if let Err(r) = require_scope_opt(
                method,
                path,
                principal,
                Some("agents:translate"),
                request_id,
            ) {
                return Some(r);
            }
            handle_poll_batch_inner(routes, method, path, headers, body, request_id)
        }
        TranslateAgentsRoute::TranslateAbort => {
            if let Err(r) = require_scope_opt(method, path, principal, None, request_id) {
                return Some(r);
            }
            Some(v4_not_found(method, "Task not found", path, request_id))
        }
        TranslateAgentsRoute::TranslateSync => {
            if let Err(r) = require_scope_opt(method, path, principal, None, request_id) {
                return Some(r);
            }
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Some(v4_bad_request(method, "No text", path, request_id));
            }
            let char_len = text.chars().count();
            if char_len > SYNC_TRANSLATE_MAX_CHARS {
                return Some(v4_json_response(
                    method,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    &json!({
                        "error": format!("Text too long for sync ({char_len} > {SYNC_TRANSLATE_MAX_CHARS}). Use /api/v4/translate/start."),
                        "useAsync": true,
                    }),
                    request_id,
                ));
            }
            Some(v4_native_route_unavailable(
                method,
                "Synchronous translation is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::TranslateStart => {
            let owner = match require_scope_opt(method, path, principal, None, request_id) {
                Ok(o) => o,
                Err(r) => return Some(r),
            };
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let conv_id = parsed
                .get("convId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let turn_id = parsed
                .get("turnId")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            let field = parsed
                .get("field")
                .and_then(Value::as_str)
                .unwrap_or("translatedContent");
            if conv_id.is_empty() != turn_id.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "Conversation-bound translation requires convId and turnId",
                    path,
                    request_id,
                ));
            }
            if !matches!(field, "translatedContent" | "content") {
                return Some(v4_bad_request(
                    method,
                    "Unsupported translation field",
                    path,
                    request_id,
                ));
            }
            if !conv_id.is_empty() {
                let mut tq = Map::new();
                tq.insert(
                    "conversation_id".to_owned(),
                    Value::String(conv_id.to_owned()),
                );
                tq.insert("turn_id".to_owned(), Value::String(turn_id.to_owned()));
                tq.insert("user_id".to_owned(), Value::from(owner));
                match routes.query("turn.get", tq).await {
                    Ok(Value::Null) => {
                        return Some(v4_not_found(method, "Turn not found", path, request_id));
                    }
                    Ok(_) => {
                        return Some(v4_native_route_unavailable(
                            method,
                            "Async translation start is not implemented in the native host.",
                            path,
                            request_id,
                        ));
                    }
                    Err(err) => {
                        return Some(v4_storage_problem(method, &err, path, request_id, false));
                    }
                }
            }
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Some(v4_bad_request(method, "No text", path, request_id));
            }
            Some(v4_native_route_unavailable(
                method,
                "Async translation start is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::TranslateMtTest => {
            if let Err(r) = require_scope_opt(method, path, principal, None, request_id) {
                return Some(r);
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["mt_config", "source", "target", "text"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let mt_cfg = match parsed.get("mt_config") {
                None | Some(Value::Null) => Map::new(),
                Some(Value::Object(o)) => o.clone(),
                _ => {
                    return Some(v4_bad_request(
                        method,
                        "mt_config must be an object",
                        path,
                        request_id,
                    ));
                }
            };
            let api_key = mt_cfg.get("api_key").and_then(Value::as_str).unwrap_or("");
            if api_key.is_empty() {
                return Some(raw_json_status(
                    method,
                    StatusCode::OK,
                    &json!({ "ok": false, "error": "API Key 未填写" }),
                    request_id,
                ));
            }
            Some(v4_native_route_unavailable(
                method,
                "Machine translation test is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsTranslateStart => {
            if let Err(r) = require_scope_opt(
                method,
                path,
                principal,
                Some("agents:translate"),
                request_id,
            ) {
                return Some(r);
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["text", "source_lang", "target_lang", "model"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if parsed.contains_key("model") {
                return Some(v4_bad_request(
                    method,
                    "Per-request model overrides are not supported; translation uses the configured provider policy",
                    path,
                    request_id,
                ));
            }
            let text = parsed
                .get("text")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if text.is_empty() {
                return Some(v4_bad_request(method, "text is required", path, request_id));
            }
            Some(v4_native_route_unavailable(
                method,
                "Agent translation start is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsBrowserFetch => {
            if let Err(r) =
                require_scope_opt(method, path, principal, Some("agents:browser"), request_id)
            {
                return Some(r);
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["url"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let url = parsed
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if url.is_empty() || url.chars().count() > 2000 {
                return Some(v4_bad_request(method, "url is required", path, request_id));
            }
            Some(v4_native_route_unavailable(
                method,
                "Agent browser fetch is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsImageGen => {
            if let Err(r) =
                require_scope_opt(method, path, principal, Some("agents:image"), request_id)
            {
                return Some(r);
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "aspect_ratio",
                    "model",
                    "prompt",
                    "provider_id",
                    "resolution",
                    "size",
                ]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let prompt = parsed
                .get("prompt")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if prompt.is_empty() || prompt.chars().count() > 4000 {
                return Some(v4_bad_request(
                    method,
                    "prompt is required",
                    path,
                    request_id,
                ));
            }
            Some(v4_native_route_unavailable(
                method,
                "Agent image generation is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsSearch | TranslateAgentsRoute::AgentsSearchAsync => {
            if let Err(r) =
                require_scope_opt(method, path, principal, Some("agents:search"), request_id)
            {
                return Some(r);
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&[
                    "engines",
                    "fetch_pages",
                    "filter",
                    "freshness",
                    "max_chars_per_page",
                    "max_results",
                    "query",
                    "rerank",
                    "user_question",
                ]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let q = parsed
                .get("query")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("");
            if q.is_empty() || q.chars().count() > 500 {
                return Some(v4_bad_request(
                    method,
                    "query is required",
                    path,
                    request_id,
                ));
            }
            if let Some(mr) = parsed.get("max_results").filter(|v| !v.is_null()) {
                if is_strict_int(mr).is_none_or(|v| !(1..=50).contains(&v)) {
                    return Some(v4_bad_request(
                        method,
                        "max_results must be between 1 and 50",
                        path,
                        request_id,
                    ));
                }
            }
            if let Some(mc) = parsed.get("max_chars_per_page").filter(|v| !v.is_null()) {
                if is_strict_int(mc).is_none_or(|v| !(1000..=200_000).contains(&v)) {
                    return Some(v4_bad_request(
                        method,
                        "max_chars_per_page must be between 1000 and 200000",
                        path,
                        request_id,
                    ));
                }
            }
            Some(v4_native_route_unavailable(
                method,
                "Agent search is not implemented in the native host.",
                path,
                request_id,
            ))
        }
        TranslateAgentsRoute::AgentsPaperReport | TranslateAgentsRoute::AgentsPaperTranslate => {
            if let Err(r) =
                require_scope_opt(method, path, principal, Some("agents:paper"), request_id)
            {
                return Some(r);
            }
            let parsed = match parse_json_body(body, headers, false, false, None) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            if parsed.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "paper identifier or source is required",
                    path,
                    request_id,
                ));
            }
            Some(v4_native_route_unavailable(
                method,
                "Agent paper workflow start is not implemented in the native host.",
                path,
                request_id,
            ))
        }
    }
}
