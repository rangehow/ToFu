//! Native Rust live LLM, agent run, direct SSE streaming, and image generation
//! handlers (`POST /api/v4/chat/completions`, `POST /api/v4/chat/stream-direct`,
//! `POST /api/v4/agent/run`, `POST /api/v4/images/generate`).
//!
//! Executes directly against the owner's configured provider target from
//! `model_routing.get` via `routes::http_client`, persists durable task state
//! and events to `tofu-db`, wakes active `/api/v4/tasks/{id}/stream` readers,
//! and streams SSE chunks without buffering through a Python web server.

use crate::auth::AuthContext;
use crate::routes::http_client::{
    request_bytes, resolve_owner_provider_target, sse_channel_response, stream_post_lines,
    validate_public_fetch_url, ResolvedProviderTarget,
};
use crate::routes::tasks::{clear_task_abort_requested, is_task_abort_requested, wake_task_stream};
use crate::routes::{
    now_millis, now_seconds, parse_json_body, random_hex, require_owner_id, tenant_id_str,
    v4_bad_request, v4_forbidden, v4_internal_error, v4_json_response, v4_problem_with_code,
    v4_service_unavailable, v4_status_problem, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, LOCATION};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::mpsc;

const X_TOFU_TASK_ID: HeaderName = HeaderName::from_static("x-tofu-task-id");
const MAX_UPSTREAM_JSON_BYTES: usize = 16 * 1024 * 1024;
const MAX_IMAGE_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_LLM_TIMEOUT_SECS: u64 = 180;

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            path,
            "/api/v4/chat/completions"
                | "/api/v4/chat/stream-direct"
                | "/api/v4/agent/run"
                | "/api/v4/images/generate"
        )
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
    if *method != Method::POST {
        return None;
    }
    match path {
        "/api/v4/chat/completions" => Some(
            handle_chat_completions(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        "/api/v4/chat/stream-direct" => Some(
            handle_chat_stream_direct(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        "/api/v4/agent/run" => {
            Some(handle_agent_run(routes, method, path, headers, body, principal, request_id).await)
        }
        "/api/v4/images/generate" => Some(
            handle_images_generate(routes, method, path, headers, body, principal, request_id)
                .await,
        ),
        _ => None,
    }
}

fn require_scope<'a>(
    principal: Option<&'a AuthContext>,
    scope: &str,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Result<(&'a AuthContext, i64), Response<BoxBody>> {
    let Some(ctx) = principal else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return Err(v4_unauthorized(method, path, request_id));
    };
    if !ctx.has_scope(scope) {
        return Err(v4_forbidden(
            method,
            &format!("Insufficient scope: '{scope}' required"),
            path,
            request_id,
        ));
    }
    Ok((ctx, owner_id))
}

fn normalize_messages(obj: &Map<String, Value>) -> Result<Vec<Value>, &'static str> {
    if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
        if arr.is_empty() {
            return Err("messages must be a non-empty array");
        }
        let mut out = Vec::with_capacity(arr.len());
        for item in arr {
            let Some(m) = item.as_object() else {
                return Err("each message must be an object");
            };
            let role = m
                .get("role")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or("each message must have a non-empty role")?;
            let mut clean = m.clone();
            clean.insert("role".to_owned(), Value::String(role.to_owned()));
            out.push(Value::Object(clean));
        }
        return Ok(out);
    }
    if let Some(prompt) = obj
        .get("prompt")
        .or_else(|| obj.get("message"))
        .or_else(|| obj.get("input"))
        .and_then(Value::as_str)
    {
        let trimmed = prompt.trim();
        if !trimmed.is_empty() {
            return Ok(vec![json!({"role": "user", "content": trimmed})]);
        }
    }
    Err("messages (non-empty array) or prompt (non-empty string) is required")
}

pub(crate) fn build_upstream_chat_request(
    target: &ResolvedProviderTarget,
    messages: &[Value],
    system_prompt: Option<&str>,
    stream: bool,
    temperature: Option<f64>,
    max_tokens: Option<u64>,
    tools: Option<&Value>,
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

    if target.protocol == "anthropic" {
        if !target.api_key.is_empty() {
            hdrs.push(("x-api-key".to_owned(), target.api_key.clone()));
        }
        hdrs.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
        let mut sys_parts: Vec<String> = Vec::new();
        if let Some(sp) = system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
            sys_parts.push(sp.to_owned());
        }
        let mut anth_msgs = Vec::new();
        for m in messages {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
            if role == "system" {
                if let Some(txt) = m.get("content").and_then(Value::as_str) {
                    if !txt.trim().is_empty() {
                        sys_parts.push(txt.trim().to_owned());
                    }
                }
            } else {
                let mapped_role = if role == "assistant" {
                    "assistant"
                } else {
                    "user"
                };
                anth_msgs.push(json!({
                    "role": mapped_role,
                    "content": m.get("content").cloned().unwrap_or_else(|| Value::String(String::new())),
                }));
            }
        }
        if anth_msgs.is_empty() {
            anth_msgs.push(json!({"role": "user", "content": ""}));
        }
        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(target.wire_model.clone()));
        body.insert("messages".to_owned(), Value::Array(anth_msgs));
        body.insert(
            "max_tokens".to_owned(),
            Value::from(max_tokens.unwrap_or(4096)),
        );
        body.insert("stream".to_owned(), Value::Bool(stream));
        if !sys_parts.is_empty() {
            body.insert("system".to_owned(), Value::String(sys_parts.join("\n\n")));
        }
        if let Some(t) = temperature {
            body.insert("temperature".to_owned(), Value::from(t));
        }
        let url = if target.base_url.ends_with("/messages") {
            target.base_url.clone()
        } else {
            format!("{}/messages", target.base_url)
        };
        let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        return (url, hdrs, bytes);
    }

    if !target.api_key.is_empty() {
        hdrs.push((
            "Authorization".to_owned(),
            format!("Bearer {}", target.api_key),
        ));
    }
    let mut final_msgs = Vec::with_capacity(messages.len() + 1);
    if let Some(sp) = system_prompt.map(str::trim).filter(|s| !s.is_empty()) {
        let already_has_system = messages
            .first()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("system");
        if !already_has_system {
            final_msgs.push(json!({"role": "system", "content": sp}));
        }
    }
    final_msgs.extend(messages.iter().cloned());

    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(target.wire_model.clone()));
    body.insert("messages".to_owned(), Value::Array(final_msgs));
    body.insert("stream".to_owned(), Value::Bool(stream));
    if let Some(t) = temperature {
        body.insert("temperature".to_owned(), Value::from(t));
    }
    if let Some(mt) = max_tokens {
        body.insert("max_tokens".to_owned(), Value::from(mt));
    }
    if let Some(tl) = tools {
        if tl.as_array().is_some_and(|a| !a.is_empty()) {
            body.insert("tools".to_owned(), tl.clone());
        }
    }
    let url = if target.base_url.ends_with("/chat/completions") {
        target.base_url.clone()
    } else {
        format!("{}/chat/completions", target.base_url)
    };
    let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    (url, hdrs, bytes)
}

pub(crate) fn extract_completion_parts(
    protocol: &str,
    raw: &Value,
    fallback_model: &str,
) -> (String, Value, String) {
    if protocol == "anthropic" {
        let mut text = String::new();
        if let Some(blocks) = raw.get("content").and_then(Value::as_array) {
            for b in blocks {
                if b.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(t) = b.get("text").and_then(Value::as_str) {
                        text.push_str(t);
                    }
                }
            }
        }
        let usage = raw.get("usage").cloned().unwrap_or_else(
            || json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}),
        );
        let finish = raw
            .get("stop_reason")
            .and_then(Value::as_str)
            .unwrap_or("stop")
            .to_owned();
        let _ = fallback_model;
        return (text, usage, finish);
    }

    let first_choice = raw
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let text = first_choice
        .and_then(|c| c.get("message"))
        .and_then(|m| m.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let finish = first_choice
        .and_then(|c| c.get("finish_reason"))
        .and_then(Value::as_str)
        .unwrap_or("stop")
        .to_owned();
    let usage = raw
        .get("usage")
        .cloned()
        .unwrap_or_else(|| json!({"prompt_tokens": 0, "completion_tokens": 0, "total_tokens": 0}));
    let _ = fallback_model;
    (text, usage, finish)
}

fn canonical_openai_completion(
    completion_id: &str,
    model: &str,
    content: &str,
    finish_reason: &str,
    usage: Value,
    raw_openai: Option<&Value>,
) -> Map<String, Value> {
    if let Some(Value::Object(obj)) = raw_openai {
        if obj.contains_key("choices") {
            let mut out = obj.clone();
            out.entry("id".to_owned())
                .or_insert_with(|| Value::String(completion_id.to_owned()));
            out.entry("object".to_owned())
                .or_insert_with(|| Value::String("chat.completion".to_owned()));
            out.entry("created".to_owned())
                .or_insert_with(|| Value::from(now_seconds() as i64));
            out.entry("model".to_owned())
                .or_insert_with(|| Value::String(model.to_owned()));
            return out;
        }
    }
    let mut out = Map::new();
    out.insert("id".to_owned(), Value::String(completion_id.to_owned()));
    out.insert(
        "object".to_owned(),
        Value::String("chat.completion".to_owned()),
    );
    out.insert("created".to_owned(), Value::from(now_seconds() as i64));
    out.insert("model".to_owned(), Value::String(model.to_owned()));
    out.insert(
        "choices".to_owned(),
        json!([{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": finish_reason,
        }]),
    );
    out.insert("usage".to_owned(), usage);
    out
}

async fn persist_task_upsert(
    store: &Arc<dyn crate::routes::ApiStoragePort>,
    owner_id: i64,
    task_id: &str,
    conv_id: Option<&str>,
    status: &str,
    model: &str,
    messages: &[Value],
    result_text: Option<&str>,
    error_text: Option<&str>,
    usage: Option<&Value>,
) {
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert("status".to_owned(), Value::String(status.to_owned()));
    payload.insert("model".to_owned(), Value::String(model.to_owned()));
    if let Some(cid) = conv_id.filter(|s| !s.is_empty()) {
        payload.insert("conversation_id".to_owned(), Value::String(cid.to_owned()));
        payload.insert("conv_id".to_owned(), Value::String(cid.to_owned()));
    }
    payload.insert(
        "messages_snapshot".to_owned(),
        Value::Array(messages.to_vec()),
    );
    if let Some(txt) = result_text {
        payload.insert("content".to_owned(), Value::String(txt.to_owned()));
        payload.insert("result".to_owned(), json!({"content": txt}));
    }
    if let Some(err) = error_text {
        payload.insert("error".to_owned(), Value::String(err.to_owned()));
    }
    if let Some(u) = usage {
        payload.insert("usage".to_owned(), u.clone());
    }
    payload.insert("updated_at".to_owned(), Value::from(now_seconds()));
    let store_clone = Arc::clone(store);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = store_clone.command("task_results.upsert", &payload, None);
    })
    .await;
}

async fn append_task_event(
    store: &Arc<dyn crate::routes::ApiStoragePort>,
    owner_id: i64,
    task_id: &str,
    event_type: &str,
    data: Value,
) {
    let mut payload = Map::new();
    payload.insert("task_id".to_owned(), Value::String(task_id.to_owned()));
    payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
    payload.insert(
        "event_type".to_owned(),
        Value::String(event_type.to_owned()),
    );
    payload.insert("payload".to_owned(), data);
    payload.insert("ts".to_owned(), Value::from(now_millis()));
    let store_clone = Arc::clone(store);
    let _ = tokio::task::spawn_blocking(move || {
        let _ = store_clone.command("event.append", &payload, None);
    })
    .await;
    wake_task_stream(task_id);
}

fn translate_sse_line_to_openai_chunk(
    protocol: &str,
    line: &str,
    completion_id: &str,
    model: &str,
    object_kind: &str,
) -> Option<(Option<String>, String)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') || trimmed.starts_with("event:") {
        return None;
    }
    let data_str = trimmed
        .strip_prefix("data:")
        .map(str::trim)
        .unwrap_or(trimmed);
    if data_str == "[DONE]" {
        return None;
    }
    let parsed: Value = serde_json::from_str(data_str).ok()?;
    if protocol == "anthropic" {
        let kind = parsed.get("type").and_then(Value::as_str).unwrap_or("");
        if kind == "content_block_delta" {
            let delta_text = parsed
                .get("delta")
                .and_then(|d| d.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if delta_text.is_empty() {
                return None;
            }
            let chunk = json!({
                "id": completion_id,
                "object": object_kind,
                "created": now_seconds() as i64,
                "model": model,
                "choices": [{
                    "index": 0,
                    "delta": { "content": delta_text },
                    "finish_reason": Value::Null,
                }],
            });
            return Some((Some(delta_text.to_owned()), format!("data: {}\n\n", chunk)));
        }
        return None;
    }
    // OpenAI-compatible SSE chunk
    let delta_text = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(|c| c.get("delta"))
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    Some((delta_text, format!("data: {data_str}\n\n")))
}

async fn handle_chat_completions(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let (ctx, owner_id) = match require_scope(principal, "chat", method, path, request_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let obj = match parse_json_body(body, headers, true, false, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let messages = match normalize_messages(&obj) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let requested_model = obj.get("model").and_then(Value::as_str);
    let preferred_provider = obj.get("provider_id").and_then(Value::as_str);
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let conv_id = obj
        .get("conversation_id")
        .or_else(|| obj.get("conv_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let temperature = obj.get("temperature").and_then(Value::as_f64);
    let max_tokens = obj.get("max_tokens").and_then(Value::as_u64);
    let system_prompt = obj.get("system").and_then(Value::as_str);
    let tools = obj.get("tools");

    let tenant = tenant_id_str(Some(ctx));
    let target = match resolve_owner_provider_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        "chat",
    )
    .await
    {
        Ok(t) => t,
        Err(msg) => return v4_service_unavailable(method, &msg, path, request_id),
    };

    let task_id = format!(
        "task_{}",
        random_hex(12).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let completion_id = format!("chatcmpl-{task_id}");
    let store = routes.store_arc();
    persist_task_upsert(
        &store,
        owner_id,
        &task_id,
        conv_id.as_deref(),
        "running",
        &target.model_id,
        &messages,
        None,
        None,
        None,
    )
    .await;
    append_task_event(
        &store,
        owner_id,
        &task_id,
        "start",
        json!({"task_id": task_id, "model": target.model_id, "provider_id": target.provider_id}),
    )
    .await;

    let (upstream_url, upstream_headers, upstream_body) = build_upstream_chat_request(
        &target,
        &messages,
        system_prompt,
        stream,
        temperature,
        max_tokens,
        tools,
    );

    if stream {
        let (tx, rx) = mpsc::channel::<Bytes>(64);
        let task_id_bg = task_id.clone();
        let completion_id_bg = completion_id.clone();
        let model_id_bg = target.model_id.clone();
        let protocol_bg = target.protocol.clone();
        let conv_id_bg = conv_id.clone();
        let messages_bg = messages.clone();
        tokio::spawn(async move {
            let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
            let stream_fut = tokio::spawn(async move {
                stream_post_lines(
                    &upstream_url,
                    &upstream_headers,
                    upstream_body,
                    DEFAULT_LLM_TIMEOUT_SECS,
                    line_tx,
                )
                .await
            });
            let mut full_text = String::new();
            let mut aborted = false;
            while let Some(line) = line_rx.recv().await {
                if is_task_abort_requested(owner_id, &task_id_bg) {
                    aborted = true;
                    break;
                }
                if let Some((delta_opt, sse_frame)) = translate_sse_line_to_openai_chunk(
                    &protocol_bg,
                    &line,
                    &completion_id_bg,
                    &model_id_bg,
                    "chat.completion.chunk",
                ) {
                    if let Some(d) = delta_opt {
                        full_text.push_str(&d);
                        append_task_event(
                            &store,
                            owner_id,
                            &task_id_bg,
                            "delta",
                            json!({"content": d}),
                        )
                        .await;
                    }
                    if tx.send(Bytes::from(sse_frame)).await.is_err() {
                        break;
                    }
                }
            }
            let stream_res = stream_fut.await;
            clear_task_abort_requested(owner_id, &task_id_bg);
            if aborted {
                persist_task_upsert(
                    &store,
                    owner_id,
                    &task_id_bg,
                    conv_id_bg.as_deref(),
                    "aborted",
                    &model_id_bg,
                    &messages_bg,
                    Some(&full_text),
                    Some("Aborted by user"),
                    None,
                )
                .await;
                append_task_event(&store, owner_id, &task_id_bg, "aborted", json!({})).await;
            } else {
                match stream_res {
                    Ok(Ok(code)) if (200..300).contains(&code) => {
                        persist_task_upsert(
                            &store,
                            owner_id,
                            &task_id_bg,
                            conv_id_bg.as_deref(),
                            "done",
                            &model_id_bg,
                            &messages_bg,
                            Some(&full_text),
                            None,
                            None,
                        )
                        .await;
                        append_task_event(
                            &store,
                            owner_id,
                            &task_id_bg,
                            "done",
                            json!({"content": full_text}),
                        )
                        .await;
                    }
                    Ok(Ok(code)) => {
                        let msg = format!("Upstream provider returned HTTP {code}");
                        let err_chunk = json!({"error": {"message": msg, "status": code}});
                        let _ = tx.send(Bytes::from(format!("data: {err_chunk}\n\n"))).await;
                        persist_task_upsert(
                            &store,
                            owner_id,
                            &task_id_bg,
                            conv_id_bg.as_deref(),
                            "error",
                            &model_id_bg,
                            &messages_bg,
                            Some(&full_text),
                            Some(&msg),
                            None,
                        )
                        .await;
                        append_task_event(
                            &store,
                            owner_id,
                            &task_id_bg,
                            "error",
                            json!({"error": msg}),
                        )
                        .await;
                    }
                    Ok(Err(e)) => {
                        let err_chunk = json!({"error": {"message": e.detail}});
                        let _ = tx.send(Bytes::from(format!("data: {err_chunk}\n\n"))).await;
                        persist_task_upsert(
                            &store,
                            owner_id,
                            &task_id_bg,
                            conv_id_bg.as_deref(),
                            "error",
                            &model_id_bg,
                            &messages_bg,
                            Some(&full_text),
                            Some(&e.detail),
                            None,
                        )
                        .await;
                        append_task_event(
                            &store,
                            owner_id,
                            &task_id_bg,
                            "error",
                            json!({"error": e.detail}),
                        )
                        .await;
                    }
                    Err(e) => {
                        let msg = format!("Stream task failed: {e}");
                        persist_task_upsert(
                            &store,
                            owner_id,
                            &task_id_bg,
                            conv_id_bg.as_deref(),
                            "error",
                            &model_id_bg,
                            &messages_bg,
                            Some(&full_text),
                            Some(&msg),
                            None,
                        )
                        .await;
                    }
                }
            }
            let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
        });

        let extra = HeaderValue::from_str(&task_id)
            .map(|hv| vec![(X_TOFU_TASK_ID, hv)])
            .unwrap_or_default();
        return sse_channel_response(rx, request_id, &extra);
    }

    // Blocking JSON completion
    let resp = match request_bytes(
        "POST",
        &upstream_url,
        &upstream_headers,
        Some(upstream_body),
        DEFAULT_LLM_TIMEOUT_SECS,
        false,
        MAX_UPSTREAM_JSON_BYTES,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            persist_task_upsert(
                &store,
                owner_id,
                &task_id,
                conv_id.as_deref(),
                "error",
                &target.model_id,
                &messages,
                None,
                Some(&e.detail),
                None,
            )
            .await;
            append_task_event(
                &store,
                owner_id,
                &task_id,
                "error",
                json!({"error": e.detail}),
            )
            .await;
            let status = if e.timed_out {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return v4_status_problem(method, status, &e.detail, path, request_id);
        }
    };
    if !(200..300).contains(&resp.status) {
        let preview: String = String::from_utf8_lossy(&resp.body)
            .chars()
            .take(300)
            .collect();
        let detail = format!("Upstream provider HTTP {}: {}", resp.status, preview.trim());
        persist_task_upsert(
            &store,
            owner_id,
            &task_id,
            conv_id.as_deref(),
            "error",
            &target.model_id,
            &messages,
            None,
            Some(&detail),
            None,
        )
        .await;
        append_task_event(
            &store,
            owner_id,
            &task_id,
            "error",
            json!({"error": detail}),
        )
        .await;
        return v4_status_problem(method, StatusCode::BAD_GATEWAY, &detail, path, request_id);
    }

    let raw_json: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
    let (content, usage, finish_reason) =
        extract_completion_parts(&target.protocol, &raw_json, &target.model_id);
    persist_task_upsert(
        &store,
        owner_id,
        &task_id,
        conv_id.as_deref(),
        "done",
        &target.model_id,
        &messages,
        Some(&content),
        None,
        Some(&usage),
    )
    .await;
    append_task_event(
        &store,
        owner_id,
        &task_id,
        "done",
        json!({"content": content, "usage": usage}),
    )
    .await;

    let mut out = canonical_openai_completion(
        &completion_id,
        &target.model_id,
        &content,
        &finish_reason,
        usage,
        (target.protocol != "anthropic").then_some(&raw_json),
    );
    out.insert("task_id".to_owned(), Value::String(task_id.clone()));
    if let Some(cid) = conv_id {
        out.insert("conversation_id".to_owned(), Value::String(cid));
    }
    let mut http_resp = v4_json_response(method, StatusCode::OK, &Value::Object(out), request_id);
    if let Ok(hv) = HeaderValue::from_str(&task_id) {
        http_resp.headers_mut().insert(X_TOFU_TASK_ID, hv);
    }
    http_resp
}

async fn handle_chat_stream_direct(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let (ctx, owner_id) = match require_scope(principal, "chat", method, path, request_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let obj = match parse_json_body(body, headers, true, false, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let messages = match normalize_messages(&obj) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let requested_model = obj.get("model").and_then(Value::as_str);
    let preferred_provider = obj.get("provider_id").and_then(Value::as_str);
    let temperature = obj.get("temperature").and_then(Value::as_f64);
    let max_tokens = obj.get("max_tokens").and_then(Value::as_u64);
    let system_prompt = obj.get("system").and_then(Value::as_str);
    let tools = obj.get("tools");
    let tenant = tenant_id_str(Some(ctx));

    let target = match resolve_owner_provider_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        "chat",
    )
    .await
    {
        Ok(t) => t,
        Err(msg) => return v4_service_unavailable(method, &msg, path, request_id),
    };

    let (upstream_url, upstream_headers, upstream_body) = build_upstream_chat_request(
        &target,
        &messages,
        system_prompt,
        true,
        temperature,
        max_tokens,
        tools,
    );
    let completion_id = format!(
        "chatcmpl-direct-{}",
        random_hex(8).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let model_id = target.model_id.clone();
    let protocol = target.protocol.clone();

    let (tx, rx) = mpsc::channel::<Bytes>(64);
    tokio::spawn(async move {
        let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
        let fut = tokio::spawn(async move {
            stream_post_lines(
                &upstream_url,
                &upstream_headers,
                upstream_body,
                DEFAULT_LLM_TIMEOUT_SECS,
                line_tx,
            )
            .await
        });
        while let Some(line) = line_rx.recv().await {
            if let Some((_, frame)) = translate_sse_line_to_openai_chunk(
                &protocol,
                &line,
                &completion_id,
                &model_id,
                "chat.completion.chunk",
            ) {
                if tx.send(Bytes::from(frame)).await.is_err() {
                    break;
                }
            }
        }
        if let Ok(Err(e)) = fut.await {
            let err_chunk = json!({"error": {"message": e.detail}});
            let _ = tx.send(Bytes::from(format!("data: {err_chunk}\n\n"))).await;
        }
        let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
    });

    sse_channel_response(rx, request_id, &[])
}

async fn handle_agent_run(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let (ctx, owner_id) = match require_scope(principal, "agents:run", method, path, request_id) {
        Ok(v) => v,
        Err(resp) => return resp,
    };
    let obj = match parse_json_body(body, headers, true, false, None) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let messages = match normalize_messages(&obj) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, msg, path, request_id),
    };
    let trajectory = obj
        .get("trajectory")
        .and_then(Value::as_str)
        .unwrap_or("none");
    if !matches!(trajectory, "none" | "summary" | "full") {
        return v4_bad_request(
            method,
            "trajectory must be one of: none, summary, full",
            path,
            request_id,
        );
    }

    let config_obj = obj
        .get("config")
        .or_else(|| obj.get("capabilities"))
        .and_then(Value::as_object);
    let requested_model = obj
        .get("model")
        .and_then(Value::as_str)
        .or_else(|| config_obj.and_then(|c| c.get("model").and_then(Value::as_str)));
    let preferred_provider = obj
        .get("provider_id")
        .and_then(Value::as_str)
        .or_else(|| config_obj.and_then(|c| c.get("provider_id").and_then(Value::as_str)));
    let system_prompt = obj
        .get("system_prompt")
        .or_else(|| obj.get("system"))
        .and_then(Value::as_str)
        .or_else(|| config_obj.and_then(|c| c.get("system_prompt").and_then(Value::as_str)));
    let temperature = obj
        .get("temperature")
        .and_then(Value::as_f64)
        .or_else(|| config_obj.and_then(|c| c.get("temperature").and_then(Value::as_f64)));
    let max_tokens = obj
        .get("max_tokens")
        .and_then(Value::as_u64)
        .or_else(|| config_obj.and_then(|c| c.get("max_tokens").and_then(Value::as_u64)));
    let conv_id = obj
        .get("conversation_id")
        .or_else(|| obj.get("conv_id"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let prefer_async = headers
        .get("prefer")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.to_ascii_lowercase().contains("respond-async"));
    let is_async = obj.get("async").and_then(Value::as_bool).unwrap_or(false) || prefer_async;
    let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);

    let tenant = tenant_id_str(Some(ctx));
    let target_res = resolve_owner_provider_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        "chat",
    )
    .await;

    let task_id = format!(
        "agent_{}",
        random_hex(12).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    let store = routes.store_arc();

    if is_async {
        let model_label = target_res
            .as_ref()
            .map(|t| t.model_id.clone())
            .unwrap_or_else(|_| requested_model.unwrap_or("").to_owned());
        persist_task_upsert(
            &store,
            owner_id,
            &task_id,
            conv_id.as_deref(),
            "running",
            &model_label,
            &messages,
            None,
            None,
            None,
        )
        .await;
        append_task_event(
            &store,
            owner_id,
            &task_id,
            "start",
            json!({"task_id": task_id, "mode": "agent_async", "model": model_label}),
        )
        .await;

        let task_id_bg = task_id.clone();
        let conv_id_bg = conv_id.clone();
        let messages_bg = messages.clone();
        let sys_owned = system_prompt.map(str::to_owned);
        tokio::spawn(async move {
            match target_res {
                Err(msg) => {
                    persist_task_upsert(
                        &store,
                        owner_id,
                        &task_id_bg,
                        conv_id_bg.as_deref(),
                        "error",
                        &model_label,
                        &messages_bg,
                        None,
                        Some(&msg),
                        None,
                    )
                    .await;
                    append_task_event(
                        &store,
                        owner_id,
                        &task_id_bg,
                        "error",
                        json!({"error": msg}),
                    )
                    .await;
                }
                Ok(target) => {
                    let (url, hdrs, req_body) = build_upstream_chat_request(
                        &target,
                        &messages_bg,
                        sys_owned.as_deref(),
                        false,
                        temperature,
                        max_tokens,
                        None,
                    );
                    match request_bytes(
                        "POST",
                        &url,
                        &hdrs,
                        Some(req_body),
                        DEFAULT_LLM_TIMEOUT_SECS,
                        false,
                        MAX_UPSTREAM_JSON_BYTES,
                    )
                    .await
                    {
                        Ok(resp) if (200..300).contains(&resp.status) => {
                            let raw: Value =
                                serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
                            let (content, usage, _) =
                                extract_completion_parts(&target.protocol, &raw, &target.model_id);
                            persist_task_upsert(
                                &store,
                                owner_id,
                                &task_id_bg,
                                conv_id_bg.as_deref(),
                                "done",
                                &target.model_id,
                                &messages_bg,
                                Some(&content),
                                None,
                                Some(&usage),
                            )
                            .await;
                            append_task_event(
                                &store,
                                owner_id,
                                &task_id_bg,
                                "done",
                                json!({"content": content, "usage": usage}),
                            )
                            .await;
                        }
                        Ok(resp) => {
                            let msg = format!("Upstream HTTP {}", resp.status);
                            persist_task_upsert(
                                &store,
                                owner_id,
                                &task_id_bg,
                                conv_id_bg.as_deref(),
                                "error",
                                &target.model_id,
                                &messages_bg,
                                None,
                                Some(&msg),
                                None,
                            )
                            .await;
                            append_task_event(
                                &store,
                                owner_id,
                                &task_id_bg,
                                "error",
                                json!({"error": msg}),
                            )
                            .await;
                        }
                        Err(e) => {
                            persist_task_upsert(
                                &store,
                                owner_id,
                                &task_id_bg,
                                conv_id_bg.as_deref(),
                                "error",
                                &target.model_id,
                                &messages_bg,
                                None,
                                Some(&e.detail),
                                None,
                            )
                            .await;
                            append_task_event(
                                &store,
                                owner_id,
                                &task_id_bg,
                                "error",
                                json!({"error": e.detail}),
                            )
                            .await;
                        }
                    }
                }
            }
        });

        let loc = format!("/api/v4/tasks/{task_id}");
        let mut resp = v4_json_response(
            method,
            StatusCode::ACCEPTED,
            &json!({
                "task_id": task_id,
                "status": "running",
                "location": loc,
            }),
            request_id,
        );
        if let Ok(hv) = HeaderValue::from_str(&loc) {
            resp.headers_mut().insert(LOCATION, hv);
        }
        if let Ok(hv) = HeaderValue::from_str(&task_id) {
            resp.headers_mut().insert(X_TOFU_TASK_ID, hv);
        }
        return resp;
    }

    let target = match target_res {
        Ok(t) => t,
        Err(msg) => return v4_service_unavailable(method, &msg, path, request_id),
    };

    persist_task_upsert(
        &store,
        owner_id,
        &task_id,
        conv_id.as_deref(),
        "running",
        &target.model_id,
        &messages,
        None,
        None,
        None,
    )
    .await;
    append_task_event(
        &store,
        owner_id,
        &task_id,
        "start",
        json!({"task_id": task_id, "mode": "agent", "model": target.model_id}),
    )
    .await;

    let (upstream_url, upstream_headers, upstream_body) = build_upstream_chat_request(
        &target,
        &messages,
        system_prompt,
        stream,
        temperature,
        max_tokens,
        obj.get("tools"),
    );

    if stream {
        let (tx, rx) = mpsc::channel::<Bytes>(64);
        let task_id_bg = task_id.clone();
        let model_id_bg = target.model_id.clone();
        let protocol_bg = target.protocol.clone();
        let conv_id_bg = conv_id.clone();
        let messages_bg = messages.clone();
        tokio::spawn(async move {
            let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
            let fut = tokio::spawn(async move {
                stream_post_lines(
                    &upstream_url,
                    &upstream_headers,
                    upstream_body,
                    DEFAULT_LLM_TIMEOUT_SECS,
                    line_tx,
                )
                .await
            });
            let mut full_text = String::new();
            while let Some(line) = line_rx.recv().await {
                if let Some((delta_opt, frame)) = translate_sse_line_to_openai_chunk(
                    &protocol_bg,
                    &line,
                    &task_id_bg,
                    &model_id_bg,
                    "agent.run.chunk",
                ) {
                    if let Some(d) = delta_opt {
                        full_text.push_str(&d);
                        append_task_event(
                            &store,
                            owner_id,
                            &task_id_bg,
                            "delta",
                            json!({"content": d}),
                        )
                        .await;
                    }
                    if tx.send(Bytes::from(frame)).await.is_err() {
                        break;
                    }
                }
            }
            let status_str = match fut.await {
                Ok(Ok(code)) if (200..300).contains(&code) => "done",
                _ => "error",
            };
            persist_task_upsert(
                &store,
                owner_id,
                &task_id_bg,
                conv_id_bg.as_deref(),
                status_str,
                &model_id_bg,
                &messages_bg,
                Some(&full_text),
                None,
                None,
            )
            .await;
            append_task_event(
                &store,
                owner_id,
                &task_id_bg,
                status_str,
                json!({"content": full_text}),
            )
            .await;
            let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
        });
        let extra = HeaderValue::from_str(&task_id)
            .map(|hv| vec![(X_TOFU_TASK_ID, hv)])
            .unwrap_or_default();
        return sse_channel_response(rx, request_id, &extra);
    }

    let resp = match request_bytes(
        "POST",
        &upstream_url,
        &upstream_headers,
        Some(upstream_body),
        DEFAULT_LLM_TIMEOUT_SECS,
        false,
        MAX_UPSTREAM_JSON_BYTES,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            persist_task_upsert(
                &store,
                owner_id,
                &task_id,
                conv_id.as_deref(),
                "error",
                &target.model_id,
                &messages,
                None,
                Some(&e.detail),
                None,
            )
            .await;
            let status = if e.timed_out {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return v4_status_problem(method, status, &e.detail, path, request_id);
        }
    };
    if !(200..300).contains(&resp.status) {
        let detail = format!("Upstream provider HTTP {}", resp.status);
        persist_task_upsert(
            &store,
            owner_id,
            &task_id,
            conv_id.as_deref(),
            "error",
            &target.model_id,
            &messages,
            None,
            Some(&detail),
            None,
        )
        .await;
        return v4_status_problem(method, StatusCode::BAD_GATEWAY, &detail, path, request_id);
    }
    let raw: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
    let (content, usage, finish_reason) =
        extract_completion_parts(&target.protocol, &raw, &target.model_id);
    persist_task_upsert(
        &store,
        owner_id,
        &task_id,
        conv_id.as_deref(),
        "done",
        &target.model_id,
        &messages,
        Some(&content),
        None,
        Some(&usage),
    )
    .await;
    append_task_event(
        &store,
        owner_id,
        &task_id,
        "done",
        json!({"content": content, "usage": usage}),
    )
    .await;

    let mut out = Map::new();
    out.insert("task_id".to_owned(), Value::String(task_id.clone()));
    out.insert("status".to_owned(), Value::String("done".to_owned()));
    out.insert("output".to_owned(), Value::String(content.clone()));
    out.insert("content".to_owned(), Value::String(content));
    out.insert("model".to_owned(), Value::String(target.model_id));
    out.insert("provider_id".to_owned(), Value::String(target.provider_id));
    out.insert("finish_reason".to_owned(), Value::String(finish_reason));
    out.insert("usage".to_owned(), usage);
    if trajectory != "none" {
        out.insert(
            "trajectory".to_owned(),
            json!({
                "mode": trajectory,
                "steps": [{ "round": 1, "role": "assistant" }],
            }),
        );
    }
    let mut http_resp = v4_json_response(method, StatusCode::OK, &Value::Object(out), request_id);
    if let Ok(hv) = HeaderValue::from_str(&task_id) {
        http_resp.headers_mut().insert(X_TOFU_TASK_ID, hv);
    }
    http_resp
}

fn decode_base64_std(input: &str) -> Result<Vec<u8>, &'static str> {
    let cleaned: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if cleaned.is_empty() {
        return Err("empty base64");
    }
    let mut out = Vec::with_capacity((cleaned.len() * 3) / 4);
    let mut buf: u32 = 0;
    let mut bits: u8 = 0;
    for b in cleaned {
        if b == b'=' {
            break;
        }
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err("invalid base64 character"),
        };
        buf = (buf << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

fn sniff_image_ext(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        ".png"
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        ".jpg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        ".webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        ".gif"
    } else {
        ".png"
    }
}

async fn handle_images_generate(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Response<BoxBody> {
    let Some(ctx) = principal else {
        return v4_unauthorized(method, path, request_id);
    };
    let Some(owner_id) = require_owner_id(Some(ctx)) else {
        return v4_unauthorized(method, path, request_id);
    };
    let exact_keys = [
        "aspect_ratio",
        "history",
        "model",
        "prompt",
        "provider_id",
        "resolution",
        "save",
        "source_images",
    ];
    let obj = match parse_json_body(body, headers, true, true, Some(&exact_keys)) {
        Ok(m) => m,
        Err(msg) => return v4_bad_request(method, &msg, path, request_id),
    };
    let prompt = obj
        .get("prompt")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    if prompt.is_empty() {
        return v4_bad_request(method, "prompt is required", path, request_id);
    }

    // SSRF-validate any remote URLs in source_images or history.
    for key in ["source_images", "history"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for item in arr {
                let candidate_url = item.as_str().or_else(|| {
                    item.as_object()
                        .and_then(|o| o.get("url").and_then(Value::as_str))
                });
                if let Some(u) = candidate_url {
                    let trimmed = u.trim();
                    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
                        if let Err(err) =
                            validate_public_fetch_url(trimmed, Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS"))
                        {
                            return v4_bad_request(method, &err, path, request_id);
                        }
                    }
                }
            }
        }
    }

    let requested_model = obj.get("model").and_then(Value::as_str);
    let preferred_provider = obj.get("provider_id").and_then(Value::as_str);
    let save = obj.get("save").and_then(Value::as_bool).unwrap_or(true);
    let tenant = tenant_id_str(Some(ctx));

    let target = match resolve_owner_provider_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        "image_gen",
    )
    .await
    {
        Ok(t) => t,
        Err(msg) => {
            return v4_problem_with_code(
                method,
                StatusCode::SERVICE_UNAVAILABLE,
                "no_slot",
                &msg,
                path,
                request_id,
            );
        }
    };

    let mut req_payload = Map::new();
    req_payload.insert("model".to_owned(), Value::String(target.wire_model.clone()));
    req_payload.insert("prompt".to_owned(), Value::String(prompt.to_owned()));
    req_payload.insert("n".to_owned(), Value::from(1));
    req_payload.insert(
        "response_format".to_owned(),
        Value::String("b64_json".to_owned()),
    );
    if let Some(ar) = obj.get("aspect_ratio").and_then(Value::as_str) {
        req_payload.insert("aspect_ratio".to_owned(), Value::String(ar.to_owned()));
    }
    if let Some(res) = obj.get("resolution").and_then(Value::as_str) {
        req_payload.insert("size".to_owned(), Value::String(res.to_owned()));
    }

    let mut hdrs = vec![("Content-Type".to_owned(), "application/json".to_owned())];
    if !target.api_key.is_empty() {
        hdrs.push((
            "Authorization".to_owned(),
            format!("Bearer {}", target.api_key),
        ));
    }
    for (k, v) in &target.extra_headers {
        hdrs.push((k.clone(), v.clone()));
    }
    let url = if target.base_url.ends_with("/images/generations") {
        target.base_url.clone()
    } else {
        format!("{}/images/generations", target.base_url)
    };
    let req_bytes =
        serde_json::to_vec(&Value::Object(req_payload)).unwrap_or_else(|_| b"{}".to_vec());
    let resp = match request_bytes(
        "POST",
        &url,
        &hdrs,
        Some(req_bytes),
        DEFAULT_LLM_TIMEOUT_SECS,
        false,
        MAX_IMAGE_DOWNLOAD_BYTES,
    )
    .await
    {
        Ok(r) => r,
        Err(e) => {
            let status = if e.timed_out {
                StatusCode::GATEWAY_TIMEOUT
            } else {
                StatusCode::BAD_GATEWAY
            };
            return v4_status_problem(method, status, &e.detail, path, request_id);
        }
    };
    if !(200..300).contains(&resp.status) {
        let preview: String = String::from_utf8_lossy(&resp.body)
            .chars()
            .take(300)
            .collect();
        return v4_status_problem(
            method,
            StatusCode::BAD_GATEWAY,
            &format!("Image provider HTTP {}: {}", resp.status, preview.trim()),
            path,
            request_id,
        );
    }

    let parsed: Value = serde_json::from_slice(&resp.body).unwrap_or_else(|_| json!({}));
    let first = parsed
        .get("data")
        .and_then(Value::as_array)
        .and_then(|a| a.first());
    let revised_prompt = first
        .and_then(|f| f.get("revised_prompt"))
        .and_then(Value::as_str)
        .map(str::to_owned);

    let img_bytes = if let Some(b64) = first
        .and_then(|f| f.get("b64_json"))
        .and_then(Value::as_str)
    {
        match decode_base64_std(b64) {
            Ok(b) => b,
            Err(e) => return v4_internal_error(method, e, path, request_id),
        }
    } else if let Some(remote_url) = first.and_then(|f| f.get("url")).and_then(Value::as_str) {
        if let Err(err) =
            validate_public_fetch_url(remote_url, Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS"))
        {
            return v4_status_problem(method, StatusCode::BAD_GATEWAY, &err, path, request_id);
        }
        match request_bytes(
            "GET",
            remote_url,
            &[],
            None,
            60,
            true,
            MAX_IMAGE_DOWNLOAD_BYTES,
        )
        .await
        {
            Ok(r) if (200..300).contains(&r.status) => r.body,
            Ok(r) => {
                return v4_status_problem(
                    method,
                    StatusCode::BAD_GATEWAY,
                    &format!("Generated image download HTTP {}", r.status),
                    path,
                    request_id,
                )
            }
            Err(e) => {
                return v4_status_problem(
                    method,
                    StatusCode::BAD_GATEWAY,
                    &e.detail,
                    path,
                    request_id,
                )
            }
        }
    } else {
        return v4_status_problem(
            method,
            StatusCode::BAD_GATEWAY,
            "Image provider returned no image data",
            path,
            request_id,
        );
    };

    let ext = sniff_image_ext(&img_bytes);
    let mut out = Map::new();
    out.insert("model".to_owned(), Value::String(target.model_id));
    out.insert("provider_id".to_owned(), Value::String(target.provider_id));
    out.insert("prompt".to_owned(), Value::String(prompt.to_owned()));
    if let Some(rp) = revised_prompt {
        out.insert("revised_prompt".to_owned(), Value::String(rp));
    }

    if save {
        let images_dir = routes.uploads_dir().join("images");
        let filename = format!(
            "gen_{}_{}{ext}",
            now_millis(),
            random_hex(6).unwrap_or_else(|_| "0".to_owned())
        );
        let target_path = images_dir.join(&filename);
        let bytes_to_write = img_bytes;
        let write_res = tokio::task::spawn_blocking(move || -> std::io::Result<()> {
            std::fs::create_dir_all(&images_dir)?;
            std::fs::write(&target_path, &bytes_to_write)?;
            Ok(())
        })
        .await;
        match write_res {
            Ok(Ok(())) => {
                out.insert("filename".to_owned(), Value::String(filename.clone()));
                out.insert(
                    "url".to_owned(),
                    Value::String(format!("/api/images/{filename}")),
                );
                out.insert("saved".to_owned(), Value::Bool(true));
            }
            Ok(Err(e)) => {
                return v4_internal_error(
                    method,
                    &format!("Failed to save image: {e}"),
                    path,
                    request_id,
                )
            }
            Err(e) => return v4_internal_error(method, &e.to_string(), path, request_id),
        }
    } else {
        out.insert("saved".to_owned(), Value::Bool(false));
        out.insert("size_bytes".to_owned(), Value::from(img_bytes.len()));
    }

    v4_json_response(method, StatusCode::OK, &Value::Object(out), request_id)
}
