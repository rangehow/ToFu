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
use crate::routes::http_client::{request_bytes, sse_channel_response};
use crate::routes::llm_live::{
    apply_session_affinity_headers, build_upstream_chat_request_with_options,
    is_anthropic_protocol, is_responses_protocol, parse_blocking_completion, UpstreamChatOptions,
};
use crate::routes::{
    now_millis, now_seconds, parse_json_body, random_hex, raw_json_response, require_owner_id,
    tenant_id_str, NativeRoutes,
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

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/v1/chat/completions"
                | "/v1/embeddings"
                | "/v1/messages"
                | "/v1/messages/count_tokens"
                | "/v1/responses"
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

fn extract_routing_hints(obj: &Map<String, Value>) -> (Option<&str>, Option<&str>) {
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
    (creator_id, preferred_provider)
}

fn extract_upstream_error_detail(status: u16, body: &[u8]) -> String {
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
        401 | 402 | 403 | 404 | 408 | 429 | 500 | 502 | 503 | 504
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
    model_id: String,
) -> Arc<dyn Fn(u64) + Send + Sync> {
    let config_dir = routes.config_dir();
    let limiter = Arc::clone(&routes.rate_limiter);
    let key_id = ctx.key_id.clone();
    Arc::new(move |tokens| {
        routing::record_api_key_usage(
            config_dir.clone(),
            Arc::clone(&limiter),
            key_id.clone(),
            model_id.clone(),
            tokens,
        );
    })
}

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
            let (creator_id, preferred_provider) = extract_routing_hints(&obj);
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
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

            if stream {
                let cand = &candidates[0];
                let (url, hdrs, req_bytes) =
                    build_upstream_chat_request_with_options(&cand.target, messages, true, &opts);
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                let cb = usage_callback(routes, ctx, cand.target.model_id.clone());
                crate::spawn_task(sse::relay(
                    sse::Dialect::OpenAi,
                    sse::Dialect::from_provider(&cand.target.protocol),
                    format!(
                        "chatcmpl-{}",
                        random_hex(8).unwrap_or_else(|_| "0".to_owned())
                    ),
                    cand.target.model_id.clone(),
                    (url, hdrs, req_bytes),
                    tx,
                    Some(cb),
                ));
                return Some(sse_channel_response(rx, request_id, &[]));
            }

            let mut last_err: Option<(StatusCode, String)> = None;
            for (idx, cand) in candidates.iter().enumerate() {
                let (url, hdrs, req_bytes) =
                    build_upstream_chat_request_with_options(&cand.target, messages, false, &opts);
                let has_more = idx + 1 < candidates.len();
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
                        let raw = match parse_blocking_completion(&cand.target.protocol, &r.body) {
                            Ok(completion) => completion,
                            Err(detail) => {
                                routing::record_candidate_failure(
                                    routes,
                                    cand,
                                    None,
                                    "malformed_response",
                                );
                                last_err = Some((StatusCode::BAD_GATEWAY, detail.to_owned()));
                                if has_more {
                                    continue;
                                }
                                break;
                            }
                        };
                        routing::record_candidate_success(routes, cand);
                        let (response_json, total_tokens) =
                            if is_anthropic_protocol(&cand.target.protocol) {
                                anthropic_response_to_openai(&raw, &cand.target.model_id)
                            } else if is_responses_protocol(&cand.target.protocol) {
                                let converted =
                                crate::llm_wire::responses_inbound::responses_response_to_openai(
                                    &raw,
                                    &HashMap::new(),
                                    false,
                                    &HashSet::new(),
                                );
                                let total =
                                    converted["usage"]["total_tokens"].as_u64().unwrap_or(0);
                                (converted, total)
                            } else {
                                let total =
                                    raw["usage"]["total_tokens"].as_u64().unwrap_or_else(|| {
                                        raw["usage"]["prompt_tokens"]
                                            .as_u64()
                                            .unwrap_or(0)
                                            .saturating_add(
                                                raw["usage"]["completion_tokens"]
                                                    .as_u64()
                                                    .unwrap_or(0),
                                            )
                                    });
                                (raw, total)
                            };
                        routing::record_api_key_usage(
                            routes.config_dir(),
                            Arc::clone(&routes.rate_limiter),
                            ctx.key_id.clone(),
                            cand.target.model_id.clone(),
                            total_tokens,
                        );
                        return Some(raw_json_response(method, StatusCode::OK, &response_json));
                    }
                    Ok(r) => {
                        let detail = extract_upstream_error_detail(r.status, &r.body);
                        if is_failover_status(r.status) {
                            routing::record_candidate_failure(
                                routes,
                                cand,
                                Some(r.status as i64),
                                "upstream_http_error",
                            );
                        }
                        last_err = Some((map_upstream_status(r.status), detail));
                        if has_more && is_failover_status(r.status) {
                            continue;
                        }
                        break;
                    }
                    Err(e) => {
                        routing::record_candidate_failure(
                            routes,
                            cand,
                            None,
                            if e.timed_out {
                                "connect_timeout"
                            } else {
                                "connection_error"
                            },
                        );
                        last_err = Some((
                            if e.timed_out {
                                StatusCode::GATEWAY_TIMEOUT
                            } else {
                                StatusCode::BAD_GATEWAY
                            },
                            e.detail,
                        ));
                        if has_more {
                            continue;
                        }
                        break;
                    }
                }
            }
            let (status, detail) = last_err.unwrap_or((
                StatusCode::BAD_GATEWAY,
                "All upstream routes failed".to_owned(),
            ));
            Some(openai_error(method, status, "upstream_error", &detail))
        }
        (&Method::POST, "/v1/responses") => {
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
            let (creator_id, preferred_provider) = extract_routing_hints(&obj);
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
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
            let instructions = obj.get("instructions").and_then(Value::as_str);
            let messages = responses_input_to_messages(input, instructions);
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

            if stream {
                let cand = &candidates[0];
                let request_tuple = if is_responses_protocol(&cand.target.protocol) {
                    build_passthrough_responses_request(&cand.target, &obj, true, headers)
                } else {
                    build_upstream_chat_request_with_options(&cand.target, &messages, true, &opts)
                };
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                let cb = usage_callback(routes, ctx, cand.target.model_id.clone());
                crate::spawn_task(sse::relay(
                    sse::Dialect::Responses,
                    sse::Dialect::from_provider(&cand.target.protocol),
                    resp_id,
                    cand.target.model_id.clone(),
                    request_tuple,
                    tx,
                    Some(cb),
                ));
                return Some(sse_channel_response(rx, request_id, &[]));
            }

            let mut last_err: Option<(StatusCode, String)> = None;
            for (idx, cand) in candidates.iter().enumerate() {
                let (url, hdrs, req_bytes) = if is_responses_protocol(&cand.target.protocol) {
                    build_passthrough_responses_request(&cand.target, &obj, false, headers)
                } else {
                    build_upstream_chat_request_with_options(&cand.target, &messages, false, &opts)
                };
                let has_more = idx + 1 < candidates.len();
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
                        let raw = match parse_blocking_completion(&cand.target.protocol, &r.body) {
                            Ok(v) => v,
                            Err(detail) => {
                                routing::record_candidate_failure(
                                    routes,
                                    cand,
                                    None,
                                    "malformed_response",
                                );
                                last_err = Some((StatusCode::BAD_GATEWAY, detail.to_owned()));
                                if has_more {
                                    continue;
                                }
                                break;
                            }
                        };
                        routing::record_candidate_success(routes, cand);
                        let (response_json, total_tokens) =
                            if is_responses_protocol(&cand.target.protocol) {
                                let total =
                                    raw["usage"]["total_tokens"].as_u64().unwrap_or_else(|| {
                                        raw["usage"]["input_tokens"]
                                            .as_u64()
                                            .unwrap_or(0)
                                            .saturating_add(
                                                raw["usage"]["output_tokens"].as_u64().unwrap_or(0),
                                            )
                                    });
                                (raw, total)
                            } else if is_anthropic_protocol(&cand.target.protocol) {
                                let (openai_val, _) =
                                    anthropic_response_to_openai(&raw, &cand.target.model_id);
                                openai_chat_to_responses_object(
                                    &openai_val,
                                    &resp_id,
                                    &cand.target.model_id,
                                )
                            } else {
                                openai_chat_to_responses_object(
                                    &raw,
                                    &resp_id,
                                    &cand.target.model_id,
                                )
                            };
                        routing::record_api_key_usage(
                            routes.config_dir(),
                            Arc::clone(&routes.rate_limiter),
                            ctx.key_id.clone(),
                            cand.target.model_id.clone(),
                            total_tokens,
                        );
                        return Some(raw_json_response(method, StatusCode::OK, &response_json));
                    }
                    Ok(r) => {
                        let detail = extract_upstream_error_detail(r.status, &r.body);
                        if is_failover_status(r.status) {
                            routing::record_candidate_failure(
                                routes,
                                cand,
                                Some(r.status as i64),
                                "upstream_http_error",
                            );
                        }
                        last_err = Some((map_upstream_status(r.status), detail));
                        if has_more && is_failover_status(r.status) {
                            continue;
                        }
                        break;
                    }
                    Err(e) => {
                        routing::record_candidate_failure(
                            routes,
                            cand,
                            None,
                            if e.timed_out {
                                "connect_timeout"
                            } else {
                                "connection_error"
                            },
                        );
                        last_err = Some((
                            if e.timed_out {
                                StatusCode::GATEWAY_TIMEOUT
                            } else {
                                StatusCode::BAD_GATEWAY
                            },
                            e.detail,
                        ));
                        if has_more {
                            continue;
                        }
                        break;
                    }
                }
            }
            let (status, detail) = last_err.unwrap_or((
                StatusCode::BAD_GATEWAY,
                "All upstream routes failed".to_owned(),
            ));
            Some(openai_error(method, status, "upstream_error", &detail))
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
            let (creator_id, preferred_provider) = extract_routing_hints(&obj);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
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
            let target = &candidates[0].target;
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
                    let tokens = raw["usage"]["total_tokens"]
                        .as_u64()
                        .or_else(|| raw["usage"]["prompt_tokens"].as_u64())
                        .unwrap_or(0);
                    routing::record_api_key_usage(
                        routes.config_dir(),
                        Arc::clone(&routes.rate_limiter),
                        ctx.key_id.clone(),
                        target.model_id.clone(),
                        tokens,
                    );
                    Some(raw_json_response(method, StatusCode::OK, &raw))
                }
                Ok(r) => Some(openai_error(
                    method,
                    map_upstream_status(r.status),
                    "upstream_error",
                    &extract_upstream_error_detail(r.status, &r.body),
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
            let (creator_id, preferred_provider) = extract_routing_hints(&obj);
            let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
            let candidates = match routing::resolve_compat_candidates(
                routes,
                ctx,
                owner_id,
                req_model,
                creator_id,
                preferred_provider,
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

            if stream {
                let cand = &candidates[0];
                let (url, hdrs, req_bytes) =
                    build_upstream_chat_request_with_options(&cand.target, messages, true, &opts);
                let (tx, rx) = mpsc::channel::<Bytes>(64);
                let cb = usage_callback(routes, ctx, cand.target.model_id.clone());
                crate::spawn_task(sse::relay(
                    sse::Dialect::Anthropic,
                    sse::Dialect::from_provider(&cand.target.protocol),
                    msg_id,
                    cand.target.model_id.clone(),
                    (url, hdrs, req_bytes),
                    tx,
                    Some(cb),
                ));
                return Some(sse_channel_response(rx, request_id, &[]));
            }

            let mut last_err: Option<(StatusCode, String)> = None;
            for (idx, cand) in candidates.iter().enumerate() {
                let (url, hdrs, req_bytes) =
                    build_upstream_chat_request_with_options(&cand.target, messages, false, &opts);
                let has_more = idx + 1 < candidates.len();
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
                        let raw = match parse_blocking_completion(&cand.target.protocol, &r.body) {
                            Ok(completion) => completion,
                            Err(detail) => {
                                routing::record_candidate_failure(
                                    routes,
                                    cand,
                                    None,
                                    "malformed_response",
                                );
                                last_err = Some((StatusCode::BAD_GATEWAY, detail.to_owned()));
                                if has_more {
                                    continue;
                                }
                                break;
                            }
                        };
                        routing::record_candidate_success(routes, cand);
                        let (response_json, total_tokens) =
                            if is_anthropic_protocol(&cand.target.protocol)
                                && raw.get("content").is_some()
                            {
                                let total = raw["usage"]["input_tokens"]
                                    .as_u64()
                                    .unwrap_or(0)
                                    .saturating_add(
                                        raw["usage"]["output_tokens"].as_u64().unwrap_or(0),
                                    );
                                (raw, total)
                            } else if is_responses_protocol(&cand.target.protocol) {
                                let openai_val =
                                crate::llm_wire::responses_inbound::responses_response_to_openai(
                                    &raw,
                                    &HashMap::new(),
                                    false,
                                    &HashSet::new(),
                                );
                                openai_response_to_anthropic(
                                    &openai_val,
                                    &msg_id,
                                    &cand.target.model_id,
                                )
                            } else {
                                openai_response_to_anthropic(&raw, &msg_id, &cand.target.model_id)
                            };
                        routing::record_api_key_usage(
                            routes.config_dir(),
                            Arc::clone(&routes.rate_limiter),
                            ctx.key_id.clone(),
                            cand.target.model_id.clone(),
                            total_tokens,
                        );
                        return Some(raw_json_response(method, StatusCode::OK, &response_json));
                    }
                    Ok(r) => {
                        let detail = extract_upstream_error_detail(r.status, &r.body);
                        if is_failover_status(r.status) {
                            routing::record_candidate_failure(
                                routes,
                                cand,
                                Some(r.status as i64),
                                "upstream_http_error",
                            );
                        }
                        last_err = Some((map_upstream_status(r.status), detail));
                        if has_more && is_failover_status(r.status) {
                            continue;
                        }
                        break;
                    }
                    Err(e) => {
                        routing::record_candidate_failure(
                            routes,
                            cand,
                            None,
                            if e.timed_out {
                                "connect_timeout"
                            } else {
                                "connection_error"
                            },
                        );
                        last_err = Some((
                            if e.timed_out {
                                StatusCode::GATEWAY_TIMEOUT
                            } else {
                                StatusCode::BAD_GATEWAY
                            },
                            e.detail,
                        ));
                        if has_more {
                            continue;
                        }
                        break;
                    }
                }
            }
            let (status, detail) = last_err.unwrap_or((
                StatusCode::BAD_GATEWAY,
                "All upstream routes failed".to_owned(),
            ));
            Some(anthropic_error(method, status, "api_error", &detail))
        }
        _ => None,
    }
}
