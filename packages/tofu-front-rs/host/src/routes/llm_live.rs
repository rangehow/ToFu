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
    validate_public_fetch_url_async, OutboundError, ResolvedProviderTarget,
};
use crate::routes::tasks::{clear_task_abort_requested, is_task_abort_requested};
use crate::routes::{
    now_millis, now_seconds, parse_json_body, random_hex, require_owner_id, sha256_hex,
    tenant_id_str, v4_bad_request, v4_forbidden, v4_internal_error, v4_json_response,
    v4_problem_with_code, v4_service_unavailable, v4_status_problem, v4_storage_problem,
    v4_unauthorized, NativeRoutes, RouteStorageError,
};
use crate::BoxBody;
use bytes::Bytes;
use http::header::{HeaderName, HeaderValue, LOCATION};
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::sync::Arc;
use tokio::sync::mpsc;

mod client_task;
mod direct_chat_billing;
pub(crate) mod task_journal;
use task_journal::{TaskJournal, TaskJournalMode};

const X_TOFU_TASK_ID: HeaderName = HeaderName::from_static("x-tofu-task-id");
const MAX_UPSTREAM_JSON_BYTES: usize = super::execution::MAX_AUXILIARY_RESPONSE_BYTES;
const MAX_IMAGE_DOWNLOAD_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_LLM_TIMEOUT_SECS: u64 = super::execution::AUXILIARY_TIMEOUT_SECS;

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

fn is_anthropic_protocol(protocol: &str) -> bool {
    matches!(protocol, "anthropic" | "anthropic_messages")
}

fn is_openai_chat_protocol(protocol: &str) -> bool {
    matches!(protocol, "openai" | "openai_chat")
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

    if is_anthropic_protocol(&target.protocol) {
        if !target.api_key.is_empty() {
            hdrs.push(("x-api-key".to_owned(), target.api_key.clone()));
        }
        if !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("anthropic-version"))
        {
            hdrs.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
        }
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
    if stream {
        body.insert("stream_options".to_owned(), json!({"include_usage": true}));
    }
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
    let url = tofu_core_utils::provider_endpoint::openai_chat(&target.base_url);
    let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    (url, hdrs, bytes)
}

pub(super) fn parse_blocking_completion(
    protocol: &str,
    body: &[u8],
) -> Result<Value, &'static str> {
    let raw = serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .ok_or("Provider returned invalid JSON.")?;
    let has_finish_reason = |value: &Value| {
        value
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty())
    };
    let terminal = if is_anthropic_protocol(protocol) {
        raw["content"].is_array() && has_finish_reason(&raw["stop_reason"])
    } else {
        let choice = &raw["choices"][0];
        choice["message"].is_object() && has_finish_reason(&choice["finish_reason"])
    };
    (terminal && raw["error"].is_null())
        .then_some(raw)
        .ok_or("Provider did not return a terminal completion.")
}

pub(crate) fn extract_completion_parts(protocol: &str, raw: &Value) -> (String, Value, String) {
    if is_anthropic_protocol(protocol) {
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
    model: &str,
    messages: &[Value],
    provider_id: Option<&str>,
    journal_mode: Option<TaskJournalMode>,
) -> Result<TaskJournal, RouteStorageError> {
    let mut journal = TaskJournal::new(
        Arc::clone(store),
        owner_id,
        task_id,
        conv_id,
        model,
        messages,
    );
    if let Some(mode) = journal_mode {
        journal.configure_headless(mode);
    }
    let mut details = json!({"model": model});
    if let Some(provider_id) = provider_id {
        details["provider_id"] = json!(provider_id);
    }
    journal.checkpoint("running", details).await?;
    Ok(journal)
}

/// Relay one headless provider stream and persist the same output for replay.
fn stream_headless_task(
    mut journal: TaskJournal,
    owner: i64,
    task_id: String,
    completion_id: String,
    target: ResolvedProviderTarget,
    request: (String, Vec<(String, String)>, Vec<u8>),
    chunk_kind: &'static str,
    request_id: &str,
) -> Response<BoxBody> {
    let (sender, receiver) = mpsc::channel::<Bytes>(64);
    let headers = HeaderValue::from_str(&task_id)
        .map(|header| vec![(X_TOFU_TASK_ID, header)])
        .unwrap_or_default();
    crate::spawn_task(async move {
        let (url, headers, body) = request;
        let (line_tx, mut lines) = mpsc::channel(64);
        let provider = crate::spawn_task(async move {
            stream_post_lines(&url, &headers, body, DEFAULT_LLM_TIMEOUT_SECS, line_tx).await
        });
        let mut content = String::new();
        let mut terminal_chunk = None;
        let mut aborted = false;
        while let Some(line) = lines.recv().await {
            if is_task_abort_requested(owner, &task_id) {
                aborted = true;
                break;
            }
            let Some(chunk) = translate_sse_line_to_openai_chunk(
                &target.protocol,
                &line,
                &completion_id,
                &target.model_id,
                chunk_kind,
            ) else {
                continue;
            };
            if let Some(delta) = &chunk.delta {
                if let Err(error) = journal.append_delta(delta).await {
                    if matches!(journal.adopt_durable_stop().await, Ok(true)) {
                        aborted = true;
                        break;
                    }
                    drop(lines);
                    clear_task_abort_requested(owner, &task_id);
                    let _ = sender.send(sse_task_error(&error.message)).await;
                    let _ = provider.await;
                    return;
                }
                content.push_str(delta);
            }
            if chunk.finish_reason.is_some() {
                terminal_chunk = Some(chunk);
            } else if !sender.is_closed() {
                let _ = sender.send(Bytes::from(chunk.frame)).await;
            }
        }
        drop(lines);
        let result = provider.await;
        aborted |= is_task_abort_requested(owner, &task_id);
        match journal.adopt_durable_stop().await {
            Ok(requested) => aborted |= requested,
            Err(error) => {
                clear_task_abort_requested(owner, &task_id);
                let _ = sender.send(sse_task_error(&error.message)).await;
                return;
            }
        }
        let (mut status, mut error) = if aborted {
            ("aborted", Some("Aborted by user".to_owned()))
        } else {
            let failure = provider_stream_failure(
                result,
                is_anthropic_protocol(&target.protocol) || terminal_chunk.is_some(),
            );
            (if failure.is_some() { "error" } else { "done" }, failure)
        };
        let mut details = json!({"content": content, "error": error});
        if status == "done" {
            if let Some(chunk) = &terminal_chunk {
                details["finishReason"] = json!(chunk.finish_reason);
            }
        }
        let mut settled = journal.checkpoint(status, details).await;
        if settled.is_err() && !aborted && matches!(journal.adopt_durable_stop().await, Ok(true)) {
            aborted = true;
            status = "aborted";
            error = None;
            settled = journal
                .checkpoint(status, json!({"content":content,"error":"Aborted by user"}))
                .await;
        }
        clear_task_abort_requested(owner, &task_id);
        match settled {
            Ok(()) => {
                if let Some(chunk) = terminal_chunk.filter(|_| status == "done") {
                    let _ = sender.send(Bytes::from(chunk.frame)).await;
                }
                if let Some(error) = error.filter(|_| !aborted) {
                    let _ = sender.send(sse_task_error(&error)).await;
                }
                let _ = sender.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
            }
            Err(error) => {
                let _ = sender.send(sse_task_error(&error.message)).await;
            }
        }
    });
    sse_channel_response(receiver, request_id, &headers)
}

fn sse_task_error(message: &str) -> Bytes {
    Bytes::from(format!(
        "data: {}\n\n",
        json!({"error": {"message": message}})
    ))
}

pub(super) fn provider_stream_failure(
    result: Result<Result<u16, OutboundError>, tokio::task::JoinError>,
    completed: bool,
) -> Option<String> {
    match result {
        Ok(Ok(code)) if (200..300).contains(&code) => {
            (!completed).then(|| "Provider stream closed before its completion frame.".to_owned())
        }
        Ok(Ok(code)) => Some(format!("Upstream provider returned HTTP {code}")),
        Ok(Err(error)) => Some(error.detail),
        Err(_) => Some("Provider stream closed before completion.".to_owned()),
    }
}

struct OpenAiRelayChunk {
    delta: Option<String>,
    frame: String,
    finish_reason: Option<String>,
}

fn translate_sse_line_to_openai_chunk(
    protocol: &str,
    line: &str,
    completion_id: &str,
    model: &str,
    object_kind: &str,
) -> Option<OpenAiRelayChunk> {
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
    if parsed.get("error").is_some_and(|error| !error.is_null()) {
        return None;
    }
    if is_anthropic_protocol(protocol) {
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
            return Some(OpenAiRelayChunk {
                delta: Some(delta_text.to_owned()),
                frame: format!("data: {chunk}\n\n"),
                finish_reason: None,
            });
        }
        return None;
    }
    // OpenAI-compatible SSE chunk
    let choice = parsed
        .get("choices")
        .and_then(Value::as_array)
        .and_then(|choices| choices.first());
    let delta = choice
        .and_then(|c| c.get("delta"))
        .and_then(|d| d.get("content"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let finish_reason = choice
        .and_then(|choice| choice.get("finish_reason"))
        .and_then(Value::as_str)
        .filter(|reason| !reason.is_empty())
        .map(str::to_owned);
    Some(OpenAiRelayChunk {
        delta,
        frame: format!("data: {data_str}\n\n"),
        finish_reason,
    })
}

/// Run one JSON completion through the shared provider request and response codecs.
pub(super) async fn auxiliary_chat_text(
    target: &ResolvedProviderTarget,
    endpoint: &str,
    messages: &[Value],
    max_tokens: u64,
) -> Result<String, StatusCode> {
    let (headers, body) = if target.protocol == "openai_responses" {
        let mut headers = target.extra_headers.clone();
        headers.retain(|(key, _)| {
            !key.eq_ignore_ascii_case("Content-Type") && !key.eq_ignore_ascii_case("Accept")
        });
        headers.extend([
            ("Content-Type".into(), "application/json".into()),
            ("Accept".into(), "application/json".into()),
        ]);
        let input = crate::llm_wire::responses_outbound::responses_out_messages_to_input(
            messages,
            &mut Map::new(),
            &Map::new(),
            false,
            false,
            &Default::default(),
            false,
            "auto",
        )
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        let mut envelope = crate::llm_wire::responses_outbound::build_responses_envelope(&json!({
            "body": {"model":target.wire_model,"max_tokens":max_tokens},
            "prof": {},
            "stream": false,
        }))
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        envelope["out"]["input"] = input["items"].clone();
        let body =
            serde_json::to_vec(&envelope["out"]).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
        (headers, body)
    } else {
        let (_, headers, body) = build_upstream_chat_request(
            target,
            messages,
            None,
            false,
            Some(0.0),
            Some(max_tokens),
            None,
        );
        (headers, body)
    };
    let response = request_bytes(
        "POST",
        endpoint,
        &headers,
        Some(body),
        DEFAULT_LLM_TIMEOUT_SECS,
        false,
        MAX_UPSTREAM_JSON_BYTES,
    )
    .await
    .map_err(|error| {
        if error.timed_out {
            StatusCode::GATEWAY_TIMEOUT
        } else {
            StatusCode::BAD_GATEWAY
        }
    })?;
    match response.status {
        200..=299 => {}
        402 => return Err(StatusCode::PAYMENT_REQUIRED),
        429 => return Err(StatusCode::TOO_MANY_REQUESTS),
        _ => return Err(StatusCode::BAD_GATEWAY),
    }
    let body: Value =
        serde_json::from_slice(&response.body).map_err(|_| StatusCode::BAD_GATEWAY)?;
    if target.protocol == "openai_responses" {
        if body["status"] != "completed" {
            return Err(StatusCode::BAD_GATEWAY);
        }
        let converted = crate::llm_wire::responses_inbound::responses_response_to_openai(
            &body,
            &Default::default(),
            false,
            &Default::default(),
        );
        return converted["choices"][0]["message"]["content"]
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .map(str::to_owned)
            .ok_or(StatusCode::BAD_GATEWAY);
    }
    Ok(extract_completion_parts(&target.protocol, &body).0)
}

fn structured_chat_selection(
    obj: &Map<String, Value>,
) -> Result<Option<tofu_model_routing::domain::NativeModelSelection>, &'static str> {
    if obj.get("model").is_none_or(Value::is_string) {
        return Ok(None);
    }
    if obj
        .get("routing")
        .and_then(Value::as_object)
        .is_some_and(|routing| {
            [
                "required_context",
                "price_budget",
                "cache_affinity_connection_id",
            ]
            .iter()
            .any(|key| routing.get(*key).is_some_and(|value| !value.is_null()))
        })
    {
        return Err("This chat route supports only preferred_provider_id in routing.");
    }
    let selection = ["model", "routing", "provider"]
        .into_iter()
        .filter_map(|key| obj.get(key).map(|value| (key.to_owned(), value.clone())))
        .collect();
    tofu_model_routing::domain::parse_native_model_selection(&Value::Object(selection))
        .map(Some)
        .map_err(|_| "Invalid structured model selection.")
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
    let structured = match structured_chat_selection(&obj) {
        Ok(selection) => selection,
        Err(message) => return v4_bad_request(method, message, path, request_id),
    };
    let target = match super::http_client::resolve_owner_chat_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        structured.as_ref(),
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
    let journal_mode = if conv_id.as_deref().is_none_or(str::is_empty)
        && routes.route_store().bound_sqlite_owner().is_some()
    {
        match (stream, target.protocol.as_str()) {
            (false, _) => Some(TaskJournalMode::Blocking),
            (true, p) if is_openai_chat_protocol(p) => Some(TaskJournalMode::Streaming),
            _ => None,
        }
    } else {
        None
    };
    let mut journal = match persist_task_upsert(
        &routes.store_arc(),
        owner_id,
        &task_id,
        conv_id.as_deref(),
        &target.model_id,
        &messages,
        Some(&target.provider_id),
        journal_mode,
    )
    .await
    {
        Ok(journal) => journal,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    let request = build_upstream_chat_request(
        &target,
        &messages,
        system_prompt,
        stream,
        temperature,
        max_tokens,
        tools,
    );
    if stream {
        return stream_headless_task(
            journal,
            owner_id,
            task_id,
            completion_id,
            target,
            request,
            "chat.completion.chunk",
            request_id,
        );
    }
    let (upstream_url, upstream_headers, upstream_body) = request;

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
            if let Err(error) = journal
                .checkpoint("error", json!({"error": e.detail}))
                .await
            {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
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
        if let Err(error) = journal.checkpoint("error", json!({"error": detail})).await {
            return v4_storage_problem(method, &error, path, request_id, false);
        }
        return v4_status_problem(method, StatusCode::BAD_GATEWAY, &detail, path, request_id);
    }

    let raw_json = match parse_blocking_completion(&target.protocol, &resp.body) {
        Ok(completion) => completion,
        Err(detail) => {
            if let Err(error) = journal.checkpoint("error", json!({"error": detail})).await {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
            return v4_status_problem(method, StatusCode::BAD_GATEWAY, detail, path, request_id);
        }
    };
    let (content, usage, finish_reason) = extract_completion_parts(&target.protocol, &raw_json);
    if let Err(error) = journal
        .checkpoint(
            "done",
            json!({"content": content, "usage": usage, "finishReason": finish_reason}),
        )
        .await
    {
        return v4_storage_problem(method, &error, path, request_id, false);
    }

    let mut out = canonical_openai_completion(
        &completion_id,
        &target.model_id,
        &content,
        &finish_reason,
        usage,
        (!is_anthropic_protocol(&target.protocol)).then_some(&raw_json),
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
    let mut max_tokens = obj.get("max_tokens").and_then(Value::as_u64);
    let system_prompt = obj.get("system").and_then(Value::as_str);
    let tools = obj.get("tools");
    let tenant = tenant_id_str(Some(ctx));

    let structured = match structured_chat_selection(&obj) {
        Ok(selection) => selection,
        Err(message) => return v4_bad_request(method, message, path, request_id),
    };
    let target = match super::http_client::resolve_owner_direct_chat_target(
        routes,
        owner_id,
        &tenant,
        requested_model,
        preferred_provider,
        structured.as_ref(),
        direct_chat_billing::has_wallet(ctx),
    )
    .await
    {
        Ok(t) => t,
        Err(msg) => return v4_service_unavailable(method, &msg, path, request_id),
    };
    let prepared_admission = if let Some(offer) = &target.paid_chat {
        let output = max_tokens.map_or(offer.output_limit, |asked| asked.min(offer.output_limit));
        if output == 0 {
            return v4_bad_request(method, "max_tokens must be positive", path, request_id);
        }
        max_tokens = Some(output);
        match direct_chat_billing::prepare(
            routes, ctx, owner_id, &tenant, &target, offer, output, headers, request_id,
        ) {
            Ok(prepared) => Some(prepared),
            Err(failure) => {
                return super::v4_problem(
                    method,
                    failure.status,
                    &failure.code,
                    &failure.title,
                    &failure.detail,
                    path,
                    request_id,
                )
            }
        }
    } else {
        None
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
    let (admission_task, admission_receipt) = if let Some(prepared) = prepared_admission {
        let (admitted, receipt) = tokio::sync::oneshot::channel();
        (Some((prepared, admitted)), Some(receipt))
    } else {
        (None, None)
    };
    crate::spawn_task(async move {
        // The provider exchange and settlement share one owning task, including
        // when the HTTP caller disconnects during wallet admission.
        let settlement = if let Some((prepared, admitted)) = admission_task {
            match prepared.admit().await {
                Ok(settlement) => {
                    let _ = admitted.send(Ok(()));
                    Some(settlement)
                }
                Err(error) => {
                    let _ = admitted.send(Err(error));
                    return;
                }
            }
        } else {
            None
        };
        let (line_tx, mut line_rx) = mpsc::channel::<String>(64);
        let fut = crate::spawn_task(async move {
            stream_post_lines(
                &upstream_url,
                &upstream_headers,
                upstream_body,
                DEFAULT_LLM_TIMEOUT_SECS,
                line_tx,
            )
            .await
        });
        let mut terminal_chunk = None;
        let mut anthropic_stopped = false;
        let mut paid_usage = tofu_contracts::direct_model_pricing::OpenAiChatUsage::default();
        while let Some(line) = line_rx.recv().await {
            if settlement.is_some() {
                paid_usage.observe(&line);
            }
            if is_anthropic_protocol(&protocol) {
                anthropic_stopped |= line
                    .trim()
                    .strip_prefix("data:")
                    .and_then(|data| serde_json::from_str::<Value>(data.trim()).ok())
                    .is_some_and(|event| event["type"] == "message_stop");
            }
            if let Some(chunk) = translate_sse_line_to_openai_chunk(
                &protocol,
                &line,
                &completion_id,
                &model_id,
                "chat.completion.chunk",
            ) {
                if chunk.finish_reason.is_some() {
                    terminal_chunk = Some(chunk);
                } else if tx.send(Bytes::from(chunk.frame)).await.is_err() && settlement.is_none() {
                    break;
                }
            }
        }
        drop(line_rx);
        let failure =
            provider_stream_failure(fut.await, anthropic_stopped || terminal_chunk.is_some());
        if let Some(failure) = failure.as_ref() {
            let _ = tx.send(sse_task_error(failure)).await;
        }
        let paid_ok = if let Some(settlement) = settlement {
            let usage = terminal_chunk
                .as_ref()
                .filter(|_| failure.is_none())
                .and_then(|chunk| chunk.finish_reason.as_deref())
                .and_then(|reason| paid_usage.finish(reason));
            if let Err(error) = direct_chat_billing::settle_stream_usage(settlement, usage).await {
                let _ = tx.send(direct_chat_billing::error_event(&error)).await;
                false
            } else {
                true
            }
        } else {
            true
        };
        if let Some(chunk) = terminal_chunk.filter(|_| failure.is_none() && paid_ok) {
            let _ = tx.send(Bytes::from(chunk.frame)).await;
        }
        let _ = tx.send(Bytes::from_static(b"data: [DONE]\n\n")).await;
    });

    if let Some(receipt) = admission_receipt {
        if let Err(failure) = receipt
            .await
            .unwrap_or_else(|_| Err(direct_chat_billing::unavailable()))
        {
            return super::v4_problem(
                method,
                failure.status,
                &failure.code,
                &failure.title,
                &failure.detail,
                path,
                request_id,
            );
        }
    }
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

    let client_tools = obj.get("tools").filter(|tools| {
        tools
            .as_array()
            .is_some_and(|rows| rows.iter().any(Value::is_object))
    });
    if client_tools.is_some() && !is_async && !stream {
        return v4_bad_request(
            method,
            "Client tools require stream=true or async=true.",
            path,
            request_id,
        );
    }
    let preferred_provider = obj
        .get("routing")
        .and_then(|routing| routing["preferred_provider_id"].as_str())
        .or(preferred_provider);
    let tenant = tenant_id_str(Some(ctx));
    let store = routes.route_store();
    let conversation_bound = ["conversation_id", "conv_id"].iter().any(|field| {
        obj.get(*field)
            .is_some_and(|value| !value.is_null() && value != "")
    });
    let standalone_text = obj.get("model").is_some_and(Value::is_object)
        && trajectory == "none"
        && !conversation_bound
        && obj
            .get("tools")
            .is_none_or(|tools| tools.is_null() || tools.as_array().is_some_and(Vec::is_empty))
        && obj.keys().all(|key| {
            matches!(
                key.as_str(),
                "model"
                    | "routing"
                    | "messages"
                    | "temperature"
                    | "max_tokens"
                    | "system"
                    | "system_prompt"
                    | "async"
                    | "stream"
                    | "trajectory"
                    | "conversation_id"
                    | "conv_id"
                    | "tools"
            )
        })
        && messages.iter().all(|message| {
            matches!(
                message["role"].as_str(),
                Some("system" | "user" | "assistant")
            ) && message["content"].is_string()
        });
    let async_text = standalone_text
        && is_async
        && obj.get("stream").is_none_or(|value| value == false)
        && obj.get("async").is_none_or(Value::is_boolean);
    let wallet_enabled = (client_tools.is_some() || async_text)
        && direct_chat_billing::has_wallet(ctx)
        && super::billing::billing_enabled(&routes.data_dir());
    let bound_sqlite = store.bound_sqlite_owner().is_some();
    let wallet_tenant = wallet_enabled
        .then(|| store.bound_tofudb_tenant())
        .flatten();
    let wallet_async_text =
        wallet_enabled && async_text && (bound_sqlite || wallet_tenant.is_some());
    let empty_tools = Value::Array(Vec::new());
    let session_tools = client_tools.or(wallet_async_text.then_some(&empty_tools));
    let sqlite_session = session_tools.is_some() && bound_sqlite;
    let tofudb_tenant = wallet_tenant.filter(|_| session_tools.is_some());
    let scoped_session = sqlite_session || tofudb_tenant.is_some();
    let prefix = if scoped_session {
        tofu_contracts::headless_client_sqlite::TASK_PREFIX
    } else {
        "agent_"
    };
    let mut task_id = format!(
        "{prefix}{}",
        random_hex(12).unwrap_or_else(|_| format!("{}", now_millis()))
    );
    if let Some(tools) = session_tools {
        let target = if scoped_session {
            if !tenant.is_empty() || conversation_bound {
                let detail = if wallet_async_text {
                    "Wallet-backed text sessions require a standalone request under the configured owner."
                } else if sqlite_session {
                    "SQLite client tools require a standalone owner request."
                } else {
                    "Wallet-backed client tools require a standalone request under the configured owner."
                };
                return super::v4_problem_with_code(
                    method,
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "database_unsupported",
                    detail,
                    path,
                    request_id,
                );
            }
            let mut birth_nonce = None;
            let mut replay_digest = None;
            if headers.contains_key("idempotency-key") {
                match direct_chat_billing::scoped_headless_birth(
                    owner_id,
                    ctx,
                    headers,
                    tofudb_tenant,
                ) {
                    Ok((id, nonce)) => {
                        task_id = id;
                        birth_nonce = Some(nonce);
                    }
                    Err(error) => {
                        return super::v4_problem(
                            method,
                            error.status,
                            &error.code,
                            &error.title,
                            &error.detail,
                            path,
                            request_id,
                        )
                    }
                }
                let digest = sha256_hex(
                    tofu_contracts::legacy_json::canonical_json_str(&json!([is_async, obj]))
                        .as_bytes(),
                );
                if let Some(response) = client_task::replay(
                    routes, ctx, owner_id, &task_id, &digest, is_async, method, path, request_id,
                )
                .await
                {
                    return response;
                }
                replay_digest = Some(digest);
            }
            let selection = match structured_chat_selection(&obj) {
                Ok(Some(selection)) => selection,
                Ok(None) => {
                    return v4_bad_request(
                        method,
                        "Scoped client tools require a structured model selection.",
                        path,
                        request_id,
                    )
                }
                Err(detail) => return v4_bad_request(method, detail, path, request_id),
            };
            let target = match super::http_client::resolve_owner_headless_chat_target(
                routes, owner_id, &tenant, &selection, direct_chat_billing::has_wallet(ctx), tofudb_tenant.is_some(),
            ).await {
                Ok(target) => target,
                Err(detail) if tofudb_tenant.is_some() => return v4_problem_with_code(
                    method, StatusCode::SERVICE_UNAVAILABLE, "headless_wallet_route_unavailable",
                    &format!("{detail} Standalone wallet requests need an explicit zero-price deployment or a priced OpenAI Chat or Anthropic Messages deployment on a local identity."),
                    path, request_id,
                ),
                Err(detail) => return v4_service_unavailable(method, &detail, path, request_id),
            };
            let billing = if let Some(offer) = &target.paid_chat {
                let output =
                    max_tokens.map_or(offer.output_limit, |asked| asked.min(offer.output_limit));
                if output == 0 {
                    return v4_bad_request(
                        method,
                        "max_tokens must be positive.",
                        path,
                        request_id,
                    );
                }
                let Some(paid) = direct_chat_billing::paid_headless_route(
                    routes,
                    ctx,
                    owner_id,
                    &target,
                    offer,
                    output,
                    tofudb_tenant,
                ) else {
                    return v4_service_unavailable(
                        method,
                        "The native wallet owner cannot admit this request.",
                        path,
                        request_id,
                    );
                };
                Some(Box::new(paid))
            } else {
                None
            };
            client_task::Provider::ScopedClientTools {
                target,
                billing,
                birth_nonce,
                replay_digest,
                tofudb_tenant,
            }
        } else {
            match obj.get("model").and_then(Value::as_object) {
                Some(model) => match client_task::owner_route(
                    model,
                    obj.get("routing"),
                    preferred_provider,
                    &tenant,
                ) {
                    Ok(target) => target,
                    Err(message) => return v4_bad_request(method, message, path, request_id),
                },
                None => match resolve_owner_provider_target(
                    routes,
                    owner_id,
                    &tenant,
                    requested_model,
                    preferred_provider,
                    "chat",
                )
                .await
                {
                    Ok(target) => client_task::Provider::Direct(target),
                    Err(message) => {
                        return v4_service_unavailable(method, &message, path, request_id)
                    }
                },
            }
        };
        return client_task::start(
            routes,
            ctx,
            owner_id,
            &task_id,
            conv_id.as_deref(),
            messages,
            system_prompt,
            tools,
            target,
            temperature,
            max_tokens,
            is_async,
            method,
            path,
            request_id,
        )
        .await;
    }
    let free_standalone_agent = standalone_text
        && !is_async
        && !stream
        && ["async", "stream"]
            .iter()
            .all(|key| obj.get(*key).is_none_or(|value| value == false));
    let target_res = if obj.get("model").is_some_and(Value::is_object) {
        let selection = match structured_chat_selection(&obj) {
            Ok(Some(selection)) => selection,
            Ok(None) => {
                return v4_bad_request(
                    method,
                    "Expected a structured model selection.",
                    path,
                    request_id,
                )
            }
            Err(message) => return v4_bad_request(method, message, path, request_id),
        };
        super::http_client::resolve_owner_free_local_chat_selection(
            routes, owner_id, &tenant, &selection,
        )
        .await
    } else {
        resolve_owner_provider_target(
            routes,
            owner_id,
            &tenant,
            requested_model,
            preferred_provider,
            "chat",
        )
        .await
    };
    let model_label = target_res
        .as_ref()
        .map(|target| target.model_id.as_str())
        .unwrap_or(requested_model.unwrap_or(""));
    if !is_async {
        if let Err(ref message) = target_res {
            return v4_service_unavailable(method, message, path, request_id);
        }
    }
    let mut journal = match persist_task_upsert(
        &routes.store_arc(),
        owner_id,
        &task_id,
        conv_id.as_deref(),
        model_label,
        &messages,
        None,
        (free_standalone_agent && bound_sqlite).then_some(TaskJournalMode::FreeAgent),
    )
    .await
    {
        Ok(journal) => journal,
        Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
    };

    if is_async {
        let system = system_prompt.map(str::to_owned);
        crate::spawn_task(async move {
            let (status, details) = match target_res {
                Err(message) => ("error", json!({"error": message})),
                Ok(target) => {
                    let (url, headers, body) = build_upstream_chat_request(
                        &target,
                        &messages,
                        system.as_deref(),
                        false,
                        temperature,
                        max_tokens,
                        None,
                    );
                    let result = request_bytes(
                        "POST",
                        &url,
                        &headers,
                        Some(body),
                        DEFAULT_LLM_TIMEOUT_SECS,
                        false,
                        MAX_UPSTREAM_JSON_BYTES,
                    )
                    .await;
                    match result {
                        Ok(response) if (200..300).contains(&response.status) => {
                            match parse_blocking_completion(&target.protocol, &response.body) {
                                Ok(raw) => {
                                    let (content, usage, finish_reason) =
                                        extract_completion_parts(&target.protocol, &raw);
                                    (
                                        "done",
                                        json!({"content": content, "usage": usage, "finishReason": finish_reason}),
                                    )
                                }
                                Err(detail) => ("error", json!({"error": detail})),
                            }
                        }
                        Ok(response) => (
                            "error",
                            json!({"error": format!("Upstream HTTP {}", response.status)}),
                        ),
                        Err(error) => ("error", json!({"error": error.detail})),
                    }
                }
            };
            if let Err(error) = journal.checkpoint(status, details).await {
                eprintln!("Headless task settlement failed: {}", error.code);
            }
        });

        return client_task::accepted(method, &task_id, request_id);
    }

    let target = match target_res {
        Ok(t) => t,
        Err(msg) => return v4_service_unavailable(method, &msg, path, request_id),
    };

    let request = build_upstream_chat_request(
        &target,
        &messages,
        system_prompt,
        stream,
        temperature,
        max_tokens,
        obj.get("tools"),
    );
    if stream {
        return stream_headless_task(
            journal,
            owner_id,
            task_id.clone(),
            task_id,
            target,
            request,
            "agent.run.chunk",
            request_id,
        );
    }
    let (upstream_url, upstream_headers, upstream_body) = request;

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
            if let Err(error) = journal
                .checkpoint("error", json!({"error": e.detail}))
                .await
            {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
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
        if let Err(error) = journal.checkpoint("error", json!({"error": detail})).await {
            return v4_storage_problem(method, &error, path, request_id, false);
        }
        return v4_status_problem(method, StatusCode::BAD_GATEWAY, &detail, path, request_id);
    }
    let raw = match parse_blocking_completion(&target.protocol, &resp.body) {
        Ok(completion) => completion,
        Err(detail) => {
            if let Err(error) = journal.checkpoint("error", json!({"error": detail})).await {
                return v4_storage_problem(method, &error, path, request_id, false);
            }
            return v4_status_problem(method, StatusCode::BAD_GATEWAY, detail, path, request_id);
        }
    };
    let (content, usage, finish_reason) = extract_completion_parts(&target.protocol, &raw);
    if let Err(error) = journal
        .checkpoint(
            "done",
            json!({"content": content, "usage": usage, "finishReason": finish_reason}),
        )
        .await
    {
        return v4_storage_problem(method, &error, path, request_id, false);
    }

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

pub(super) fn decode_base64_std(input: &str) -> Result<Vec<u8>, &'static str> {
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

pub(crate) async fn generate_image_for_owner(
    routes: &NativeRoutes,
    owner_id: i64,
    tenant: &str,
    obj: &Map<String, Value>,
    method: &Method,
    path: &str,
    request_id: &str,
) -> Response<BoxBody> {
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
                        if let Err(err) = validate_public_fetch_url_async(
                            trimmed,
                            Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS"),
                        )
                        .await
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

    // Delegate v2 owners through the unified multimodal generation engine so
    // OpenAI, Google Gemini/Imagen, MiniMax, DashScope, and Volcengine Ark
    // all share one adapter/ledger/asset pipeline.
    if let Some(resp) = super::media_generations::try_execute_legacy_image_generate(
        routes, owner_id, tenant, None, obj, method, path, request_id,
    )
    .await
    {
        return resp;
    }

    let target = match resolve_owner_provider_target(
        routes,
        owner_id,
        tenant,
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
    if let Some(res) = obj
        .get("resolution")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            obj.get("size")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
    {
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
            validate_public_fetch_url_async(remote_url, Some("TOFU_IMAGE_FETCH_ALLOW_HOSTS")).await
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
        let write_res = crate::spawn_blocking(move || -> std::io::Result<()> {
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
    let tenant = tenant_id_str(Some(ctx));
    generate_image_for_owner(routes, owner_id, &tenant, &obj, method, path, request_id).await
}

#[cfg(test)]
mod stream_options_tests {
    use super::*;

    #[test]
    fn openai_streaming_request_always_includes_usage_stream_options() {
        let target = ResolvedProviderTarget {
            model_id: "gpt-4.1".into(),
            wire_model: "gpt-4.1".into(),
            provider_id: "openai".into(),
            base_url: "https://api.openai.com/v1".into(),
            protocol: "openai".into(),
            api_key: "sk-test".into(),
            extra_headers: Vec::new(),
            paid_chat: None,
        };
        let messages = vec![json!({"role": "user", "content": "hi"})];
        let (_, _, stream_body) =
            build_upstream_chat_request(&target, &messages, None, true, None, None, None);
        let parsed: Value = serde_json::from_slice(&stream_body).unwrap();
        assert_eq!(parsed["stream"], json!(true));
        assert_eq!(parsed["stream_options"], json!({"include_usage": true}));

        let (_, _, sync_body) =
            build_upstream_chat_request(&target, &messages, None, false, None, None, None);
        let parsed_sync: Value = serde_json::from_slice(&sync_body).unwrap();
        assert!(parsed_sync.get("stream_options").is_none());
    }
}
