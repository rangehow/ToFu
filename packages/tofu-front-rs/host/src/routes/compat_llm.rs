//! Native Rust OpenAI, Anthropic, and Responses provider-compatible endpoints (`/v1/*`):
//! - `GET`  / `HEAD` `/v1/models`
//! - `POST` `/v1/chat/completions`
//! - `POST` `/v1/embeddings`
//! - `POST` `/v1/messages`
//! - `POST` `/v1/messages/count_tokens`
//! - `POST` `/v1/responses`
//!
//! Powered by `tofu-model-routing` smart routing + multi-subscription overflow /
//! fallback, full cross-protocol parameter and streaming translation, and real
//! per-API-key usage accounting.

use crate::auth::AuthContext;
use crate::routes::http_client::{
    open_post_stream, request_bytes, sse_channel_response, OpenedStreamResponse, OutboundError,
};
use crate::routes::llm_live::{
    apply_session_affinity_headers, build_upstream_chat_request_with_options,
    is_anthropic_protocol, is_responses_protocol, parse_blocking_completion, UpstreamChatOptions,
};
use crate::routes::{
    now_millis, now_seconds, parse_json_body, percent_decode_segment, random_hex,
    raw_json_response, require_owner_id, tenant_id_str, NativeRoutes,
};
use crate::BoxBody;
use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc;

mod routing;
mod sse;

const COMPAT_RESPONSES_NAMESPACE: &str = "compat.responses.v1";

fn parse_responses_item_id(path: &str) -> Option<String> {
    let raw = path.strip_prefix("/v1/responses/")?;
    if raw.is_empty() || raw.contains('/') {
        return None;
    }
    let decoded = percent_decode_segment(raw)?;
    let trimmed = decoded.trim();
    if trimmed.is_empty()
        || trimmed.len() > 256
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn response_record_key(owner_id: i64, response_id: &str) -> String {
    format!("u{owner_id}/{response_id}")
}

/// Extract assistant text / tool call messages from a completed OpenAI Response
/// object so subsequent `previous_response_id` turns carry full conversation state
/// across any upstream provider or failover route.
fn assistant_messages_from_response(response_obj: &Value) -> Vec<Value> {
    let mut out = Vec::new();
    let mut text_parts = Vec::new();
    let mut tool_calls = Vec::new();
    if let Some(items) = response_obj.get("output").and_then(Value::as_array) {
        for item in items {
            match item.get("type").and_then(Value::as_str).unwrap_or("") {
                "message" => {
                    if let Some(content) = item.get("content").and_then(Value::as_array) {
                        for part in content {
                            if let Some(t) = part.get("text").and_then(Value::as_str) {
                                if !t.is_empty() {
                                    text_parts.push(t.to_owned());
                                }
                            }
                        }
                    } else if let Some(t) = item.get("content").and_then(Value::as_str) {
                        if !t.is_empty() {
                            text_parts.push(t.to_owned());
                        }
                    }
                }
                "function_call" => {
                    let call_id = item
                        .get("call_id")
                        .or_else(|| item.get("id"))
                        .and_then(Value::as_str)
                        .unwrap_or("call_0");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                    let arguments = item
                        .get("arguments")
                        .and_then(Value::as_str)
                        .unwrap_or("{}");
                    tool_calls.push(json!({
                        "id": call_id,
                        "type": "function",
                        "function": { "name": name, "arguments": arguments }
                    }));
                }
                _ => {}
            }
        }
    }
    if text_parts.is_empty() {
        if let Some(ot) = response_obj
            .get("output_text")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            text_parts.push(ot.to_owned());
        }
    }
    if !text_parts.is_empty() || !tool_calls.is_empty() {
        let mut msg = Map::new();
        msg.insert("role".into(), Value::String("assistant".into()));
        msg.insert(
            "content".into(),
            if text_parts.is_empty() {
                Value::Null
            } else {
                Value::String(text_parts.join("\n"))
            },
        );
        if !tool_calls.is_empty() {
            msg.insert("tool_calls".into(), Value::Array(tool_calls));
        }
        out.push(Value::Object(msg));
    }
    out
}

async fn load_stored_response(
    routes: &NativeRoutes,
    owner_id: i64,
    response_id: &str,
) -> Result<Option<Value>, String> {
    let mut payload = Map::new();
    payload.insert(
        "namespace".into(),
        Value::String(COMPAT_RESPONSES_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".into(),
        Value::String(response_record_key(owner_id, response_id)),
    );
    payload.insert("user_id".into(), Value::from(owner_id));
    let row = routes
        .query("record.get", payload)
        .await
        .map_err(|e| e.message)?;
    if row.is_null() {
        return Ok(None);
    }
    let val = row.get("value").cloned().unwrap_or(row);
    if val.get("owner_id").and_then(Value::as_i64) != Some(owner_id) {
        return Ok(None);
    }
    Ok(Some(val))
}

fn compat_response_command_id(kind: &str, owner_id: i64, response_id: &str) -> String {
    crate::routes::wire_helpers::bounded_receipt_command_id(
        kind,
        owner_id,
        format!("{kind}:{owner_id}:{response_id}"),
        &[response_id],
    )
}

fn build_stored_response_payload(
    owner_id: i64,
    response_id: &str,
    response_obj: &Value,
    prior_and_current_messages: &[Value],
) -> (Map<String, Value>, String) {
    let mut full_messages = prior_and_current_messages.to_vec();
    full_messages.extend(assistant_messages_from_response(response_obj));
    let record = json!({
        "owner_id": owner_id,
        "response_id": response_id,
        "response": response_obj,
        "messages": full_messages,
        "created_at_ms": now_millis(),
    });
    let mut payload = Map::new();
    payload.insert(
        "namespace".into(),
        Value::String(COMPAT_RESPONSES_NAMESPACE.to_owned()),
    );
    payload.insert(
        "key".into(),
        Value::String(response_record_key(owner_id, response_id)),
    );
    payload.insert("user_id".into(), Value::from(owner_id));
    payload.insert("value".into(), record);
    let cmd_id = compat_response_command_id("compat.response.put", owner_id, response_id);
    (payload, cmd_id)
}

async fn persist_stored_response(
    routes: &NativeRoutes,
    owner_id: i64,
    response_id: &str,
    response_obj: &Value,
    prior_and_current_messages: &[Value],
) {
    let (payload, cmd_id) = build_stored_response_payload(
        owner_id,
        response_id,
        response_obj,
        prior_and_current_messages,
    );
    let _ = routes.command("record.put", payload, Some(cmd_id)).await;
}

async fn persist_stored_response_to_store(
    store: Arc<dyn crate::routes::ApiStoragePort>,
    owner_id: i64,
    response_id: String,
    response_obj: Value,
    prior_and_current_messages: Vec<Value>,
) {
    let (payload, cmd_id) = build_stored_response_payload(
        owner_id,
        &response_id,
        &response_obj,
        &prior_and_current_messages,
    );
    let _ = crate::spawn_blocking(move || {
        let _ = store.command("record.put", &payload, Some(cmd_id.as_str()));
    })
    .await;
}

fn chat_messages_to_responses_input_items(messages: &[Value]) -> Vec<Value> {
    let mut items = Vec::new();
    for msg in messages {
        let role = msg.get("role").and_then(Value::as_str).unwrap_or("user");
        if role == "system" {
            continue;
        }
        if role == "tool" {
            items.push(json!({
                "type": "function_call_output",
                "call_id": msg.get("tool_call_id").and_then(Value::as_str).unwrap_or(""),
                "output": msg.get("content").and_then(Value::as_str).unwrap_or(""),
            }));
            continue;
        }
        if let Some(content) = msg.get("content").and_then(Value::as_str) {
            if !content.is_empty() {
                items.push(json!({
                    "type": "message",
                    "role": role,
                    "content": content,
                }));
            }
        }
        if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
            for tc in tcs {
                items.push(json!({
                    "type": "function_call",
                    "call_id": tc.get("id").and_then(Value::as_str).unwrap_or(""),
                    "name": tc.pointer("/function/name").and_then(Value::as_str).unwrap_or(""),
                    "arguments": tc.pointer("/function/arguments").and_then(Value::as_str).unwrap_or("{}"),
                }));
            }
        }
    }
    items
}

type UpstreamRequest = (String, Vec<(String, String)>, Vec<u8>);
type UpstreamFailure = (StatusCode, String);

fn connection_failure(
    routes: &NativeRoutes,
    cand: &routing::CompatCandidate,
    error: OutboundError,
) -> UpstreamFailure {
    let (status, kind) = if error.timed_out {
        (StatusCode::GATEWAY_TIMEOUT, "connect_timeout")
    } else {
        (StatusCode::BAD_GATEWAY, "connection_error")
    };
    routing::record_candidate_failure(routes, cand, None, kind, &[], "");
    (status, error.detail)
}

fn no_route() -> UpstreamFailure {
    (
        StatusCode::BAD_GATEWAY,
        "All upstream routes failed".to_owned(),
    )
}

enum BlockingKind {
    Completion,
    Embedding,
}

/// Try exactly the ranked candidates. Only a complete reply marks a completion route healthy.
/// Embeddings use the provider JSON directly and have their own request deadline.
async fn request_blocking_candidate<'a>(
    routes: &NativeRoutes,
    candidates: &'a [routing::CompatCandidate],
    kind: BlockingKind,
    build: impl Fn(&routing::CompatCandidate) -> UpstreamRequest,
) -> Result<(&'a routing::CompatCandidate, Value), UpstreamFailure> {
    let timeout = match kind {
        BlockingKind::Completion => 180,
        BlockingKind::Embedding => 60,
    };
    let mut last_err = None;
    let mut exhausted_scopes: HashSet<String> = HashSet::new();
    for cand in candidates {
        if last_err.is_some()
            && routing::quota_scope_key(cand).is_some_and(|k| exhausted_scopes.contains(&k))
        {
            continue;
        }
        let (url, headers, body) = build(cand);
        let response = match request_bytes(
            "POST",
            &url,
            &headers,
            Some(body),
            timeout,
            false,
            16 * 1024 * 1024,
        )
        .await
        {
            Ok(response) => response,
            Err(error) => {
                last_err = Some(connection_failure(routes, cand, error));
                continue;
            }
        };
        let status = response.status;
        let body = &response.body;
        if !(200..300).contains(&status) {
            let error = (
                map_upstream_status(status),
                extract_upstream_error_detail(status, body),
            );
            if !is_failover_status(status) {
                return Err(error);
            }
            let raw_body = String::from_utf8_lossy(body);
            let failure = routing::classify_http_failure_kind(status, &raw_body);
            let header_pairs: Vec<(&str, &str)> = response
                .headers
                .iter()
                .map(|(k, v)| (k.as_str(), v.as_str()))
                .collect();
            routing::record_candidate_failure(
                routes,
                cand,
                Some(i64::from(status)),
                failure,
                &header_pairs,
                &raw_body,
            );
            if failure == "insufficient_quota" {
                if let Some(scope) = routing::quota_scope_key(cand) {
                    exhausted_scopes.insert(scope);
                }
            }
            last_err = Some(error);
            continue;
        }
        let raw = match kind {
            BlockingKind::Embedding => serde_json::from_slice(body).unwrap_or_else(|_| json!({})),
            BlockingKind::Completion => {
                match parse_blocking_completion(&cand.target.protocol, body) {
                    Ok(raw) => raw,
                    Err(detail) => {
                        routing::record_candidate_failure(
                            routes,
                            cand,
                            None,
                            "malformed_response",
                            &[],
                            "",
                        );
                        last_err = Some((StatusCode::BAD_GATEWAY, detail.to_owned()));
                        continue;
                    }
                }
            }
        };
        routing::record_candidate_success(routes, cand);
        return Ok((cand, raw));
    }
    Err(last_err.unwrap_or_else(no_route))
}

/// Probe streaming candidates in rank order BEFORE returning HTTP 200 SSE.
/// Records candidate success/failure into `routes.route_health` identically to
/// the blocking failover loop so 429/401/402/5xx/connect errors transparently
/// fail over to the next healthy candidate before the first byte is written.
async fn open_streaming_candidate_with_failover<F>(
    routes: &NativeRoutes,
    candidates: &[routing::CompatCandidate],
    mut build_req: F,
) -> Result<(usize, OpenedStreamResponse), UpstreamFailure>
where
    F: FnMut(&routing::CompatCandidate) -> UpstreamRequest,
{
    let mut last_err = None;
    let mut exhausted_scopes: HashSet<String> = HashSet::new();
    for (idx, cand) in candidates.iter().enumerate() {
        if last_err.is_some()
            && routing::quota_scope_key(cand).is_some_and(|k| exhausted_scopes.contains(&k))
        {
            continue;
        }
        let (url, hdrs, req_bytes) = build_req(cand);
        match open_post_stream(&url, &hdrs, req_bytes, 180).await {
            Ok(opened) if (200..300).contains(&opened.status) => {
                routing::record_candidate_success(routes, cand);
                return Ok((idx, opened));
            }
            Ok(opened) => {
                let status = opened.status;
                let failover = is_failover_status(status);
                let resp_headers = failover.then(|| opened.headers().clone());
                let err_body = opened.read_error_body(64 * 1024).await;
                let raw_body = String::from_utf8_lossy(&err_body);
                let detail = extract_upstream_error_detail(status, &err_body);
                if let Some(resp_headers) = resp_headers {
                    let kind = routing::classify_http_failure_kind(status, &raw_body);
                    let header_pairs: Vec<(&str, &str)> = resp_headers
                        .iter()
                        .filter_map(|(k, v)| v.to_str().ok().map(|s| (k.as_str(), s)))
                        .collect();
                    routing::record_candidate_failure(
                        routes,
                        cand,
                        Some(status as i64),
                        kind,
                        &header_pairs,
                        &raw_body,
                    );
                    if kind == "insufficient_quota" {
                        if let Some(scope) = routing::quota_scope_key(cand) {
                            exhausted_scopes.insert(scope);
                        }
                    }
                }
                last_err = Some((map_upstream_status(status), detail));
                if !is_failover_status(status) {
                    break;
                }
            }
            Err(error) => last_err = Some(connection_failure(routes, cand, error)),
        }
    }
    Err(last_err.unwrap_or_else(no_route))
}

enum CompatRoute {
    Models,
    Chat,
    Embeddings,
    Messages,
    CountTokens,
    Responses,
    GetResponse(String),
    DeleteResponse(String),
}

fn compat_route(method: &Method, path: &str) -> Option<CompatRoute> {
    use CompatRoute::*;
    Some(match (method, path) {
        (&Method::GET | &Method::HEAD, "/v1/models") => Models,
        (&Method::POST, "/v1/chat/completions") => Chat,
        (&Method::POST, "/v1/embeddings") => Embeddings,
        (&Method::POST, "/v1/messages") => Messages,
        (&Method::POST, "/v1/messages/count_tokens") => CountTokens,
        (&Method::POST, "/v1/responses") => Responses,
        (&Method::GET | &Method::HEAD, _) => GetResponse(parse_responses_item_id(path)?),
        (&Method::DELETE, _) => DeleteResponse(parse_responses_item_id(path)?),
        _ => return None,
    })
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    matches!(*method, Method::POST | Method::DELETE) && compat_route(method, path).is_some()
}

fn openai_error(
    method: &Method,
    status: StatusCode,
    err_type: &str,
    message: &str,
) -> Response<BoxBody> {
    raw_json_response(
        method,
        status,
        &openai_error_body(status, err_type, message),
    )
}

fn openai_error_body(status: StatusCode, err_type: &str, message: &str) -> Value {
    json!({
        "error": {
            "message": message,
            "type": err_type,
            "param": Value::Null,
            "code": status.as_u16().to_string(),
        }
    })
}

fn anthropic_error(
    method: &Method,
    status: StatusCode,
    err_type: &str,
    message: &str,
) -> Response<BoxBody> {
    raw_json_response(method, status, &anthropic_error_body(err_type, message))
}

fn anthropic_error_body(err_type: &str, message: &str) -> Value {
    json!({
        "type": "error",
        "error": {
            "type": err_type,
            "message": message,
        },
    })
}

fn estimate_tokens_from_value(v: &Value) -> u64 {
    let text = match v {
        Value::String(s) => s.len(),
        _ => serde_json::to_string(v).map(|s| s.len()).unwrap_or(0),
    };
    ((text as u64) / 4).max(1)
}

fn header_truthy(headers: &HeaderMap, name: &str) -> bool {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .is_some_and(|s| {
            s.eq_ignore_ascii_case("true")
                || s == "1"
                || s.eq_ignore_ascii_case("yes")
                || s.eq_ignore_ascii_case("on")
        })
}

fn extract_routing_hints<'a>(
    obj: &'a Map<String, Value>,
    headers: &HeaderMap,
) -> (Option<&'a str>, Option<&'a str>, bool) {
    let tofu_obj = obj.get("tofu").and_then(Value::as_object);
    let creator_id = tofu_obj
        .and_then(|t| t.get("creator_id").and_then(Value::as_str))
        .or_else(|| obj.get("creator_id").and_then(Value::as_str));
    let preferred_provider = tofu_obj
        .and_then(|t| {
            t.get("preferred_provider_id")
                .or_else(|| t.get("provider_id"))
                .and_then(Value::as_str)
        })
        .or_else(|| obj.get("preferred_provider_id").and_then(Value::as_str))
        .or_else(|| obj.get("provider_id").and_then(Value::as_str));
    let allow_cross_model_fallback = tofu_obj
        .and_then(|t| {
            t.get("allow_cross_model_fallback")
                .or_else(|| t.get("allow_model_fallback"))
                .or_else(|| t.get("cross_model_fallback"))
                .and_then(Value::as_bool)
        })
        .or_else(|| {
            obj.get("allow_cross_model_fallback")
                .and_then(Value::as_bool)
        })
        .unwrap_or(false)
        || header_truthy(headers, "x-tofu-allow-model-fallback")
        || header_truthy(headers, "x-tofu-allow-cross-model-fallback");
    (creator_id, preferred_provider, allow_cross_model_fallback)
}

fn extract_upstream_error_detail(status: u16, body: &[u8]) -> String {
    // Provider diagnostics can include private routing or account data. The
    // failover classifier reads the raw body separately, before publication.
    if map_upstream_status(status) == StatusCode::BAD_GATEWAY {
        return format!("Upstream HTTP {status}");
    }
    if let Ok(val) = serde_json::from_slice::<Value>(body) {
        if let Some(msg) = val
            .get("error")
            .and_then(|e| e.get("message").or(Some(e)))
            .and_then(Value::as_str)
        {
            if !msg.trim().is_empty() {
                return msg.to_owned();
            }
        }
        if let Some(msg) = val
            .get("detail")
            .or_else(|| val.get("message"))
            .and_then(Value::as_str)
        {
            if !msg.trim().is_empty() {
                return msg.to_owned();
            }
        }
    }
    format!("Upstream HTTP {status}")
}

fn map_upstream_status(upstream_status: u16) -> StatusCode {
    match upstream_status {
        400 => StatusCode::BAD_REQUEST,
        401 => StatusCode::UNAUTHORIZED,
        403 => StatusCode::FORBIDDEN,
        404 => StatusCode::NOT_FOUND,
        422 => StatusCode::UNPROCESSABLE_ENTITY,
        429 => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::BAD_GATEWAY,
    }
}

fn is_failover_status(status: u16) -> bool {
    matches!(
        status,
        401 | 402 | 403 | 404 | 408 | 429 | 500 | 502 | 503 | 504 | 529
    )
}

fn anthropic_response_to_openai(raw: &Value, model_id: &str) -> (Value, u64) {
    let mut text_parts = Vec::new();
    let mut thinking_parts = Vec::new();
    let mut tool_calls = Vec::new();
    if let Some(blocks) = raw.get("content").and_then(Value::as_array) {
        for b in blocks {
            match b.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_owned());
                    }
                }
                Some("thinking") => {
                    if let Some(t) = b.get("thinking").and_then(Value::as_str) {
                        thinking_parts.push(t.to_owned());
                    }
                }
                Some("tool_use") => {
                    let id = b.get("id").and_then(Value::as_str).unwrap_or("call_0");
                    let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                    let args =
                        serde_json::to_string(b.get("input").unwrap_or(&Value::Object(Map::new())))
                            .unwrap_or_else(|_| "{}".to_owned());
                    tool_calls.push(json!({
                        "id": id,
                        "type": "function",
                        "function": { "name": name, "arguments": args }
                    }));
                }
                _ => {}
            }
        }
    }
    let finish = match raw
        .get("stop_reason")
        .and_then(Value::as_str)
        .unwrap_or("end_turn")
    {
        "tool_use" => "tool_calls",
        "max_tokens" => "length",
        "refusal" => "content_filter",
        _ => "stop",
    };
    let in_tok = raw["usage"]["input_tokens"].as_u64().unwrap_or(0);
    let out_tok = raw["usage"]["output_tokens"].as_u64().unwrap_or(0);
    let cache_read = raw["usage"]["cache_read_input_tokens"]
        .as_u64()
        .unwrap_or(0);
    let total = in_tok.saturating_add(out_tok);
    let mut msg = Map::new();
    msg.insert("role".into(), Value::String("assistant".into()));
    if text_parts.is_empty() && !tool_calls.is_empty() {
        msg.insert("content".into(), Value::Null);
    } else {
        msg.insert("content".into(), Value::String(text_parts.join("")));
    }
    if !thinking_parts.is_empty() {
        msg.insert(
            "reasoning_content".into(),
            Value::String(thinking_parts.join("")),
        );
    }
    if !tool_calls.is_empty() {
        msg.insert("tool_calls".into(), Value::Array(tool_calls));
    }
    let mut usage = json!({
        "prompt_tokens": in_tok,
        "completion_tokens": out_tok,
        "total_tokens": total,
    });
    if cache_read > 0 {
        usage["prompt_tokens_details"] = json!({ "cached_tokens": cache_read });
    }
    let out = json!({
        "id": raw.get("id").and_then(Value::as_str).map(|s| format!("chatcmpl-{s}")).unwrap_or_else(|| format!("chatcmpl-{}", now_millis())),
        "object": "chat.completion",
        "created": now_seconds() as i64,
        "model": model_id,
        "choices": [{
            "index": 0,
            "message": Value::Object(msg),
            "finish_reason": finish,
        }],
        "usage": usage,
    });
    (out, total)
}

fn openai_response_to_anthropic(raw: &Value, msg_id: &str, model_id: &str) -> (Value, u64) {
    let choice = &raw["choices"][0];
    let msg = &choice["message"];
    let mut content = Vec::new();
    if let Some(thinking) = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .and_then(Value::as_str)
    {
        if !thinking.is_empty() {
            content.push(json!({ "type": "thinking", "thinking": thinking }));
        }
    }
    if let Some(text) = msg.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            content.push(json!({ "type": "text", "text": text }));
        }
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            let id = tc.get("id").and_then(Value::as_str).unwrap_or("toolu_0");
            let func = tc.get("function").unwrap_or(tc);
            let name = func.get("name").and_then(Value::as_str).unwrap_or("");
            let input: Value = match func.get("arguments") {
                Some(Value::String(s)) => serde_json::from_str(s).unwrap_or_else(|_| json!({})),
                Some(v) if v.is_object() => v.clone(),
                _ => json!({}),
            };
            content.push(json!({
                "type": "tool_use",
                "id": id,
                "name": name,
                "input": input,
            }));
        }
    }
    if content.is_empty() {
        content.push(json!({ "type": "text", "text": "" }));
    }
    let finish = choice["finish_reason"].as_str().unwrap_or("stop");
    let stop_reason = match finish {
        "tool_calls" | "function_call" => "tool_use",
        "length" => "max_tokens",
        _ => "end_turn",
    };
    let in_tok = raw["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
    let out_tok = raw["usage"]["completion_tokens"].as_u64().unwrap_or(0);
    let cached = raw["usage"]["prompt_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or(0);
    let total = in_tok.saturating_add(out_tok);
    let mut usage = json!({
        "input_tokens": in_tok,
        "output_tokens": out_tok,
    });
    if cached > 0 {
        usage["cache_read_input_tokens"] = Value::from(cached);
    }
    let out = json!({
        "id": msg_id,
        "type": "message",
        "role": "assistant",
        "model": model_id,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": Value::Null,
        "usage": usage,
    });
    (out, total)
}

fn openai_chat_to_responses_object(raw: &Value, resp_id: &str, model_id: &str) -> (Value, u64) {
    let choice = &raw["choices"][0];
    let msg = &choice["message"];
    let mut output = Vec::new();
    let mut output_text = String::new();
    if let Some(thinking) = msg
        .get("reasoning_content")
        .or_else(|| msg.get("reasoning"))
        .and_then(Value::as_str)
    {
        if !thinking.is_empty() {
            output.push(json!({
                "id": format!("rs_{resp_id}"),
                "type": "reasoning",
                "summary": [{ "type": "summary_text", "text": thinking }],
            }));
        }
    }
    if let Some(text) = msg.get("content").and_then(Value::as_str) {
        if !text.is_empty() {
            output_text.push_str(text);
            output.push(json!({
                "id": format!("msg_{resp_id}"),
                "type": "message",
                "role": "assistant",
                "status": "completed",
                "content": [{ "type": "output_text", "text": text, "annotations": [] }],
            }));
        }
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(Value::as_array) {
        for (idx, tc) in tcs.iter().enumerate() {
            let call_id = tc
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_{idx}"));
            let func = tc.get("function").unwrap_or(tc);
            let name = func.get("name").and_then(Value::as_str).unwrap_or("");
            let args = match func.get("arguments") {
                Some(Value::String(s)) => s.clone(),
                Some(v) => serde_json::to_string(v).unwrap_or_else(|_| "{}".to_owned()),
                None => "{}".to_owned(),
            };
            output.push(json!({
                "id": format!("fc_{call_id}"),
                "type": "function_call",
                "call_id": call_id,
                "name": name,
                "arguments": args,
                "status": "completed",
            }));
        }
    }
    let in_tok = raw["usage"]["prompt_tokens"].as_u64().unwrap_or(0);
    let out_tok = raw["usage"]["completion_tokens"].as_u64().unwrap_or(0);
    let total = raw["usage"]["total_tokens"]
        .as_u64()
        .unwrap_or_else(|| in_tok.saturating_add(out_tok));
    let out = json!({
        "id": resp_id,
        "object": "response",
        "created_at": now_seconds() as i64,
        "status": "completed",
        "model": model_id,
        "output": output,
        "output_text": output_text,
        "usage": {
            "input_tokens": in_tok,
            "output_tokens": out_tok,
            "total_tokens": total,
        },
    });
    (out, total)
}

fn responses_input_to_messages(input: &Value, instructions: Option<&str>) -> Vec<Value> {
    let mut messages = Vec::new();
    if let Some(inst) = instructions.map(str::trim).filter(|s| !s.is_empty()) {
        messages.push(json!({ "role": "system", "content": inst }));
    }
    match input {
        Value::String(s) => {
            messages.push(json!({ "role": "user", "content": s }));
        }
        Value::Array(items) => {
            for item in items {
                if let Some(s) = item.as_str() {
                    messages.push(json!({ "role": "user", "content": s }));
                    continue;
                }
                let Some(obj) = item.as_object() else {
                    continue;
                };
                match obj.get("type").and_then(Value::as_str) {
                    Some("function_call_output") => {
                        let call_id = obj
                            .get("call_id")
                            .and_then(Value::as_str)
                            .unwrap_or("call_0");
                        let output = match obj.get("output") {
                            Some(Value::String(s)) => s.clone(),
                            Some(v) => v.to_string(),
                            None => String::new(),
                        };
                        messages.push(json!({
                            "role": "tool",
                            "tool_call_id": call_id,
                            "content": output,
                        }));
                    }
                    Some("function_call") => {
                        let call_id = obj
                            .get("call_id")
                            .or_else(|| obj.get("id"))
                            .and_then(Value::as_str)
                            .unwrap_or("call_0");
                        let name = obj.get("name").and_then(Value::as_str).unwrap_or("");
                        let arguments = match obj.get("arguments") {
                            Some(Value::String(s)) => s.clone(),
                            Some(v) => v.to_string(),
                            None => "{}".to_owned(),
                        };
                        messages.push(json!({
                            "role": "assistant",
                            "content": Value::Null,
                            "tool_calls": [{
                                "id": call_id,
                                "type": "function",
                                "function": { "name": name, "arguments": arguments }
                            }]
                        }));
                    }
                    _ => {
                        let role = obj.get("role").and_then(Value::as_str).unwrap_or("user");
                        let content = match obj.get("content") {
                            Some(Value::String(s)) => Value::String(s.clone()),
                            Some(Value::Array(parts)) => {
                                let converted: Vec<Value> = parts
                                    .iter()
                                    .filter_map(|p| {
                                        let po = p.as_object()?;
                                        match po.get("type").and_then(Value::as_str) {
                                            Some("input_text" | "output_text" | "text") => {
                                                let t = po.get("text").and_then(Value::as_str)?;
                                                Some(json!({ "type": "text", "text": t }))
                                            }
                                            Some("input_image") => {
                                                let url =
                                                    po.get("image_url").and_then(Value::as_str)?;
                                                Some(json!({
                                                    "type": "image_url",
                                                    "image_url": { "url": url }
                                                }))
                                            }
                                            _ => Some(p.clone()),
                                        }
                                    })
                                    .collect();
                                if converted.len() == 1
                                    && converted[0]["type"].as_str() == Some("text")
                                {
                                    converted[0]["text"].clone()
                                } else {
                                    Value::Array(converted)
                                }
                            }
                            _ => Value::String(String::new()),
                        };
                        messages.push(json!({ "role": role, "content": content }));
                    }
                }
            }
        }
        _ => {}
    }
    messages
}

fn responses_tools_to_openai(tools: &Value) -> Value {
    let Some(arr) = tools.as_array() else {
        return tools.clone();
    };
    let converted: Vec<Value> = arr
        .iter()
        .map(|t| {
            let Some(obj) = t.as_object() else {
                return t.clone();
            };
            if obj.get("type").and_then(Value::as_str) == Some("function")
                && obj.get("function").is_none()
                && obj.get("name").is_some()
            {
                let mut f = Map::new();
                if let Some(n) = obj.get("name") {
                    f.insert("name".into(), n.clone());
                }
                if let Some(d) = obj.get("description") {
                    f.insert("description".into(), d.clone());
                }
                if let Some(p) = obj.get("parameters") {
                    f.insert("parameters".into(), p.clone());
                }
                if let Some(s) = obj.get("strict") {
                    f.insert("strict".into(), s.clone());
                }
                json!({ "type": "function", "function": Value::Object(f) })
            } else {
                t.clone()
            }
        })
        .collect();
    Value::Array(converted)
}

fn build_passthrough_responses_request(
    target: &crate::routes::http_client::ResolvedProviderTarget,
    obj: &Map<String, Value>,
    stream: bool,
    headers: &HeaderMap,
) -> (String, Vec<(String, String)>, Vec<u8>) {
    let mut hdrs = vec![
        ("Content-Type".to_owned(), "application/json".to_owned()),
        (
            "Accept".to_owned(),
            if stream {
                "text/event-stream".to_owned()
            } else {
                "application/json".to_owned()
            },
        ),
    ];
    for (k, v) in &target.extra_headers {
        hdrs.push((k.clone(), v.clone()));
    }
    apply_session_affinity_headers(
        &mut hdrs,
        target,
        headers
            .get("x-opencode-session")
            .and_then(|v| v.to_str().ok()),
        headers.get("mt-session-id").and_then(|v| v.to_str().ok()),
        obj.get("user").and_then(Value::as_str),
    );
    if !target.api_key.is_empty()
        && !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    {
        hdrs.push((
            "Authorization".to_owned(),
            format!("Bearer {}", target.api_key),
        ));
    }
    let mut out = obj.clone();
    out.insert("model".into(), Value::String(target.wire_model.clone()));
    out.insert("stream".into(), Value::Bool(stream));
    out.remove("tofu");
    out.remove("preferred_provider_id");
    out.remove("provider_id");
    out.remove("creator_id");
    let url = crate::llm_wire::responses_inbound::responses_url(&target.base_url);
    let bytes = serde_json::to_vec(&Value::Object(out)).unwrap_or_else(|_| b"{}".to_vec());
    (url, hdrs, bytes)
}

fn usage_callback(
    routes: &NativeRoutes,
    ctx: &AuthContext,
    provider_id: String,
    model_id: String,
) -> Arc<dyn Fn(super::usage::ApiKeyUsageSample) + Send + Sync> {
    let config_dir = routes.config_dir();
    let limiter = Arc::clone(&routes.rate_limiter);
    let key_id = ctx.key_id.clone();
    Arc::new(move |sample| {
        routing::record_api_key_usage(
            config_dir.clone(),
            Arc::clone(&limiter),
            key_id.clone(),
            provider_id.clone(),
            model_id.clone(),
            sample,
        );
    })
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = compat_route(method, path)?;
    let error = match route {
        CompatRoute::Messages | CompatRoute::CountTokens => anthropic_error,
        _ => openai_error,
    };
    let (Some(ctx), Some(owner_id)) = (principal, require_owner_id(principal)) else {
        return Some(error(
            method,
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "Authentication required",
        ));
    };
    if !ctx.has_scope("chat") {
        return Some(error(
            method,
            StatusCode::FORBIDDEN,
            "permission_error",
            "Missing required scope: chat",
        ));
    }
    let obj = if *method == Method::POST {
        match parse_json_body(body, headers, true, false, None) {
            Ok(obj) => obj,
            Err(msg) => {
                return Some(error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    &msg,
                ))
            }
        }
    } else {
        Map::new()
    };
    match route {
        CompatRoute::Models => {
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(Some(ctx))),
            );
            let models = match routes.query("model_routing.get", payload).await {
                Ok(Value::Object(row)) => routing::extract_v1_models(&row),
                _ => Vec::new(),
            };
            Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "object": "list", "data": models }),
            ))
        }
        CompatRoute::Chat => {
            let Some(messages) = obj.get("messages").and_then(Value::as_array) else {
                return Some(openai_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "messages must be a non-empty array",
                ));
            };
            if messages.is_empty() {
                return Some(openai_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "messages must be a non-empty array",
                ));
            }
            let req_model = obj.get("model").and_then(Value::as_str);
            let (creator_id, preferred_provider, allow_cross_model_fallback) =
                extract_routing_hints(&obj, headers);
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
                allow_cross_model_fallback,
                "chat",
            )
            .await
            {
                Ok(c) => c,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "service_unavailable",
                        &msg,
                    ))
                }
            };
            let opts = UpstreamChatOptions {
                system_value: obj.get("system"),
                temperature: obj.get("temperature").and_then(Value::as_f64),
                max_tokens: obj.get("max_tokens").and_then(Value::as_u64),
                max_completion_tokens: obj.get("max_completion_tokens").and_then(Value::as_u64),
                top_p: obj.get("top_p").and_then(Value::as_f64),
                top_k: obj.get("top_k").and_then(Value::as_u64),
                stop: obj.get("stop"),
                seed: obj.get("seed").and_then(Value::as_i64),
                presence_penalty: obj.get("presence_penalty").and_then(Value::as_f64),
                frequency_penalty: obj.get("frequency_penalty").and_then(Value::as_f64),
                tools: obj.get("tools"),
                tool_choice: obj.get("tool_choice"),
                parallel_tool_calls: obj.get("parallel_tool_calls").and_then(Value::as_bool),
                response_format: obj.get("response_format"),
                reasoning_effort: obj.get("reasoning_effort").and_then(Value::as_str),
                reasoning: obj.get("reasoning"),
                thinking: obj.get("thinking"),
                user: obj.get("user").and_then(Value::as_str),
                metadata: obj.get("metadata"),
                service_tier: obj.get("service_tier").and_then(Value::as_str),
                store: obj.get("store").and_then(Value::as_bool),
                anthropic_beta: headers.get("anthropic-beta").and_then(|v| v.to_str().ok()),
                opencode_session: headers
                    .get("x-opencode-session")
                    .and_then(|v| v.to_str().ok()),
                mt_session_id: headers.get("mt-session-id").and_then(|v| v.to_str().ok()),
                input_is_anthropic: false,
            };

            let build = |cand: &routing::CompatCandidate| {
                build_upstream_chat_request_with_options(&cand.target, messages, stream, &opts)
            };
            if stream {
                return match open_streaming_candidate_with_failover(routes, &candidates, build)
                    .await
                {
                    Ok((chosen_idx, opened)) => {
                        let cand = &candidates[chosen_idx];
                        let (tx, rx) = mpsc::channel::<Bytes>(64);
                        let cb = usage_callback(
                            routes,
                            ctx,
                            cand.provider_id.clone(),
                            cand.target.model_id.clone(),
                        );
                        crate::spawn_task(sse::relay_opened(
                            sse::Dialect::OpenAi,
                            sse::Dialect::from_provider(&cand.target.protocol),
                            format!(
                                "chatcmpl-{}",
                                random_hex(8).unwrap_or_else(|_| "0".to_owned())
                            ),
                            cand.target.model_id.clone(),
                            opened,
                            tx,
                            Some(cb),
                            None,
                        ));
                        Some(sse_channel_response(rx, request_id, &[]))
                    }
                    Err((status, detail)) => {
                        Some(openai_error(method, status, "upstream_error", &detail))
                    }
                };
            }

            let (cand, raw) = match request_blocking_candidate(
                routes,
                &candidates,
                BlockingKind::Completion,
                build,
            )
            .await
            {
                Ok(reply) => reply,
                Err((status, detail)) => {
                    return Some(openai_error(method, status, "upstream_error", &detail))
                }
            };
            let raw_usage = raw.get("usage").cloned().unwrap_or(Value::Null);
            let (response_json, total_tokens) = if is_anthropic_protocol(&cand.target.protocol) {
                anthropic_response_to_openai(&raw, &cand.target.model_id)
            } else if is_responses_protocol(&cand.target.protocol) {
                let converted = crate::llm_wire::responses_inbound::responses_response_to_openai(
                    &raw,
                    &HashMap::new(),
                    false,
                    &HashSet::new(),
                );
                let total = converted["usage"]["total_tokens"].as_u64().unwrap_or(0);
                (converted, total)
            } else {
                let total = raw["usage"]["total_tokens"].as_u64().unwrap_or_else(|| {
                    raw["usage"]["prompt_tokens"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_add(raw["usage"]["completion_tokens"].as_u64().unwrap_or(0))
                });
                (raw, total)
            };
            let mut sample = super::usage::ApiKeyUsageSample::from_raw_usage(&raw_usage);
            if sample.total_tokens == 0 {
                sample.total_tokens = total_tokens;
            }
            routing::record_api_key_usage(
                routes.config_dir(),
                Arc::clone(&routes.rate_limiter),
                ctx.key_id.clone(),
                cand.provider_id.clone(),
                cand.target.model_id.clone(),
                sample,
            );
            Some(raw_json_response(method, StatusCode::OK, &response_json))
        }
        CompatRoute::Responses => {
            let Some(input) = obj.get("input") else {
                return Some(openai_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "input is required",
                ));
            };
            if input.is_null()
                || input.as_str().is_some_and(|s| s.trim().is_empty())
                || input.as_array().is_some_and(|a| a.is_empty())
            {
                return Some(openai_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "input must be a non-empty string or item array",
                ));
            }
            let req_model = obj.get("model").and_then(Value::as_str);
            let (creator_id, preferred_provider, allow_cross_model_fallback) =
                extract_routing_hints(&obj, headers);
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
                allow_cross_model_fallback,
                "chat",
            )
            .await
            {
                Ok(c) => c,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "service_unavailable",
                        &msg,
                    ))
                }
            };
            let prev_response_id = obj
                .get("previous_response_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let prior_messages = if let Some(ref prev_id) = prev_response_id {
                match load_stored_response(routes, owner_id, prev_id).await {
                    Ok(Some(rec)) => rec
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    Ok(None) => {
                        return Some(openai_error(
                            method,
                            StatusCode::NOT_FOUND,
                            "invalid_request_error",
                            &format!("Previous response '{prev_id}' not found"),
                        ));
                    }
                    Err(msg) => {
                        return Some(openai_error(
                            method,
                            StatusCode::SERVICE_UNAVAILABLE,
                            "server_error",
                            &msg,
                        ));
                    }
                }
            } else {
                Vec::new()
            };

            let instructions = obj.get("instructions").and_then(Value::as_str);
            let current_messages = responses_input_to_messages(input, instructions);
            let mut messages = Vec::with_capacity(prior_messages.len() + current_messages.len());
            if !prior_messages.is_empty() {
                // If caller supplied new instructions, replace any leading system prompt.
                let has_new_sys = current_messages
                    .first()
                    .and_then(|m| m.get("role"))
                    .and_then(Value::as_str)
                    == Some("system");
                for m in &prior_messages {
                    if has_new_sys && m.get("role").and_then(Value::as_str) == Some("system") {
                        continue;
                    }
                    messages.push(m.clone());
                }
            }
            messages.extend(current_messages);

            // Prepare passthrough object with resolved history (stripping previous_response_id
            // so cross-provider and failover routes receive complete stateless context).
            let mut passthrough_obj = obj.clone();
            if prev_response_id.is_some() {
                passthrough_obj.remove("previous_response_id");
                passthrough_obj.insert(
                    "input".into(),
                    Value::Array(chat_messages_to_responses_input_items(&messages)),
                );
            }

            let should_store = obj.get("store").and_then(Value::as_bool).unwrap_or(true);
            let openai_tools = obj.get("tools").map(responses_tools_to_openai);
            let text_format = obj.get("text").and_then(|t| t.get("format")).cloned();
            let reasoning_effort = obj
                .get("reasoning")
                .and_then(|r| r.get("effort"))
                .and_then(Value::as_str)
                .or_else(|| obj.get("reasoning_effort").and_then(Value::as_str));
            let opts = UpstreamChatOptions {
                system_value: None,
                temperature: obj.get("temperature").and_then(Value::as_f64),
                max_tokens: obj.get("max_output_tokens").and_then(Value::as_u64),
                max_completion_tokens: obj.get("max_output_tokens").and_then(Value::as_u64),
                top_p: obj.get("top_p").and_then(Value::as_f64),
                tools: openai_tools.as_ref(),
                tool_choice: obj.get("tool_choice"),
                parallel_tool_calls: obj.get("parallel_tool_calls").and_then(Value::as_bool),
                response_format: text_format.as_ref(),
                reasoning_effort,
                reasoning: obj.get("reasoning"),
                metadata: obj.get("metadata"),
                service_tier: obj.get("service_tier").and_then(Value::as_str),
                store: obj.get("store").and_then(Value::as_bool),
                opencode_session: headers
                    .get("x-opencode-session")
                    .and_then(|v| v.to_str().ok()),
                mt_session_id: headers.get("mt-session-id").and_then(|v| v.to_str().ok()),
                ..UpstreamChatOptions::default()
            };
            let resp_id = format!(
                "resp_{}",
                random_hex(12).unwrap_or_else(|_| format!("{}", now_millis()))
            );

            let build = |cand: &routing::CompatCandidate| {
                if is_responses_protocol(&cand.target.protocol) {
                    build_passthrough_responses_request(
                        &cand.target,
                        &passthrough_obj,
                        stream,
                        headers,
                    )
                } else {
                    build_upstream_chat_request_with_options(&cand.target, &messages, stream, &opts)
                }
            };
            if stream {
                return match open_streaming_candidate_with_failover(routes, &candidates, build)
                    .await
                {
                    Ok((chosen_idx, opened)) => {
                        let cand = &candidates[chosen_idx];
                        let (tx, rx) = mpsc::channel::<Bytes>(64);
                        let cb = usage_callback(
                            routes,
                            ctx,
                            cand.provider_id.clone(),
                            cand.target.model_id.clone(),
                        );
                        let on_complete: Option<Arc<dyn Fn(Value) + Send + Sync>> = if should_store
                        {
                            let store_arc = routes.store_arc();
                            let messages_clone = messages.clone();
                            let prev_clone = prev_response_id.clone();
                            let fallback_id = resp_id.clone();
                            Some(Arc::new(move |mut completed_resp: Value| {
                                if let Some(obj_mut) = completed_resp.as_object_mut() {
                                    if let Some(ref pid) = prev_clone {
                                        obj_mut
                                            .entry("previous_response_id".to_owned())
                                            .or_insert_with(|| Value::String(pid.clone()));
                                    }
                                }
                                let stored_id = completed_resp
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .filter(|s| !s.trim().is_empty())
                                    .unwrap_or(&fallback_id)
                                    .to_owned();
                                let store_task = Arc::clone(&store_arc);
                                let msgs_task = messages_clone.clone();
                                crate::spawn_task(async move {
                                    persist_stored_response_to_store(
                                        store_task,
                                        owner_id,
                                        stored_id,
                                        completed_resp,
                                        msgs_task,
                                    )
                                    .await;
                                });
                            }))
                        } else {
                            None
                        };
                        crate::spawn_task(sse::relay_opened(
                            sse::Dialect::Responses,
                            sse::Dialect::from_provider(&cand.target.protocol),
                            resp_id,
                            cand.target.model_id.clone(),
                            opened,
                            tx,
                            Some(cb),
                            on_complete,
                        ));
                        Some(sse_channel_response(rx, request_id, &[]))
                    }
                    Err((status, detail)) => {
                        Some(openai_error(method, status, "upstream_error", &detail))
                    }
                };
            }

            let (cand, raw) = match request_blocking_candidate(
                routes,
                &candidates,
                BlockingKind::Completion,
                build,
            )
            .await
            {
                Ok(reply) => reply,
                Err((status, detail)) => {
                    return Some(openai_error(method, status, "upstream_error", &detail))
                }
            };
            let raw_usage = raw.get("usage").cloned().unwrap_or(Value::Null);
            let (mut response_json, total_tokens) = if is_responses_protocol(&cand.target.protocol)
            {
                let total = raw["usage"]["total_tokens"].as_u64().unwrap_or_else(|| {
                    raw["usage"]["input_tokens"]
                        .as_u64()
                        .unwrap_or(0)
                        .saturating_add(raw["usage"]["output_tokens"].as_u64().unwrap_or(0))
                });
                (raw, total)
            } else if is_anthropic_protocol(&cand.target.protocol) {
                let (openai_val, _) = anthropic_response_to_openai(&raw, &cand.target.model_id);
                openai_chat_to_responses_object(&openai_val, &resp_id, &cand.target.model_id)
            } else {
                openai_chat_to_responses_object(&raw, &resp_id, &cand.target.model_id)
            };
            if let Some(ref pid) = prev_response_id {
                if let Some(rmap) = response_json.as_object_mut() {
                    rmap.insert("previous_response_id".into(), Value::String(pid.clone()));
                }
            }
            if should_store {
                let stored_id = response_json
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or(&resp_id)
                    .to_owned();
                persist_stored_response(routes, owner_id, &stored_id, &response_json, &messages)
                    .await;
            }
            let mut sample = super::usage::ApiKeyUsageSample::from_raw_usage(&raw_usage);
            if sample.total_tokens == 0 {
                sample.total_tokens = total_tokens;
            }
            routing::record_api_key_usage(
                routes.config_dir(),
                Arc::clone(&routes.rate_limiter),
                ctx.key_id.clone(),
                cand.provider_id.clone(),
                cand.target.model_id.clone(),
                sample,
            );
            Some(raw_json_response(method, StatusCode::OK, &response_json))
        }
        CompatRoute::Embeddings => {
            if obj.get("input").is_none() {
                return Some(openai_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "input is required",
                ));
            }
            let req_model = obj.get("model").and_then(Value::as_str);
            let (creator_id, preferred_provider, allow_cross_model_fallback) =
                extract_routing_hints(&obj, headers);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
                allow_cross_model_fallback,
                "embedding",
            )
            .await
            {
                Ok(c) => c,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "service_unavailable",
                        &msg,
                    ))
                }
            };
            let build = |cand: &routing::CompatCandidate| {
                let target = &cand.target;
                let mut req_obj = obj.clone();
                req_obj.insert("model".to_owned(), Value::String(target.wire_model.clone()));
                let mut hdrs = vec![("Content-Type".to_owned(), "application/json".to_owned())];
                for (k, v) in &target.extra_headers {
                    hdrs.push((k.clone(), v.clone()));
                }
                if !target.api_key.is_empty()
                    && !hdrs
                        .iter()
                        .any(|(name, _)| name.eq_ignore_ascii_case("authorization"))
                {
                    hdrs.push((
                        "Authorization".to_owned(),
                        format!("Bearer {}", target.api_key),
                    ));
                }
                let url = if target.base_url.ends_with("/embeddings") {
                    target.base_url.clone()
                } else {
                    format!("{}/embeddings", target.base_url.trim_end_matches('/'))
                };
                let req_bytes =
                    serde_json::to_vec(&Value::Object(req_obj)).unwrap_or_else(|_| b"{}".to_vec());
                (url, hdrs, req_bytes)
            };
            let (cand, raw) = match request_blocking_candidate(
                routes,
                &candidates,
                BlockingKind::Embedding,
                build,
            )
            .await
            {
                Ok(reply) => reply,
                Err((status, detail)) => {
                    return Some(openai_error(method, status, "upstream_error", &detail))
                }
            };
            let tokens = raw["usage"]["total_tokens"]
                .as_u64()
                .or_else(|| raw["usage"]["prompt_tokens"].as_u64())
                .unwrap_or(0);
            let mut sample = super::usage::ApiKeyUsageSample::from_raw_usage(
                raw.get("usage").unwrap_or(&Value::Null),
            );
            if sample.total_tokens == 0 {
                sample.total_tokens = tokens;
            }
            routing::record_api_key_usage(
                routes.config_dir(),
                Arc::clone(&routes.rate_limiter),
                ctx.key_id.clone(),
                cand.provider_id.clone(),
                cand.target.model_id.clone(),
                sample,
            );
            Some(raw_json_response(method, StatusCode::OK, &raw))
        }
        CompatRoute::CountTokens => {
            let Some(messages) = obj.get("messages").and_then(Value::as_array) else {
                return Some(anthropic_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "messages is required",
                ));
            };
            let mut total: u64 = 0;
            if let Some(sys) = obj.get("system") {
                total += estimate_tokens_from_value(sys);
            }
            if let Some(tools) = obj.get("tools") {
                total += estimate_tokens_from_value(tools);
            }
            for m in messages {
                total += estimate_tokens_from_value(m);
            }
            Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "input_tokens": total }),
            ))
        }
        CompatRoute::Messages => {
            let Some(messages) = obj.get("messages").and_then(Value::as_array) else {
                return Some(anthropic_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "messages is required",
                ));
            };
            if messages.is_empty() {
                return Some(anthropic_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "messages must be non-empty",
                ));
            }
            let req_model = obj.get("model").and_then(Value::as_str);
            let (creator_id, preferred_provider, allow_cross_model_fallback) =
                extract_routing_hints(&obj, headers);
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
                allow_cross_model_fallback,
                "chat",
            )
            .await
            {
                Ok(c) => c,
                Err(msg) => {
                    return Some(anthropic_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "overloaded_error",
                        &msg,
                    ))
                }
            };
            let opts = UpstreamChatOptions {
                system_value: obj.get("system"),
                temperature: obj.get("temperature").and_then(Value::as_f64),
                max_tokens: obj.get("max_tokens").and_then(Value::as_u64),
                max_completion_tokens: obj.get("max_completion_tokens").and_then(Value::as_u64),
                top_p: obj.get("top_p").and_then(Value::as_f64),
                top_k: obj.get("top_k").and_then(Value::as_u64),
                stop: obj.get("stop_sequences").or_else(|| obj.get("stop")),
                tools: obj.get("tools"),
                tool_choice: obj.get("tool_choice"),
                parallel_tool_calls: obj.get("parallel_tool_calls").and_then(Value::as_bool),
                reasoning_effort: obj.get("reasoning_effort").and_then(Value::as_str),
                thinking: obj.get("thinking"),
                metadata: obj.get("metadata"),
                service_tier: obj.get("service_tier").and_then(Value::as_str),
                anthropic_beta: headers.get("anthropic-beta").and_then(|v| v.to_str().ok()),
                opencode_session: headers
                    .get("x-opencode-session")
                    .and_then(|v| v.to_str().ok()),
                mt_session_id: headers.get("mt-session-id").and_then(|v| v.to_str().ok()),
                input_is_anthropic: true,
                ..UpstreamChatOptions::default()
            };
            let msg_id = format!("msg_{}", random_hex(12).unwrap_or_else(|_| "0".to_owned()));

            let build = |cand: &routing::CompatCandidate| {
                build_upstream_chat_request_with_options(&cand.target, messages, stream, &opts)
            };
            if stream {
                return match open_streaming_candidate_with_failover(routes, &candidates, build)
                    .await
                {
                    Ok((chosen_idx, opened)) => {
                        let cand = &candidates[chosen_idx];
                        let (tx, rx) = mpsc::channel::<Bytes>(64);
                        let cb = usage_callback(
                            routes,
                            ctx,
                            cand.provider_id.clone(),
                            cand.target.model_id.clone(),
                        );
                        crate::spawn_task(sse::relay_opened(
                            sse::Dialect::Anthropic,
                            sse::Dialect::from_provider(&cand.target.protocol),
                            msg_id,
                            cand.target.model_id.clone(),
                            opened,
                            tx,
                            Some(cb),
                            None,
                        ));
                        Some(sse_channel_response(rx, request_id, &[]))
                    }
                    Err((status, detail)) => {
                        Some(anthropic_error(method, status, "api_error", &detail))
                    }
                };
            }

            let (cand, raw) = match request_blocking_candidate(
                routes,
                &candidates,
                BlockingKind::Completion,
                build,
            )
            .await
            {
                Ok(reply) => reply,
                Err((status, detail)) => {
                    return Some(anthropic_error(method, status, "api_error", &detail))
                }
            };
            let raw_usage = raw.get("usage").cloned().unwrap_or(Value::Null);
            let (response_json, total_tokens) = if is_anthropic_protocol(&cand.target.protocol)
                && raw.get("content").is_some()
            {
                let total = raw["usage"]["input_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_add(raw["usage"]["output_tokens"].as_u64().unwrap_or(0));
                (raw, total)
            } else if is_responses_protocol(&cand.target.protocol) {
                let openai_val = crate::llm_wire::responses_inbound::responses_response_to_openai(
                    &raw,
                    &HashMap::new(),
                    false,
                    &HashSet::new(),
                );
                openai_response_to_anthropic(&openai_val, &msg_id, &cand.target.model_id)
            } else {
                openai_response_to_anthropic(&raw, &msg_id, &cand.target.model_id)
            };
            let mut sample = super::usage::ApiKeyUsageSample::from_raw_usage(&raw_usage);
            if sample.total_tokens == 0 {
                sample.total_tokens = total_tokens;
            }
            routing::record_api_key_usage(
                routes.config_dir(),
                Arc::clone(&routes.rate_limiter),
                ctx.key_id.clone(),
                cand.provider_id.clone(),
                cand.target.model_id.clone(),
                sample,
            );
            Some(raw_json_response(method, StatusCode::OK, &response_json))
        }
        CompatRoute::GetResponse(response_id) => {
            match load_stored_response(routes, owner_id, &response_id).await {
                Ok(Some(rec)) => {
                    let resp_obj = rec.get("response").cloned().unwrap_or(Value::Null);
                    Some(raw_json_response(method, StatusCode::OK, &resp_obj))
                }
                Ok(None) => Some(openai_error(
                    method,
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    &format!("Response '{response_id}' not found"),
                )),
                Err(msg) => Some(openai_error(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    &msg,
                )),
            }
        }
        CompatRoute::DeleteResponse(response_id) => {
            match load_stored_response(routes, owner_id, &response_id).await {
                Ok(Some(_)) => {
                    let mut payload = Map::new();
                    payload.insert(
                        "namespace".into(),
                        Value::String(COMPAT_RESPONSES_NAMESPACE.to_owned()),
                    );
                    payload.insert(
                        "key".into(),
                        Value::String(response_record_key(owner_id, &response_id)),
                    );
                    payload.insert("user_id".into(), Value::from(owner_id));
                    if let Err(err) = routes
                        .command(
                            "record.delete",
                            payload,
                            Some(compat_response_command_id(
                                "compat.response.delete",
                                owner_id,
                                &response_id,
                            )),
                        )
                        .await
                    {
                        return Some(openai_error(
                            method,
                            StatusCode::SERVICE_UNAVAILABLE,
                            "server_error",
                            &err.message,
                        ));
                    }
                    Some(raw_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "id": response_id,
                            "object": "response",
                            "deleted": true,
                        }),
                    ))
                }
                Ok(None) => Some(openai_error(
                    method,
                    StatusCode::NOT_FOUND,
                    "invalid_request_error",
                    &format!("Response '{response_id}' not found"),
                )),
                Err(msg) => Some(openai_error(
                    method,
                    StatusCode::SERVICE_UNAVAILABLE,
                    "server_error",
                    &msg,
                )),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::collections::BTreeSet;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct CompatTestStore {
        doc: Value,
        records: Mutex<HashMap<(String, String), Value>>,
    }

    impl ApiStoragePort for CompatTestStore {
        fn query(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            match operation {
                "model_routing.get" => Ok(json!({ "document": self.doc, "revision": 1 })),
                "record.get" => {
                    let ns = payload
                        .get("namespace")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let key = payload
                        .get("key")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let guard = self.records.lock().unwrap();
                    if let Some(val) = guard.get(&(ns.clone(), key.clone())) {
                        return Ok(
                            json!({ "namespace": ns, "key": key, "value": val, "version": 1 }),
                        );
                    }
                    Ok(Value::Null)
                }
                _ => Ok(json!({})),
            }
        }

        fn command(
            &self,
            operation: &str,
            payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            let ns = payload
                .get("namespace")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            let key = payload
                .get("key")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if operation == "record.put" {
                let val = payload.get("value").cloned().unwrap_or(Value::Null);
                self.records.lock().unwrap().insert((ns, key), val);
            } else if operation == "record.delete" {
                self.records.lock().unwrap().remove(&(ns, key));
            }
            Ok(json!({ "ok": true }))
        }
    }

    async fn spawn_mock_llm(
        handler: impl Fn(String) -> (u16, &'static str, Vec<u8>) + Send + Sync + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let (status, ct, body) = h(raw);
                    let reason = match status {
                        200 => "OK",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    fn dual_route_doc(primary_url: &str, backup_url: &str) -> Value {
        json!({
            "contract_version": "tofu.model-routing/v2",
            "creators": [
                { "creator_id": "openai", "name": "OpenAI" }
            ],
            "models": [{
                "creator_id": "openai",
                "model_id": "gpt-test",
                "capabilities": ["text"],
                "context_window": 128000,
                "quality_rank": 90
            }],
            "providers": [
                { "provider_id": "prov_a", "name": "Primary", "scope": "public" },
                { "provider_id": "prov_b", "name": "Backup", "scope": "public" }
            ],
            "provider_accesses": [
                { "provider_access_id": "acc_a", "provider_id": "prov_a", "enabled": true },
                { "provider_access_id": "acc_b", "provider_id": "prov_b", "enabled": true }
            ],
            "connections": [
                { "connection_id": "conn_a", "provider_access_id": "acc_a", "base_url": primary_url, "protocol": "openai", "enabled": true, "priority": 1 },
                { "connection_id": "conn_b", "provider_access_id": "acc_b", "base_url": backup_url, "protocol": "openai", "enabled": true, "priority": 2 }
            ],
            "credentials": [
                {
                    "credential_id": "cred_a",
                    "provider_access_id": "acc_a",
                    "kind": "local_identity",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["conn_a"],
                        "models": [{ "creator_id": "openai", "model_id": "gpt-test" }]
                    }
                },
                {
                    "credential_id": "cred_b",
                    "provider_access_id": "acc_b",
                    "kind": "local_identity",
                    "enabled": true,
                    "authorization": {
                        "connection_ids": ["conn_b"],
                        "models": [{ "creator_id": "openai", "model_id": "gpt-test" }]
                    }
                }
            ],
            "offerings": [
                {
                    "offering_id": "off_a",
                    "provider_access_id": "acc_a",
                    "identity_state": "confirmed",
                    "model": { "creator_id": "openai", "model_id": "gpt-test" },
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 1
                },
                {
                    "offering_id": "off_b",
                    "provider_access_id": "acc_b",
                    "identity_state": "confirmed",
                    "model": { "creator_id": "openai", "model_id": "gpt-test" },
                    "capabilities": ["text"],
                    "context_window": 128000,
                    "enabled": true,
                    "stale": false,
                    "priority": 2
                }
            ],
            "deployments": [
                { "deployment_id": "dep_a", "offering_id": "off_a", "connection_id": "conn_a", "wire_model_id": "gpt-test", "priority": 1 },
                { "deployment_id": "dep_b", "offering_id": "off_b", "connection_id": "conn_b", "wire_model_id": "gpt-test", "priority": 2 }
            ],
            "revocation_history": []
        })
    }

    fn chat_ctx(owner_id: i64) -> AuthContext {
        AuthContext {
            key_id: format!("pat-{owner_id}"),
            name: format!("u{owner_id}"),
            scopes: BTreeSet::from(["chat".to_owned()]),
            rate_limit_rpm: 0,
            rate_limit_tpd: 0,
            via_open_mode: false,
            owner_user_id: Some(owner_id),
            account_user_id: String::new(),
            tenant_id: None,
        }
    }

    #[tokio::test]
    async fn recognized_routes_check_owner_and_scope_before_parsing_the_body() {
        let routes = NativeRoutes::with_store(Arc::new(CompatTestStore {
            doc: Value::Null,
            records: Mutex::default(),
        }));
        let mut denied = chat_ctx(1);
        denied.scopes.clear();
        for (method, path) in [
            (Method::GET, "/v1/models"),
            (Method::HEAD, "/v1/responses/r1"),
            (Method::DELETE, "/v1/responses/r1"),
            (Method::POST, "/v1/chat/completions"),
            (Method::POST, "/v1/messages"),
            (Method::POST, "/v1/messages/count_tokens"),
            (Method::POST, "/v1/embeddings"),
            (Method::POST, "/v1/responses"),
        ] {
            assert_eq!(
                claims_mutation(&method, path),
                matches!(method, Method::POST | Method::DELETE)
            );
            for (auth, expected) in [
                (None, StatusCode::UNAUTHORIZED),
                (Some(&chat_ctx(0)), StatusCode::UNAUTHORIZED),
                (Some(&denied), StatusCode::FORBIDDEN),
            ] {
                let response = handle(
                    &routes,
                    &method,
                    path,
                    &HeaderMap::new(),
                    b"{",
                    auth,
                    "auth",
                )
                .await
                .unwrap();
                assert_eq!(response.status(), expected, "{path}");
                if method != Method::HEAD {
                    let bytes = response.into_body().collect().await.unwrap().to_bytes();
                    let error: Value = serde_json::from_slice(&bytes).unwrap();
                    assert_eq!(error["type"] == "error", path.starts_with("/v1/messages"));
                }
            }
        }
        for path in ["/v1/unknown", "/v1/responses/a%2Fb"] {
            assert!(handle(
                &routes,
                &Method::DELETE,
                path,
                &HeaderMap::new(),
                &[],
                None,
                "unknown"
            )
            .await
            .is_none());
            assert!(!claims_mutation(&Method::DELETE, path));
        }
    }

    #[tokio::test]
    async fn blocking_routes_stop_on_invalid_input_and_retry_incomplete_completions() {
        for path in [
            "/v1/chat/completions",
            "/v1/messages",
            "/v1/responses",
            "/v1/embeddings",
        ] {
            for status in [422, 200] {
                let primary = spawn_mock_llm(move |_| {
                    if status == 200 && path == "/v1/embeddings" {
                        return (
                            200,
                            "application/json",
                            br#"{"data":[{"embedding":[1.0]}]}"#.to_vec(),
                        );
                    }
                    (
                        status,
                        "application/json",
                        br#"{"error":{"message":"invalid input"}}"#.to_vec(),
                    )
                })
                .await;
                let backup_hits = Arc::new(AtomicUsize::new(0));
                let hits = backup_hits.clone();
                let backup = spawn_mock_llm(move |_| {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (200, "application/json", br#"{"choices":[{"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}]}"#.to_vec())
                }).await;
                let mut doc = dual_route_doc(&primary, &backup);
                if path == "/v1/embeddings" {
                    doc["models"][0]["capabilities"] = json!(["embedding"]);
                    for offering in doc["offerings"].as_array_mut().unwrap() {
                        offering["capabilities"] = json!(["embedding"]);
                    }
                }
                let tmp = tempfile::tempdir().unwrap();
                let routes = NativeRoutes::with_store(Arc::new(CompatTestStore {
                    doc,
                    records: Mutex::default(),
                }))
                .with_data_dir(tmp.path());
                let mut headers = HeaderMap::new();
                headers.insert("content-type", "application/json".parse().unwrap());
                let body = serde_json::to_vec(&json!({
                    "model": "gpt-test", "input": "hi", "max_tokens": 10,
                    "messages": [{"role": "user", "content": "hi"}]
                }))
                .unwrap();
                let response = handle(
                    &routes,
                    &Method::POST,
                    path,
                    &headers,
                    &body,
                    Some(&chat_ctx(1)),
                    "blocking",
                )
                .await
                .unwrap();
                assert_eq!(response.status().as_u16(), status, "{path}");
                let retry = status == 200 && path != "/v1/embeddings";
                assert_eq!(
                    backup_hits.load(Ordering::SeqCst),
                    usize::from(retry),
                    "{path} {status}"
                );
            }
        }
    }

    #[tokio::test]
    async fn streaming_chat_and_messages_failover_automatically_on_429() {
        let primary_hits = Arc::new(AtomicUsize::new(0));
        let ph = Arc::clone(&primary_hits);
        let primary_url = spawn_mock_llm(move |_req| {
            ph.fetch_add(1, Ordering::SeqCst);
            (
                429,
                "application/json",
                br#"{"error":{"message":"rate limit exceeded"}}"#.to_vec(),
            )
        })
        .await;

        let backup_url = spawn_mock_llm(|_req| {
            let sse = concat!(
                "data: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello from backup\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            (200, "text/event-stream", sse.as_bytes().to_vec())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(CompatTestStore {
            doc: dual_route_doc(&primary_url, &backup_url),
            records: Mutex::new(HashMap::new()),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let owner1 = chat_ctx(1);

        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", "application/json".parse().unwrap());
        let body = serde_json::to_vec(&json!({
            "model": "gpt-test",
            "stream": true,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let resp = handle(
            &routes,
            &Method::POST,
            "/v1/chat/completions",
            &hdrs,
            &body,
            Some(&owner1),
            "req-stream-1",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let text = String::from_utf8(
            resp.into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            text.contains("hello from backup"),
            "expected streamed failover payload, got: {text}"
        );
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);

        // Also verify /v1/messages streaming translates cleanly from healthy backup
        let msg_body = serde_json::to_vec(&json!({
            "model": "gpt-test",
            "max_tokens": 64,
            "stream": true,
            "messages": [{"role": "user", "content": "ping"}]
        }))
        .unwrap();
        let msg_resp = handle(
            &routes,
            &Method::POST,
            "/v1/messages",
            &hdrs,
            &msg_body,
            Some(&owner1),
            "req-stream-2",
        )
        .await
        .unwrap();
        assert_eq!(msg_resp.status(), StatusCode::OK);
        let msg_text = String::from_utf8(
            msg_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(msg_text.contains("hello from backup"));
        assert!(msg_text.contains("message_stop"));
    }

    #[tokio::test]
    async fn responses_stateful_previous_response_id_get_and_delete_are_owner_scoped() {
        let seen_bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sb = Arc::clone(&seen_bodies);
        let upstream_url = spawn_mock_llm(move |raw_req| {
            sb.lock().unwrap().push(raw_req.clone());
            let reply = if raw_req.contains("second turn") {
                "remembered first turn"
            } else {
                "first answer"
            };
            let body = json!({
                "id": "chatcmpl-r1",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-test",
                "choices": [{
                    "index": 0,
                    "message": { "role": "assistant", "content": reply },
                    "finish_reason": "stop"
                }],
                "usage": { "prompt_tokens": 5, "completion_tokens": 3, "total_tokens": 8 }
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(CompatTestStore {
            doc: dual_route_doc(&upstream_url, &upstream_url),
            records: Mutex::new(HashMap::new()),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let owner1 = chat_ctx(1);
        let owner2 = chat_ctx(2);

        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", "application/json".parse().unwrap());

        // Turn 1: POST /v1/responses (default store=true)
        let req1 = serde_json::to_vec(&json!({
            "model": "gpt-test",
            "input": "hello turn one"
        }))
        .unwrap();
        let resp1 = handle(
            &routes,
            &Method::POST,
            "/v1/responses",
            &hdrs,
            &req1,
            Some(&owner1),
            "r1",
        )
        .await
        .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        let v1: Value =
            serde_json::from_slice(&resp1.into_body().collect().await.unwrap().to_bytes()).unwrap();
        let id1 = v1["id"].as_str().unwrap().to_owned();
        assert_eq!(v1["output_text"], "first answer");

        // GET /v1/responses/{id1} -> 200 for owner1, 404 for owner2
        let get_ok = handle(
            &routes,
            &Method::GET,
            &format!("/v1/responses/{id1}"),
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "r-get-1",
        )
        .await
        .unwrap();
        assert_eq!(get_ok.status(), StatusCode::OK);
        let get_v: Value =
            serde_json::from_slice(&get_ok.into_body().collect().await.unwrap().to_bytes())
                .unwrap();
        assert_eq!(get_v["id"], id1);

        let get_other = handle(
            &routes,
            &Method::GET,
            &format!("/v1/responses/{id1}"),
            &HeaderMap::new(),
            &[],
            Some(&owner2),
            "r-get-2",
        )
        .await
        .unwrap();
        assert_eq!(get_other.status(), StatusCode::NOT_FOUND);

        // Turn 2: POST /v1/responses with previous_response_id -> carries turn 1 history!
        let req2 = serde_json::to_vec(&json!({
            "model": "gpt-test",
            "previous_response_id": id1,
            "input": "second turn"
        }))
        .unwrap();
        let resp2 = handle(
            &routes,
            &Method::POST,
            "/v1/responses",
            &hdrs,
            &req2,
            Some(&owner1),
            "r2",
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        let v2: Value =
            serde_json::from_slice(&resp2.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v2["previous_response_id"], id1);
        assert_eq!(v2["output_text"], "remembered first turn");

        {
            let captured = seen_bodies.lock().unwrap();
            assert!(captured[1].contains("hello turn one"));
            assert!(captured[1].contains("first answer"));
            assert!(captured[1].contains("second turn"));
        }

        // DELETE /v1/responses/{id1} -> 200 deleted, then GET -> 404
        let del = handle(
            &routes,
            &Method::DELETE,
            &format!("/v1/responses/{id1}"),
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "r-del",
        )
        .await
        .unwrap();
        assert_eq!(del.status(), StatusCode::OK);
        let after_del = handle(
            &routes,
            &Method::GET,
            &format!("/v1/responses/{id1}"),
            &HeaderMap::new(),
            &[],
            Some(&owner1),
            "r-get-after",
        )
        .await
        .unwrap();
        assert_eq!(after_del.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn compat_llm_fails_over_on_529_and_records_credential_scope_on_quota_429() {
        assert!(is_failover_status(529));
        assert!(is_failover_status(429));
        assert!(is_failover_status(402));

        let primary_hits = Arc::new(AtomicUsize::new(0));
        let ph = Arc::clone(&primary_hits);
        let primary_url = spawn_mock_llm(move |_req| {
            let n = ph.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                (
                    529,
                    "application/json",
                    br#"{"error":{"type":"overloaded_error","message":"overloaded"}}"#.to_vec(),
                )
            } else {
                (
                    429,
                    "application/json",
                    br#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#
                        .to_vec(),
                )
            }
        })
        .await;
        let backup_url = spawn_mock_llm(|_req| {
            let body = json!({
                "id": "chatcmpl-ok",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-test",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok-backup"}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(CompatTestStore {
            doc: dual_route_doc(&primary_url, &backup_url),
            records: Mutex::new(HashMap::new()),
        });
        let routes = NativeRoutes::with_store(store).with_data_dir(tmp.path());
        let owner1 = chat_ctx(1);
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", "application/json".parse().unwrap());
        let body = serde_json::to_vec(&json!({
            "model": "gpt-test",
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let resp = handle(
            &routes,
            &Method::POST,
            "/v1/chat/completions",
            &hdrs,
            &body,
            Some(&owner1),
            "req-529-1",
        )
        .await
        .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);

        // Subsequent request skips cooled primary and hits backup directly.
        let resp2 = handle(
            &routes,
            &Method::POST,
            "/v1/chat/completions",
            &hdrs,
            &body,
            Some(&owner1),
            "req-529-2",
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);

        // Fresh routes: quota-exhausted 429 records a credential-scoped cooldown on `cred_a`
        // (and NOT `cred_b`), then fails over immediately to backup.
        let store_q = Arc::new(CompatTestStore {
            doc: dual_route_doc(&primary_url, &backup_url),
            records: Mutex::new(HashMap::new()),
        });
        let routes_q = NativeRoutes::with_store(store_q).with_data_dir(tmp.path());
        let resp_q = handle(
            &routes_q,
            &Method::POST,
            "/v1/chat/completions",
            &hdrs,
            &body,
            Some(&owner1),
            "req-quota-1",
        )
        .await
        .unwrap();
        assert_eq!(resp_q.status(), StatusCode::OK);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 2);
        let now_s = crate::routes::now_seconds();
        let health = routes_q
            .route_health
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        assert!(health.target_unavailable_for_owner(
            "",
            1,
            &tofu_model_routing::health::HealthTarget::new("credential", "cred_a", ""),
            now_s,
        ));
    }

    #[tokio::test]
    async fn compat_llm_quota_failure_persists_durable_ledger_and_non_streaming_skips_exhausted_scopes(
    ) {
        use tofu_resource_fabric::supply::{
            SupplyHealthLedger, SupplyHealthStatus, SUPPLY_HEALTH_NAMESPACE,
        };
        use tokio::sync::Notify;

        struct VersionedNotifyStore {
            doc: Value,
            records: Mutex<HashMap<(String, String), (u64, Value)>>,
            put_notify: Arc<Notify>,
        }

        impl ApiStoragePort for VersionedNotifyStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "model_routing.get" => Ok(json!({ "document": self.doc, "revision": 1 })),
                    "record.get" => {
                        let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                        let key = payload["key"].as_str().unwrap_or("").to_owned();
                        if let Some((ver, val)) =
                            self.records.lock().unwrap().get(&(ns.clone(), key.clone()))
                        {
                            return Ok(json!({
                                "namespace": ns,
                                "key": key,
                                "value": val,
                                "version": ver,
                            }));
                        }
                        Ok(Value::Null)
                    }
                    _ => Ok(json!({})),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.put" {
                    assert!(command_id.is_some(), "record.put must carry command_id");
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    let expected = payload["expected_version"].as_u64().unwrap_or(0);
                    let mut guard = self.records.lock().unwrap();
                    let current = guard.get(&(ns.clone(), key.clone())).map_or(0, |(v, _)| *v);
                    if expected != current {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            true,
                            None,
                            None,
                        ));
                    }
                    let next_ver = current + 1;
                    guard.insert((ns.clone(), key), (next_ver, payload["value"].clone()));
                    drop(guard);
                    if ns == SUPPLY_HEALTH_NAMESPACE {
                        self.put_notify.notify_waiters();
                    }
                    return Ok(json!({ "ok": true, "version": next_ver }));
                }
                Ok(json!({ "ok": true }))
            }
        }

        let primary_hits = Arc::new(AtomicUsize::new(0));
        let ph = Arc::clone(&primary_hits);
        let primary_url = spawn_mock_llm(move |_req| {
            ph.fetch_add(1, Ordering::SeqCst);
            (
                429,
                "application/json",
                br#"{"error":{"code":"insufficient_quota","message":"quota exhausted"}}"#.to_vec(),
            )
        })
        .await;
        let sibling_hits = Arc::new(AtomicUsize::new(0));
        let sh = Arc::clone(&sibling_hits);
        let sibling_url = spawn_mock_llm(move |_req| {
            sh.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "id": "chatcmpl-sibling",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-sibling",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "sibling"}, "finish_reason": "stop"}],
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;
        let backup_hits = Arc::new(AtomicUsize::new(0));
        let bh = Arc::clone(&backup_hits);
        let backup_url = spawn_mock_llm(move |_req| {
            bh.fetch_add(1, Ordering::SeqCst);
            let body = json!({
                "id": "chatcmpl-backup",
                "object": "chat.completion",
                "created": 1,
                "model": "gpt-test",
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "backup"}, "finish_reason": "stop"}],
            });
            (200, "application/json", serde_json::to_vec(&body).unwrap())
        })
        .await;

        let tmp = tempfile::tempdir().unwrap();
        let put_notify = Arc::new(Notify::new());
        let store = Arc::new(VersionedNotifyStore {
            doc: dual_route_doc(&primary_url, &backup_url),
            records: Mutex::new(HashMap::new()),
            put_notify: Arc::clone(&put_notify),
        });
        let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());
        std::fs::create_dir_all(routes.config_dir()).unwrap();
        let owner1 = chat_ctx(1);
        let mut hdrs = HeaderMap::new();
        hdrs.insert("content-type", "application/json".parse().unwrap());
        let body = serde_json::to_vec(&json!({
            "model": "gpt-test",
            "stream": false,
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();

        let notified = put_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        let resp1 = handle(
            &routes,
            &Method::POST,
            "/v1/chat/completions",
            &hdrs,
            &body,
            Some(&owner1),
            "req-durable-1",
        )
        .await
        .unwrap();
        assert_eq!(resp1.status(), StatusCode::OK);
        assert_eq!(primary_hits.load(Ordering::SeqCst), 1);

        let wait_res = tokio::time::timeout(std::time::Duration::from_millis(500), notified).await;
        assert!(
            wait_res.is_ok(),
            "insufficient_quota must persist a durable SupplyHealthLedger entry off-path"
        );

        let supply_key = (
            SUPPLY_HEALTH_NAMESPACE.to_owned(),
            SupplyHealthLedger::storage_key(1),
        );
        let persisted_val = store
            .records
            .lock()
            .unwrap()
            .get(&supply_key)
            .cloned()
            .expect("ledger row written")
            .1;
        let ledger: SupplyHealthLedger = serde_json::from_value(persisted_val).unwrap();
        let entry = ledger
            .entries
            .get(&SupplyHealthLedger::credential_supply_id(
                "prov_a", "cred_a", "",
            ))
            .expect("cred_a entry in durable ledger");
        assert_eq!(entry.status, SupplyHealthStatus::Exhausted);

        // Fresh NativeRoutes (empty in-memory OwnerRouteHealth) skips cred_a immediately.
        let fresh_routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
            .with_data_dir(tmp.path());
        let resp2 = handle(
            &fresh_routes,
            &Method::POST,
            "/v1/chat/completions",
            &hdrs,
            &body,
            Some(&owner1),
            "req-durable-2",
        )
        .await
        .unwrap();
        assert_eq!(resp2.status(), StatusCode::OK);
        assert_eq!(
            primary_hits.load(Ordering::SeqCst),
            1,
            "fresh NativeRoutes must skip durably exhausted cred_a"
        );

        // Non-streaming blocking loop skips a sibling candidate sharing the same exhausted scope.
        let make_cand =
            |provider: &str, dep: &str, cred: &str, url: &str| routing::CompatCandidate {
                target: crate::routes::http_client::ResolvedProviderTarget {
                    model_id: dep.to_owned(),
                    wire_model: dep.to_owned(),
                    provider_id: provider.to_owned(),
                    base_url: url.to_owned(),
                    protocol: "openai".to_owned(),
                    api_key: String::new(),
                    extra_headers: Vec::new(),
                    paid_chat: None,
                },
                owner_id: 2,
                tenant_id: String::new(),
                provider_id: provider.to_owned(),
                deployment_id: dep.to_owned(),
                connection_id: format!("conn-{dep}"),
                credential_id: cred.to_owned(),
                subscription_account_id: String::new(),
            };
        let candidates = vec![
            make_cand("prov_a", "dep_a1", "cred_shared", &primary_url),
            make_cand("prov_a", "dep_a2", "cred_shared", &sibling_url),
            make_cand("prov_b", "dep_b", "cred_b", &backup_url),
        ];
        let (chosen, _) = request_blocking_candidate(
            &fresh_routes,
            &candidates,
            BlockingKind::Completion,
            |cand| {
                (
                    format!("{}/chat/completions", cand.target.base_url),
                    vec![("content-type".to_owned(), "application/json".to_owned())],
                    b"{}".to_vec(),
                )
            },
        )
        .await
        .expect("blocking loop should fail over to cred_b");
        assert_eq!(chosen.credential_id, "cred_b");
        assert_eq!(
            sibling_hits.load(Ordering::SeqCst),
            0,
            "non-streaming loop must skip sibling candidate on already-exhausted quota scope"
        );
    }

    async fn spawn_mock_llm_with_headers(
        handler: impl Fn(String) -> (u16, &'static str, Vec<(String, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Arc::new(handler);
        crate::spawn_task(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let h = Arc::clone(&handler);
                crate::spawn_task(async move {
                    let mut buf = vec![0u8; 64 * 1024];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let raw = String::from_utf8_lossy(&buf[..n]).into_owned();
                    let (status, ct, extra_headers, body) = h(raw);
                    let reason = match status {
                        200 => "OK",
                        402 => "Payment Required",
                        429 => "Too Many Requests",
                        _ => "Error",
                    };
                    let mut head = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\n",
                        body.len()
                    );
                    for (name, value) in extra_headers {
                        head.push_str(&format!("{name}: {value}\r\n"));
                    }
                    head.push_str("Connection: close\r\n\r\n");
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        format!("http://{addr}/v1")
    }

    #[tokio::test]
    async fn quota_exhausted_blocking_and_streaming_persist_exact_reset_horizon() {
        use tofu_resource_fabric::supply::{
            SupplyHealthLedger, SupplyHealthStatus, SUPPLY_HEALTH_NAMESPACE,
        };
        use tokio::sync::Notify;

        struct ResetNotifyStore {
            doc: Value,
            records: Mutex<HashMap<(String, String), (u64, Value)>>,
            put_notify: Arc<Notify>,
        }

        impl ApiStoragePort for ResetNotifyStore {
            fn query(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                match operation {
                    "model_routing.get" => Ok(json!({ "document": self.doc, "revision": 1 })),
                    "record.get" => {
                        let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                        let key = payload["key"].as_str().unwrap_or("").to_owned();
                        if let Some((ver, val)) =
                            self.records.lock().unwrap().get(&(ns.clone(), key.clone()))
                        {
                            return Ok(json!({
                                "namespace": ns,
                                "key": key,
                                "value": val,
                                "version": ver,
                            }));
                        }
                        Ok(Value::Null)
                    }
                    _ => Ok(json!({})),
                }
            }

            fn command(
                &self,
                operation: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if operation == "record.put" {
                    let ns = payload["namespace"].as_str().unwrap_or("").to_owned();
                    let key = payload["key"].as_str().unwrap_or("").to_owned();
                    let expected = payload["expected_version"].as_u64().unwrap_or(0);
                    let mut guard = self.records.lock().unwrap();
                    let current = guard.get(&(ns.clone(), key.clone())).map_or(0, |(v, _)| *v);
                    if expected != current {
                        return Err(RouteStorageError::new(
                            "database_conflict",
                            "version mismatch",
                            true,
                            None,
                            None,
                        ));
                    }
                    let next_ver = current + 1;
                    guard.insert((ns.clone(), key), (next_ver, payload["value"].clone()));
                    drop(guard);
                    if ns == SUPPLY_HEALTH_NAMESPACE {
                        self.put_notify.notify_waiters();
                    }
                    return Ok(json!({ "ok": true, "version": next_ver }));
                }
                Ok(json!({ "ok": true }))
            }
        }

        let base_secs = (now_millis() / 1000) + 5 * 86_400;
        let fmt_http_date = |secs: i64| {
            chrono::DateTime::from_timestamp(secs, 0)
                .unwrap()
                .format("%a, %d %b %Y %H:%M:%S GMT")
                .to_string()
        };

        let blocking_json_secs = base_secs + 137;
        let blocking_hdr_secs = base_secs + 86_400 + 251;
        let stream_hdr_secs = base_secs + 2 * 86_400 + 389;
        let stream_json_secs = base_secs + 3 * 86_400 + 503;

        let cases: Vec<(
            &str,
            i64,
            bool,
            u16,
            Vec<(String, String)>,
            Vec<u8>,
            i64,
            &str,
        )> = vec![
            (
                "blocking-429-resets-at",
                101,
                false,
                429,
                vec![],
                serde_json::to_vec(&json!({
                    "error": {
                        "code": "insufficient_quota",
                        "message": r#"{"error":{"message":"Monthly token plan exhausted"}}"#,
                        "resets_at": blocking_json_secs,
                    }
                }))
                .unwrap(),
                blocking_json_secs * 1000,
                "Monthly token plan exhausted",
            ),
            (
                "blocking-402-retry-after-date",
                102,
                false,
                402,
                vec![("Retry-After".to_owned(), fmt_http_date(blocking_hdr_secs))],
                Vec::new(),
                blocking_hdr_secs * 1000,
                "insufficient_quota",
            ),
            (
                "streaming-402-retry-after-date",
                103,
                true,
                402,
                vec![("Retry-After".to_owned(), fmt_http_date(stream_hdr_secs))],
                br#"{"error":{"message":"Streaming plan depleted"}}"#.to_vec(),
                stream_hdr_secs * 1000,
                "Streaming plan depleted",
            ),
            (
                "streaming-429-resets-at",
                104,
                true,
                429,
                vec![],
                serde_json::to_vec(&json!({
                    "error": {
                        "code": "insufficient_quota",
                        "message": "Streaming monthly quota reached",
                        "resets_at": stream_json_secs,
                    }
                }))
                .unwrap(),
                stream_json_secs * 1000,
                "Streaming monthly quota reached",
            ),
        ];

        for (
            label,
            owner_id,
            stream,
            status,
            extra_headers,
            err_body,
            expected_ms,
            expected_detail,
        ) in cases
        {
            let primary_url = spawn_mock_llm_with_headers(move |_req| {
                (
                    status,
                    "application/json",
                    extra_headers.clone(),
                    err_body.clone(),
                )
            })
            .await;
            let backup_url = spawn_mock_llm(move |_req| {
                if stream {
                    let sse = concat!(
                        "data: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"hello from backup\"},\"finish_reason\":null}]}\n\n",
                        "data: {\"id\":\"chatcmpl-b\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"gpt-test\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                        "data: [DONE]\n\n"
                    );
                    (200, "text/event-stream", sse.as_bytes().to_vec())
                } else {
                    let body = json!({
                        "id": "chatcmpl-b",
                        "object": "chat.completion",
                        "created": 1,
                        "model": "gpt-test",
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": "backup"}, "finish_reason": "stop"}],
                    });
                    (200, "application/json", serde_json::to_vec(&body).unwrap())
                }
            })
            .await;

            let tmp = tempfile::tempdir().unwrap();
            let put_notify = Arc::new(Notify::new());
            let store = Arc::new(ResetNotifyStore {
                doc: dual_route_doc(&primary_url, &backup_url),
                records: Mutex::new(HashMap::new()),
                put_notify: Arc::clone(&put_notify),
            });
            let routes = NativeRoutes::with_store(Arc::clone(&store) as Arc<dyn ApiStoragePort>)
                .with_data_dir(tmp.path());
            std::fs::create_dir_all(routes.config_dir()).unwrap();
            let owner = chat_ctx(owner_id);
            let mut hdrs = HeaderMap::new();
            hdrs.insert("content-type", "application/json".parse().unwrap());
            let req_body = serde_json::to_vec(&json!({
                "model": "gpt-test",
                "stream": stream,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap();

            let notified = put_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            let resp = handle(
                &routes,
                &Method::POST,
                "/v1/chat/completions",
                &hdrs,
                &req_body,
                Some(&owner),
                label,
            )
            .await
            .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "{label}");
            let payload = resp.into_body().collect().await.unwrap().to_bytes();
            let payload_text = String::from_utf8_lossy(&payload);
            assert!(
                payload_text.contains("backup"),
                "{label}: expected backup failover payload, got {payload_text}"
            );

            let wait_res = tokio::time::timeout(std::time::Duration::from_secs(5), notified).await;
            assert!(wait_res.is_ok(), "{label}: expected ledger write");

            let supply_key = (
                SUPPLY_HEALTH_NAMESPACE.to_owned(),
                SupplyHealthLedger::storage_key(owner_id as u64),
            );
            let persisted_val = store
                .records
                .lock()
                .unwrap()
                .get(&supply_key)
                .cloned()
                .expect("ledger row written")
                .1;
            let ledger: SupplyHealthLedger = serde_json::from_value(persisted_val).unwrap();
            let entry = ledger
                .entries
                .get(&SupplyHealthLedger::credential_supply_id(
                    "prov_a", "cred_a", "",
                ))
                .expect("cred_a entry in durable ledger");
            assert_eq!(entry.status, SupplyHealthStatus::Exhausted, "{label}");
            assert_eq!(entry.cooled_until_ms, Some(expected_ms), "{label}");
            assert_eq!(entry.detail.as_deref(), Some(expected_detail), "{label}");
        }
    }

    #[test]
    fn compat_response_command_ids_preserve_short_and_bound_overflow_or_control() {
        let max_len = crate::routes::wire_helpers::MAX_RECEIPT_COMMAND_ID_BYTES;
        let (_, put_short) = build_stored_response_payload(7, "resp-1", &json!({}), &[]);
        assert_eq!(put_short, "compat.response.put:7:resp-1");
        assert_eq!(
            compat_response_command_id("compat.response.delete", 7, "resp-1"),
            "compat.response.delete:7:resp-1"
        );

        let long_ascii = "r".repeat(220);
        let long_utf8 = "响".repeat(80);
        for val in [long_ascii.as_str(), long_utf8.as_str()] {
            let (_, p7) = build_stored_response_payload(7, val, &json!({}), &[]);
            let (_, p7_again) = build_stored_response_payload(7, val, &json!({}), &[]);
            let (_, p8) = build_stored_response_payload(8, val, &json!({}), &[]);
            let d7 = compat_response_command_id("compat.response.delete", 7, val);
            let d8 = compat_response_command_id("compat.response.delete", 8, val);
            assert_eq!(p7, p7_again);
            assert_ne!(p7, p8);
            assert_ne!(d7, d8);
            assert_ne!(p7, d7);
            for id in [&p7, &p8, &d7, &d8] {
                assert!(id.len() <= max_len, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
        }

        for bad in ["r\r1", "r\n1", "r\x001"] {
            let (_, p) = build_stored_response_payload(7, bad, &json!({}), &[]);
            let d = compat_response_command_id("compat.response.delete", 7, bad);
            for id in [&p, &d] {
                assert!(id.len() <= max_len, "{id:?}");
                assert!(!id.bytes().any(|b| b.is_ascii_control()), "{id:?}");
            }
            assert_ne!(p, d);
        }
    }
}
