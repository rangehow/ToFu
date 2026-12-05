//! Native Rust OpenAI & Anthropic provider-compatible endpoints (`/v1/*`):
//! - `GET`  / `HEAD` `/v1/models`
//! - `POST` `/v1/chat/completions`
//! - `POST` `/v1/embeddings`
//! - `POST` `/v1/messages`
//! - `POST` `/v1/messages/count_tokens`
//!
//! Returns unwrapped provider-native JSON/SSE shapes (NOT `{data, meta}` v4 envelopes),
//! matching `routes/compat_openai.py` and `routes/compat_anthropic.py`.

use crate::auth::AuthContext;
use crate::routes::http_client::{
    request_bytes, resolve_owner_provider_target, sse_channel_response, stream_post_lines,
};
use crate::routes::llm_live::{
    build_upstream_chat_request, extract_completion_parts, parse_blocking_completion,
};
use crate::routes::{
    now_millis, now_seconds, parse_json_body, random_hex, raw_json_response, require_owner_id,
    tenant_id_str, NativeRoutes,
};
use crate::BoxBody;
use bytes::Bytes;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use tokio::sync::mpsc;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/v1/chat/completions"
                | "/v1/embeddings"
                | "/v1/messages"
                | "/v1/messages/count_tokens"
        )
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
        &json!({
            "error": {
                "message": message,
                "type": err_type,
                "param": Value::Null,
                "code": status.as_u16().to_string(),
            }
        }),
    )
}

fn anthropic_error(
    method: &Method,
    status: StatusCode,
    err_type: &str,
    message: &str,
) -> Response<BoxBody> {
    raw_json_response(
        method,
        status,
        &json!({
            "type": "error",
            "error": {
                "type": err_type,
                "message": message,
            }
        }),
    )
}

fn estimate_tokens_from_value(v: &Value) -> u64 {
    let text = match v {
        Value::String(s) => s.len(),
        _ => serde_json::to_string(v).map(|s| s.len()).unwrap_or(0),
    };
    ((text as u64) / 4).max(1)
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
    match (method, path) {
        (&Method::GET | &Method::HEAD, "/v1/models") => {
            let Some(ctx) = principal else {
                return Some(openai_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(openai_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            if !ctx.has_scope("chat") {
                return Some(openai_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "Missing required scope: chat",
                ));
            }
            let mut payload = Map::new();
            payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
            payload.insert(
                "tenant_id".to_owned(),
                Value::String(tenant_id_str(Some(ctx))),
            );
            let mut models = Vec::new();
            if let Ok(Value::Object(row)) = routes.query("model_routing.get", payload).await {
                if let Some(offerings) = row
                    .get("document")
                    .and_then(Value::as_object)
                    .and_then(|d| d.get("offerings"))
                    .and_then(Value::as_array)
                {
                    let mut seen = std::collections::HashSet::new();
                    for item in offerings.iter().filter_map(Value::as_object) {
                        if item.get("enabled").and_then(Value::as_bool) == Some(false) {
                            continue;
                        }
                        let id = item
                            .get("model_id")
                            .or_else(|| item.get("wire_model"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let owner = item
                            .get("provider_id")
                            .and_then(Value::as_str)
                            .unwrap_or("tofu");
                        if !id.is_empty() && seen.insert(id.to_owned()) {
                            models.push(json!({
                                "id": id,
                                "object": "model",
                                "created": 0,
                                "owned_by": owner,
                            }));
                        }
                    }
                }
            }
            Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "object": "list", "data": models }),
            ))
        }
        (&Method::POST, "/v1/chat/completions") => {
            let Some(ctx) = principal else {
                return Some(openai_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(openai_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            if !ctx.has_scope("chat") {
                return Some(openai_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "Missing required scope: chat",
                ));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        &msg,
                    ))
                }
            };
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
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let tenant = tenant_id_str(Some(ctx));
            let target = match resolve_owner_provider_target(
                routes, owner_id, &tenant, req_model, None, "chat",
            )
            .await
            {
                Ok(t) => t,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "service_unavailable",
                        &msg,
                    ))
                }
            };
            let (url, hdrs, req_bytes) = build_upstream_chat_request(
                &target,
                messages,
                None,
                stream,
                obj.get("temperature").and_then(Value::as_f64),
                obj.get("max_tokens").and_then(Value::as_u64),
                obj.get("tools"),
            );
            if stream {
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                let model_id = target.model_id.clone();
                let cid = format!(
                    "chatcmpl-{}",
                    random_hex(8).unwrap_or_else(|_| "0".to_owned())
                );
                let protocol = target.protocol.clone();
                tokio::spawn(async move {
                    let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
                    let fut = tokio::spawn(async move {
                        stream_post_lines(&url, &hdrs, req_bytes, 180, line_tx).await
                    });
                    while let Some(line) = line_rx.recv().await {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed.starts_with(':') {
                            continue;
                        }
                        if let Some(rest) = trimmed.strip_prefix("data:") {
                            let d = rest.trim();
                            if d == "[DONE]" {
                                continue;
                            }
                            if protocol == "anthropic" {
                                if let Ok(v) = serde_json::from_str::<Value>(d) {
                                    if v.get("type").and_then(Value::as_str)
                                        == Some("content_block_delta")
                                    {
                                        if let Some(txt) = v
                                            .get("delta")
                                            .and_then(|x| x.get("text"))
                                            .and_then(Value::as_str)
                                        {
                                            let chunk = json!({
                                                "id": cid,
                                                "object": "chat.completion.chunk",
                                                "created": now_seconds() as i64,
                                                "model": model_id,
                                                "choices": [{"index": 0, "delta": {"content": txt}, "finish_reason": Value::Null}],
                                            });
                                            let _ = tx
                                                .send(Bytes::from(format!("data: {chunk}\n\n")))
                                                .await;
                                        }
                                    }
                                }
                            } else if tx
                                .send(Bytes::from(format!("data: {d}\n\n")))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    let _ = fut.await;
                    let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
                });
                return Some(sse_channel_response(rx, request_id, &[]));
            }
            match request_bytes(
                "POST",
                &url,
                &hdrs,
                Some(req_bytes),
                180,
                false,
                16 * 1024 * 1024,
            )
            .await
            {
                Ok(r) if (200..300).contains(&r.status) => {
                    let raw = match parse_blocking_completion(&target.protocol, &r.body) {
                        Ok(completion) => completion,
                        Err(detail) => {
                            return Some(openai_error(
                                method, StatusCode::BAD_GATEWAY, "upstream_error", detail,
                            ));
                        }
                    };
                    if target.protocol != "anthropic" && raw.get("choices").is_some() {
                        return Some(raw_json_response(method, StatusCode::OK, &raw));
                    }
                    let (content, usage, finish) =
                        extract_completion_parts(&target.protocol, &raw, &target.model_id);
                    Some(raw_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "id": format!("chatcmpl-{}", now_millis()),
                            "object": "chat.completion",
                            "created": now_seconds() as i64,
                            "model": target.model_id,
                            "choices": [{
                                "index": 0,
                                "message": {"role": "assistant", "content": content},
                                "finish_reason": finish,
                            }],
                            "usage": usage,
                        }),
                    ))
                }
                Ok(r) => Some(openai_error(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    &format!("Upstream HTTP {}", r.status),
                )),
                Err(e) => Some(openai_error(
                    method,
                    if e.timed_out {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::BAD_GATEWAY
                    },
                    "upstream_error",
                    &e.detail,
                )),
            }
        }
        (&Method::POST, "/v1/embeddings") => {
            let Some(ctx) = principal else {
                return Some(openai_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(openai_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            if !ctx.has_scope("chat") {
                return Some(openai_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "Missing required scope: chat",
                ));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        &msg,
                    ))
                }
            };
            if obj.get("input").is_none() {
                return Some(openai_error(
                    method,
                    StatusCode::BAD_REQUEST,
                    "invalid_request_error",
                    "input is required",
                ));
            }
            let req_model = obj.get("model").and_then(Value::as_str);
            let tenant = tenant_id_str(Some(ctx));
            let target = match resolve_owner_provider_target(
                routes,
                owner_id,
                &tenant,
                req_model,
                None,
                "embedding",
            )
            .await
            {
                Ok(t) => t,
                Err(msg) => {
                    return Some(openai_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "service_unavailable",
                        &msg,
                    ))
                }
            };
            let mut req_obj = obj.clone();
            req_obj.insert("model".to_owned(), Value::String(target.wire_model.clone()));
            let mut hdrs = vec![("Content-Type".to_owned(), "application/json".to_owned())];
            if !target.api_key.is_empty() {
                hdrs.push((
                    "Authorization".to_owned(),
                    format!("Bearer {}", target.api_key),
                ));
            }
            let url = if target.base_url.ends_with("/embeddings") {
                target.base_url.clone()
            } else {
                format!("{}/embeddings", target.base_url)
            };
            let req_bytes =
                serde_json::to_vec(&Value::Object(req_obj)).unwrap_or_else(|_| b"{}".to_vec());
            match request_bytes(
                "POST",
                &url,
                &hdrs,
                Some(req_bytes),
                60,
                false,
                16 * 1024 * 1024,
            )
            .await
            {
                Ok(r) if (200..300).contains(&r.status) => {
                    let raw: Value = serde_json::from_slice(&r.body).unwrap_or_else(|_| json!({}));
                    Some(raw_json_response(method, StatusCode::OK, &raw))
                }
                Ok(r) => Some(openai_error(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "upstream_error",
                    &format!("Upstream HTTP {}", r.status),
                )),
                Err(e) => Some(openai_error(
                    method,
                    if e.timed_out {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::BAD_GATEWAY
                    },
                    "upstream_error",
                    &e.detail,
                )),
            }
        }
        (&Method::POST, "/v1/messages/count_tokens") => {
            let Some(ctx) = principal else {
                return Some(anthropic_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            if require_owner_id(Some(ctx)).is_none() {
                return Some(anthropic_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            }
            if !ctx.has_scope("chat") {
                return Some(anthropic_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "Missing required scope: chat",
                ));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => {
                    return Some(anthropic_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        &msg,
                    ))
                }
            };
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
            for m in messages {
                total += estimate_tokens_from_value(m);
            }
            Some(raw_json_response(
                method,
                StatusCode::OK,
                &json!({ "input_tokens": total }),
            ))
        }
        (&Method::POST, "/v1/messages") => {
            let Some(ctx) = principal else {
                return Some(anthropic_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            let Some(owner_id) = require_owner_id(Some(ctx)) else {
                return Some(anthropic_error(
                    method,
                    StatusCode::UNAUTHORIZED,
                    "authentication_error",
                    "Authentication required",
                ));
            };
            if !ctx.has_scope("chat") {
                return Some(anthropic_error(
                    method,
                    StatusCode::FORBIDDEN,
                    "permission_error",
                    "Missing required scope: chat",
                ));
            }
            let obj = match parse_json_body(body, headers, true, false, None) {
                Ok(m) => m,
                Err(msg) => {
                    return Some(anthropic_error(
                        method,
                        StatusCode::BAD_REQUEST,
                        "invalid_request_error",
                        &msg,
                    ))
                }
            };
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
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let system_str = obj.get("system").and_then(Value::as_str);
            let max_tokens = obj.get("max_tokens").and_then(Value::as_u64);
            let temperature = obj.get("temperature").and_then(Value::as_f64);
            let tenant = tenant_id_str(Some(ctx));
            let target = match resolve_owner_provider_target(
                routes, owner_id, &tenant, req_model, None, "chat",
            )
            .await
            {
                Ok(t) => t,
                Err(msg) => {
                    return Some(anthropic_error(
                        method,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "overloaded_error",
                        &msg,
                    ))
                }
            };
            let (url, hdrs, req_bytes) = build_upstream_chat_request(
                &target,
                messages,
                system_str,
                stream,
                temperature,
                max_tokens,
                obj.get("tools"),
            );
            let msg_id = format!("msg_{}", random_hex(12).unwrap_or_else(|_| "0".to_owned()));
            if stream {
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                let model_id = target.model_id.clone();
                let protocol = target.protocol.clone();
                tokio::spawn(async move {
                    let start = json!({
                        "type": "message_start",
                        "message": {
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "content": [],
                            "model": model_id,
                            "stop_reason": Value::Null,
                            "usage": {"input_tokens": 0, "output_tokens": 0},
                        }
                    });
                    let _ = tx
                        .send(Bytes::from(format!(
                            "event: message_start\ndata: {start}\n\n"
                        )))
                        .await;
                    let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
                    let fut = tokio::spawn(async move {
                        stream_post_lines(&url, &hdrs, req_bytes, 180, line_tx).await
                    });
                    while let Some(line) = line_rx.recv().await {
                        let trimmed = line.trim();
                        if trimmed.is_empty() || trimmed.starts_with(':') {
                            continue;
                        }
                        if protocol == "anthropic" {
                            if trimmed.starts_with("data:") {
                                let _ = tx.send(Bytes::from(format!("{trimmed}\n\n"))).await;
                            }
                        } else if let Some(rest) = trimmed.strip_prefix("data:") {
                            let d = rest.trim();
                            if d == "[DONE]" {
                                continue;
                            }
                            if let Ok(v) = serde_json::from_str::<Value>(d) {
                                if let Some(txt) = v
                                    .get("choices")
                                    .and_then(Value::as_array)
                                    .and_then(|a| a.first())
                                    .and_then(|c| c.get("delta"))
                                    .and_then(|dl| dl.get("content"))
                                    .and_then(Value::as_str)
                                {
                                    let ev = json!({
                                        "type": "content_block_delta",
                                        "index": 0,
                                        "delta": {"type": "text_delta", "text": txt},
                                    });
                                    let _ = tx
                                        .send(Bytes::from(format!(
                                            "event: content_block_delta\ndata: {ev}\n\n"
                                        )))
                                        .await;
                                }
                            }
                        }
                    }
                    let _ = fut.await;
                    let _ = tx
                        .send(Bytes::from_static(
                            b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
                        ))
                        .await;
                });
                return Some(sse_channel_response(rx, request_id, &[]));
            }
            match request_bytes(
                "POST",
                &url,
                &hdrs,
                Some(req_bytes),
                180,
                false,
                16 * 1024 * 1024,
            )
            .await
            {
                Ok(r) if (200..300).contains(&r.status) => {
                    let raw = match parse_blocking_completion(&target.protocol, &r.body) {
                        Ok(completion) => completion,
                        Err(detail) => {
                            return Some(anthropic_error(
                                method, StatusCode::BAD_GATEWAY, "api_error", detail,
                            ));
                        }
                    };
                    if target.protocol == "anthropic" && raw.get("content").is_some() {
                        return Some(raw_json_response(method, StatusCode::OK, &raw));
                    }
                    let (content, usage, finish) =
                        extract_completion_parts(&target.protocol, &raw, &target.model_id);
                    let in_tok = usage
                        .get("prompt_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let out_tok = usage
                        .get("completion_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    Some(raw_json_response(
                        method,
                        StatusCode::OK,
                        &json!({
                            "id": msg_id,
                            "type": "message",
                            "role": "assistant",
                            "model": target.model_id,
                            "content": [{"type": "text", "text": content}],
                            "stop_reason": if finish == "length" { "max_tokens" } else { "end_turn" },
                            "stop_sequence": Value::Null,
                            "usage": {"input_tokens": in_tok, "output_tokens": out_tok},
                        }),
                    ))
                }
                Ok(r) => Some(anthropic_error(
                    method,
                    StatusCode::BAD_GATEWAY,
                    "api_error",
                    &format!("Upstream HTTP {}", r.status),
                )),
                Err(e) => Some(anthropic_error(
                    method,
                    if e.timed_out {
                        StatusCode::GATEWAY_TIMEOUT
                    } else {
                        StatusCode::BAD_GATEWAY
                    },
                    "api_error",
                    &e.detail,
                )),
            }
        }
        _ => None,
    }
}
