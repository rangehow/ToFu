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
use task_journal::{PendingDeltaFuture, TaskJournal, TaskJournalMode};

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

pub(crate) fn is_anthropic_protocol(protocol: &str) -> bool {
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

pub(crate) fn is_responses_protocol(protocol: &str) -> bool {
    matches!(
        protocol.trim().to_ascii_lowercase().as_str(),
        "openai_responses" | "responses"
    )
}

#[derive(Default)]
pub(crate) struct UpstreamChatOptions<'a> {
    pub system_value: Option<&'a Value>,
    pub temperature: Option<f64>,
    pub max_tokens: Option<u64>,
    pub max_completion_tokens: Option<u64>,
    pub top_p: Option<f64>,
    pub top_k: Option<u64>,
    pub stop: Option<&'a Value>,
    pub seed: Option<i64>,
    pub presence_penalty: Option<f64>,
    pub frequency_penalty: Option<f64>,
    pub tools: Option<&'a Value>,
    pub tool_choice: Option<&'a Value>,
    pub parallel_tool_calls: Option<bool>,
    pub response_format: Option<&'a Value>,
    pub reasoning_effort: Option<&'a str>,
    pub reasoning: Option<&'a Value>,
    pub thinking: Option<&'a Value>,
    pub user: Option<&'a str>,
    pub metadata: Option<&'a Value>,
    pub service_tier: Option<&'a str>,
    pub store: Option<bool>,
    pub anthropic_beta: Option<&'a str>,
    pub opencode_session: Option<&'a str>,
    pub mt_session_id: Option<&'a str>,
    pub input_is_anthropic: bool,
}

fn format_compat_session_uuid(seed: &str) -> String {
    let hex = sha256_hex(format!("tofu-compat-session:{seed}").as_bytes());
    let b = u8::from_str_radix(&hex[16..18], 16).unwrap_or(0);
    let variant = format!("{:02x}", (b & 0x3f) | 0x80);
    format!(
        "{}-{}-5{}-{}{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        variant,
        &hex[18..20],
        &hex[20..32]
    )
}

pub(crate) fn apply_session_affinity_headers(
    hdrs: &mut Vec<(String, String)>,
    target: &ResolvedProviderTarget,
    opencode_session: Option<&str>,
    mt_session_id: Option<&str>,
    user: Option<&str>,
) {
    if let Some(session) = opencode_session.map(str::trim).filter(|s| !s.is_empty()) {
        if !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
        {
            hdrs.push(("x-opencode-session".to_owned(), session.to_owned()));
        }
    }
    if let Some(session) = mt_session_id.map(str::trim).filter(|s| !s.is_empty()) {
        if !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("mt-session-id"))
        {
            hdrs.push(("Mt-Session-Id".to_owned(), session.to_owned()));
        }
    }
    let is_opencode_go = target.provider_id.eq_ignore_ascii_case("opencode_go")
        || target
            .base_url
            .to_ascii_lowercase()
            .contains("opencode.ai/inference/go");
    if is_opencode_go
        && !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("x-opencode-session"))
    {
        let fallback_seed = user
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{}:{}", target.provider_id, target.wire_model));
        hdrs.push((
            "x-opencode-session".to_owned(),
            format_compat_session_uuid(&fallback_seed),
        ));
    }
}

fn flatten_text_blocks(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| match b {
                Value::String(s) => Some(s.as_str()),
                Value::Object(obj) => obj
                    .get("text")
                    .or_else(|| obj.get("content"))
                    .and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn openai_tool_to_anthropic(tool: &Value) -> Option<Value> {
    let obj = tool.as_object()?;
    if obj.contains_key("input_schema") && obj.get("name").and_then(Value::as_str).is_some() {
        return Some(tool.clone());
    }
    if obj.get("type").and_then(Value::as_str) == Some("function") {
        let func = obj
            .get("function")
            .and_then(Value::as_object)
            .unwrap_or(obj);
        let name = func.get("name").and_then(Value::as_str)?;
        let mut out = Map::new();
        out.insert("name".into(), Value::String(name.to_owned()));
        if let Some(desc) = func.get("description").and_then(Value::as_str) {
            out.insert("description".into(), Value::String(desc.to_owned()));
        }
        let schema = func
            .get("parameters")
            .or_else(|| func.get("input_schema"))
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        out.insert("input_schema".into(), schema);
        if let Some(cc) = obj
            .get("cache_control")
            .or_else(|| func.get("cache_control"))
        {
            out.insert("cache_control".into(), cc.clone());
        }
        return Some(Value::Object(out));
    }
    Some(tool.clone())
}

fn anthropic_tool_to_openai(tool: &Value) -> Option<Value> {
    let obj = tool.as_object()?;
    if obj.get("type").and_then(Value::as_str) == Some("function")
        && obj.get("function").is_some_and(Value::is_object)
    {
        return Some(tool.clone());
    }
    if let Some(name) = obj.get("name").and_then(Value::as_str) {
        let mut func = Map::new();
        func.insert("name".into(), Value::String(name.to_owned()));
        if let Some(desc) = obj.get("description").and_then(Value::as_str) {
            func.insert("description".into(), Value::String(desc.to_owned()));
        }
        let params = obj
            .get("input_schema")
            .or_else(|| obj.get("parameters"))
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}}));
        func.insert("parameters".into(), params);
        return Some(json!({ "type": "function", "function": Value::Object(func) }));
    }
    Some(tool.clone())
}

fn openai_tool_choice_to_anthropic(
    choice: &Value,
    parallel_tool_calls: Option<bool>,
) -> Option<Value> {
    let disable_parallel = parallel_tool_calls.map(|p| !p);
    let mut out = match choice {
        Value::String(s) => match s.as_str() {
            "auto" => json!({"type": "auto"}),
            "required" | "any" => json!({"type": "any"}),
            "none" => json!({"type": "none"}),
            _ => return None,
        },
        Value::Object(obj) => {
            if let Some(t) = obj.get("type").and_then(Value::as_str) {
                match t {
                    "auto" | "any" | "none" | "tool" => choice.clone(),
                    "function" => {
                        let name = obj
                            .get("function")
                            .and_then(|f| f.get("name"))
                            .or_else(|| obj.get("name"))
                            .and_then(Value::as_str)?;
                        json!({"type": "tool", "name": name})
                    }
                    _ => choice.clone(),
                }
            } else {
                choice.clone()
            }
        }
        _ => return None,
    };
    if let (Some(dp), Some(map)) = (disable_parallel, out.as_object_mut()) {
        if map.get("type").and_then(Value::as_str) != Some("none") {
            map.entry("disable_parallel_tool_use".to_owned())
                .or_insert(Value::Bool(dp));
        }
    }
    Some(out)
}

fn anthropic_tool_choice_to_openai(choice: &Value) -> Value {
    let Some(obj) = choice.as_object() else {
        return choice.clone();
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("auto") => Value::String("auto".into()),
        Some("any") => Value::String("required".into()),
        Some("none") => Value::String("none".into()),
        Some("tool") => {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                json!({"type": "function", "function": {"name": name}})
            } else {
                Value::String("required".into())
            }
        }
        _ => choice.clone(),
    }
}

fn convert_openai_content_part_to_anthropic(part: &Value) -> Option<Value> {
    let obj = part.as_object()?;
    match obj.get("type").and_then(Value::as_str) {
        Some("text") => Some(part.clone()),
        Some("image_url") => {
            let url_str = obj
                .get("image_url")
                .and_then(|v| v.as_str().or_else(|| v.get("url").and_then(Value::as_str)))?;
            if let Some(rest) = url_str.strip_prefix("data:") {
                if let Some((meta, data)) = rest.split_once(',') {
                    let media_type = meta.split(';').next().unwrap_or("image/png");
                    return Some(json!({
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": media_type,
                            "data": data,
                        }
                    }));
                }
            }
            Some(json!({
                "type": "image",
                "source": { "type": "url", "url": url_str }
            }))
        }
        _ => Some(part.clone()),
    }
}

fn convert_messages_to_anthropic(
    messages: &[Value],
    system_value: Option<&Value>,
) -> (Option<Value>, Vec<Value>) {
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut system_was_array = false;
    if let Some(sv) = system_value {
        match sv {
            Value::String(s) if !s.trim().is_empty() => {
                system_blocks.push(json!({"type": "text", "text": s}));
            }
            Value::Array(arr) => {
                system_was_array = true;
                for item in arr {
                    if item.is_object() {
                        system_blocks.push(item.clone());
                    } else if let Some(s) = item.as_str() {
                        if !s.trim().is_empty() {
                            system_blocks.push(json!({"type": "text", "text": s}));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let mut anth_msgs: Vec<Value> = Vec::new();
    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        if matches!(role, "system" | "developer") {
            match m.get("content") {
                Some(Value::String(txt)) if !txt.trim().is_empty() => {
                    system_blocks.push(json!({"type": "text", "text": txt}));
                }
                Some(Value::Array(blocks)) => {
                    system_was_array = true;
                    for b in blocks {
                        if b.is_object() {
                            system_blocks.push(b.clone());
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if role == "tool" {
            let tool_use_id = m
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or("tool_call")
                .to_owned();
            let content = m
                .get("content")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let block = json!({
                "type": "tool_result",
                "tool_use_id": tool_use_id,
                "content": content,
            });
            // Merge consecutive tool_result turns into a single Anthropic user message.
            if let Some(last) = anth_msgs.last_mut() {
                if last.get("role").and_then(Value::as_str) == Some("user") {
                    if let Some(arr) = last.get_mut("content").and_then(Value::as_array_mut) {
                        if arr
                            .first()
                            .and_then(|b| b.get("type"))
                            .and_then(Value::as_str)
                            == Some("tool_result")
                        {
                            arr.push(block);
                            continue;
                        }
                    }
                }
            }
            anth_msgs.push(json!({"role": "user", "content": [block]}));
            continue;
        }
        let mapped_role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        if mapped_role == "assistant" {
            if let Some(tool_calls) = m.get("tool_calls").and_then(Value::as_array) {
                if !tool_calls.is_empty() {
                    let mut blocks = Vec::new();
                    if let Some(c) = m.get("content") {
                        match c {
                            Value::String(s) if !s.is_empty() => {
                                blocks.push(json!({"type": "text", "text": s}));
                            }
                            Value::Array(arr) => blocks.extend(arr.iter().cloned()),
                            _ => {}
                        }
                    }
                    for tc in tool_calls {
                        let id = tc.get("id").and_then(Value::as_str).unwrap_or("toolu_0");
                        let func = tc.get("function").unwrap_or(tc);
                        let name = func.get("name").and_then(Value::as_str).unwrap_or("");
                        let input: Value = match func.get("arguments") {
                            Some(Value::String(raw)) => {
                                serde_json::from_str(raw).unwrap_or_else(|_| json!({}))
                            }
                            Some(other) if other.is_object() => other.clone(),
                            _ => json!({}),
                        };
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": id,
                            "name": name,
                            "input": input,
                        }));
                    }
                    anth_msgs.push(json!({"role": "assistant", "content": blocks}));
                    continue;
                }
            }
        }
        let content = match m.get("content") {
            Some(Value::Array(parts)) => Value::Array(
                parts
                    .iter()
                    .filter_map(convert_openai_content_part_to_anthropic)
                    .collect(),
            ),
            Some(Value::Null) | None => Value::String(String::new()),
            Some(other) => other.clone(),
        };
        anth_msgs.push(json!({ "role": mapped_role, "content": content }));
    }
    if anth_msgs.is_empty() {
        anth_msgs.push(json!({"role": "user", "content": ""}));
    }

    let final_system = if system_blocks.is_empty() {
        None
    } else if system_was_array
        || system_blocks
            .iter()
            .any(|b| b.get("cache_control").is_some())
    {
        Some(Value::Array(system_blocks))
    } else if system_blocks.len() == 1 {
        system_blocks[0]
            .get("text")
            .and_then(Value::as_str)
            .map(|s| Value::String(s.to_owned()))
    } else {
        let joined = system_blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n\n");
        Some(Value::String(joined))
    };
    (final_system, anth_msgs)
}

fn convert_messages_to_openai(
    messages: &[Value],
    system_value: Option<&Value>,
    input_is_anthropic: bool,
) -> Vec<Value> {
    let mut final_msgs = Vec::with_capacity(messages.len() + 1);
    if let Some(sv) = system_value {
        let sp = flatten_text_blocks(sv);
        let sp = sp.trim();
        if !sp.is_empty() {
            let already_has_system = messages
                .first()
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                .is_some_and(|r| matches!(r, "system" | "developer"));
            if !already_has_system {
                final_msgs.push(json!({"role": "system", "content": sp}));
            }
        }
    }
    if !input_is_anthropic {
        final_msgs.extend(messages.iter().cloned());
        return final_msgs;
    }

    for m in messages {
        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
        let Some(blocks) = m.get("content").and_then(Value::as_array) else {
            final_msgs.push(m.clone());
            continue;
        };
        if role == "assistant" {
            let mut text_parts = Vec::new();
            let mut tool_calls = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            text_parts.push(t.to_owned());
                        }
                    }
                    Some("tool_use") => {
                        let id = b.get("id").and_then(Value::as_str).unwrap_or("call_0");
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("");
                        let args = serde_json::to_string(
                            b.get("input").unwrap_or(&Value::Object(Map::new())),
                        )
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
            let mut out = Map::new();
            out.insert("role".into(), Value::String("assistant".into()));
            if text_parts.is_empty() && !tool_calls.is_empty() {
                out.insert("content".into(), Value::Null);
            } else {
                out.insert("content".into(), Value::String(text_parts.join("")));
            }
            if !tool_calls.is_empty() {
                out.insert("tool_calls".into(), Value::Array(tool_calls));
            }
            final_msgs.push(Value::Object(out));
        } else {
            let mut other_parts = Vec::new();
            for b in blocks {
                match b.get("type").and_then(Value::as_str) {
                    Some("tool_result") => {
                        let id = b
                            .get("tool_use_id")
                            .and_then(Value::as_str)
                            .unwrap_or("call_0");
                        let content_text = match b.get("content") {
                            Some(Value::String(s)) => s.clone(),
                            Some(v) => flatten_text_blocks(v),
                            None => String::new(),
                        };
                        final_msgs.push(json!({
                            "role": "tool",
                            "tool_call_id": id,
                            "content": content_text,
                        }));
                    }
                    Some("image") => {
                        if let Some(src) = b.get("source").and_then(Value::as_object) {
                            let url = if src.get("type").and_then(Value::as_str) == Some("base64") {
                                let mt = src
                                    .get("media_type")
                                    .and_then(Value::as_str)
                                    .unwrap_or("image/png");
                                let data = src.get("data").and_then(Value::as_str).unwrap_or("");
                                format!("data:{mt};base64,{data}")
                            } else {
                                src.get("url")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned()
                            };
                            other_parts
                                .push(json!({"type": "image_url", "image_url": {"url": url}}));
                        }
                    }
                    _ => other_parts.push(b.clone()),
                }
            }
            if !other_parts.is_empty() {
                final_msgs.push(json!({ "role": role, "content": other_parts }));
            }
        }
    }
    final_msgs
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
    let sys_val = system_prompt.map(|s| Value::String(s.to_owned()));
    let opts = UpstreamChatOptions {
        system_value: sys_val.as_ref(),
        temperature,
        max_tokens,
        tools,
        ..UpstreamChatOptions::default()
    };
    build_upstream_chat_request_with_options(target, messages, stream, &opts)
}

pub(crate) fn build_upstream_chat_request_with_options(
    target: &ResolvedProviderTarget,
    messages: &[Value],
    stream: bool,
    opts: &UpstreamChatOptions<'_>,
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
        opts.opencode_session,
        opts.mt_session_id,
        opts.user,
    );

    if is_anthropic_protocol(&target.protocol) {
        if !target.api_key.is_empty()
            && !hdrs.iter().any(|(name, _)| {
                name.eq_ignore_ascii_case("x-api-key") || name.eq_ignore_ascii_case("authorization")
            })
        {
            hdrs.push(("x-api-key".to_owned(), target.api_key.clone()));
        }
        if !hdrs
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("anthropic-version"))
        {
            hdrs.push(("anthropic-version".to_owned(), "2023-06-01".to_owned()));
        }
        if let Some(beta) = opts.anthropic_beta.map(str::trim).filter(|s| !s.is_empty()) {
            if !hdrs
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("anthropic-beta"))
            {
                hdrs.push(("anthropic-beta".to_owned(), beta.to_owned()));
            }
        }
        let (system_val, anth_msgs) = convert_messages_to_anthropic(messages, opts.system_value);
        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(target.wire_model.clone()));
        body.insert("messages".to_owned(), Value::Array(anth_msgs));
        let thinking_val = if let Some(th) = opts.thinking {
            Some(th.clone())
        } else if let Some(effort) = opts.reasoning_effort {
            let budget: Option<u64> = match effort.trim().to_ascii_lowercase().as_str() {
                "low" => Some(2048),
                "medium" => Some(8192),
                "high" | "xhigh" | "max" => Some(16384),
                _ => None,
            };
            budget.map(|b| json!({"type": "enabled", "budget_tokens": b}))
        } else {
            None
        };
        let requested_max = opts.max_tokens.or(opts.max_completion_tokens);
        let min_for_thinking = thinking_val
            .as_ref()
            .and_then(|t| t.get("budget_tokens"))
            .and_then(Value::as_u64)
            .map(|b| b.saturating_add(1024));
        let effective_max = match (requested_max, min_for_thinking) {
            (Some(m), _) => m,
            (None, Some(min_t)) => min_t.max(4096),
            (None, None) => 4096,
        };
        body.insert("max_tokens".to_owned(), Value::from(effective_max));
        body.insert("stream".to_owned(), Value::Bool(stream));
        if let Some(sys) = system_val {
            body.insert("system".to_owned(), sys);
        }
        if let Some(t) = opts.temperature {
            body.insert("temperature".to_owned(), Value::from(t));
        }
        if let Some(tp) = opts.top_p {
            body.insert("top_p".to_owned(), Value::from(tp));
        }
        if let Some(tk) = opts.top_k {
            body.insert("top_k".to_owned(), Value::from(tk));
        }
        if let Some(stop) = opts.stop {
            match stop {
                Value::String(s) if !s.is_empty() => {
                    body.insert("stop_sequences".to_owned(), json!([s]));
                }
                Value::Array(arr) if !arr.is_empty() => {
                    body.insert("stop_sequences".to_owned(), Value::Array(arr.clone()));
                }
                _ => {}
            }
        }
        if let Some(tl) = opts.tools.and_then(Value::as_array) {
            if !tl.is_empty() {
                let converted: Vec<Value> =
                    tl.iter().filter_map(openai_tool_to_anthropic).collect();
                if !converted.is_empty() {
                    body.insert("tools".to_owned(), Value::Array(converted));
                }
            }
        }
        if let Some(tc) = opts.tool_choice {
            if let Some(mapped) = openai_tool_choice_to_anthropic(tc, opts.parallel_tool_calls) {
                body.insert("tool_choice".to_owned(), mapped);
            }
        } else if opts.parallel_tool_calls == Some(false) && body.contains_key("tools") {
            body.insert(
                "tool_choice".to_owned(),
                json!({"type": "auto", "disable_parallel_tool_use": true}),
            );
        }
        if let Some(th) = thinking_val {
            body.insert("thinking".to_owned(), th);
        }
        if let Some(meta) = opts.metadata {
            body.insert("metadata".to_owned(), meta.clone());
        }
        if let Some(tier) = opts.service_tier {
            body.insert("service_tier".to_owned(), Value::String(tier.to_owned()));
        }
        let url = if target.base_url.ends_with("/messages") {
            target.base_url.clone()
        } else {
            format!("{}/messages", target.base_url.trim_end_matches('/'))
        };
        let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        return (url, hdrs, bytes);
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

    if is_responses_protocol(&target.protocol) {
        let openai_msgs =
            convert_messages_to_openai(messages, opts.system_value, opts.input_is_anthropic);
        let mut instructions_parts = Vec::new();
        let mut non_sys = Vec::new();
        for m in &openai_msgs {
            let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
            if matches!(role, "system" | "developer") {
                if let Some(content) = m.get("content") {
                    let txt = flatten_text_blocks(content);
                    if !txt.trim().is_empty() {
                        instructions_parts.push(txt);
                    }
                }
            } else {
                non_sys.push(m.clone());
            }
        }
        let mut reverse = Map::new();
        let wire_ids = Map::new();
        let empty_set = std::collections::HashSet::new();
        let input_items = crate::llm_wire::responses_outbound::responses_out_messages_to_input(
            &non_sys,
            &mut reverse,
            &wire_ids,
            false,
            false,
            &empty_set,
            false,
            "auto",
        )
        .ok()
        .and_then(|v| v.get("items").cloned())
        .unwrap_or_else(|| Value::Array(non_sys));
        let is_codex_backend = target
            .base_url
            .to_ascii_lowercase()
            .contains("chatgpt.com/backend-api/codex");
        if is_codex_backend
            && !target.wire_model.trim().is_empty()
            && !hdrs
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("x-codex-routing-hint"))
        {
            hdrs.push((
                "x-codex-routing-hint".to_owned(),
                format!("model={}", target.wire_model.trim()),
            ));
        }
        let mut body = Map::new();
        body.insert("model".to_owned(), Value::String(target.wire_model.clone()));
        body.insert("input".to_owned(), input_items);
        body.insert("stream".to_owned(), Value::Bool(stream || is_codex_backend));
        if !instructions_parts.is_empty() {
            body.insert(
                "instructions".to_owned(),
                Value::String(instructions_parts.join("\n\n")),
            );
        } else if is_codex_backend {
            body.insert(
                "instructions".to_owned(),
                Value::String("You are a helpful assistant.".to_owned()),
            );
        }
        if !is_codex_backend {
            if let Some(t) = opts.temperature {
                body.insert("temperature".to_owned(), Value::from(t));
            }
            if let Some(tp) = opts.top_p {
                body.insert("top_p".to_owned(), Value::from(tp));
            }
            if let Some(mt) = opts.max_completion_tokens.or(opts.max_tokens) {
                body.insert("max_output_tokens".to_owned(), Value::from(mt));
            }
        }
        if let Some(tl) = opts.tools.and_then(Value::as_array) {
            let openai_tools: Vec<Value> = tl.iter().filter_map(anthropic_tool_to_openai).collect();
            if let Ok(converted) =
                crate::llm_wire::responses_outbound::convert_tools(&openai_tools, &mut reverse)
            {
                if !converted.is_empty() {
                    body.insert("tools".to_owned(), Value::Array(converted));
                }
            }
        }
        if let Some(tc) = opts.tool_choice {
            let normalized_tc = anthropic_tool_choice_to_openai(tc);
            if let Ok(converted) = crate::llm_wire::responses_outbound::convert_tool_choice(
                &normalized_tc,
                &mut reverse,
                false,
            ) {
                body.insert("tool_choice".to_owned(), converted);
            }
        }
        if let Some(ptc) = opts.parallel_tool_calls {
            body.insert("parallel_tool_calls".to_owned(), Value::Bool(ptc));
        }
        if let Some(rf) = opts.response_format {
            if let Ok(Some(fmt)) = crate::llm_wire::responses_outbound::responses_text_format(rf) {
                body.insert("text".to_owned(), json!({"format": fmt}));
            }
        }
        if let Some(r) = opts.reasoning {
            body.insert("reasoning".to_owned(), r.clone());
        } else if let Some(effort) = opts.reasoning_effort {
            body.insert("reasoning".to_owned(), json!({"effort": effort}));
        }
        if is_codex_backend {
            body.insert("store".to_owned(), Value::Bool(false));
        } else if let Some(store) = opts.store {
            body.insert("store".to_owned(), Value::Bool(store));
        }
        if let Some(meta) = opts.metadata {
            body.insert("metadata".to_owned(), meta.clone());
        }
        let url = crate::llm_wire::responses_inbound::responses_url(&target.base_url);
        let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
        return (url, hdrs, bytes);
    }

    let final_msgs =
        convert_messages_to_openai(messages, opts.system_value, opts.input_is_anthropic);
    let mut body = Map::new();
    body.insert("model".to_owned(), Value::String(target.wire_model.clone()));
    body.insert("messages".to_owned(), Value::Array(final_msgs));
    body.insert("stream".to_owned(), Value::Bool(stream));
    if stream {
        body.insert("stream_options".to_owned(), json!({"include_usage": true}));
    }
    if let Some(t) = opts.temperature {
        body.insert("temperature".to_owned(), Value::from(t));
    }
    if let Some(tp) = opts.top_p {
        body.insert("top_p".to_owned(), Value::from(tp));
    }
    if let Some(mct) = opts.max_completion_tokens {
        body.insert("max_completion_tokens".to_owned(), Value::from(mct));
    } else if let Some(mt) = opts.max_tokens {
        body.insert("max_tokens".to_owned(), Value::from(mt));
    }
    if let Some(stop) = opts.stop {
        body.insert("stop".to_owned(), stop.clone());
    }
    if let Some(seed) = opts.seed {
        body.insert("seed".to_owned(), Value::from(seed));
    }
    if let Some(pp) = opts.presence_penalty {
        body.insert("presence_penalty".to_owned(), Value::from(pp));
    }
    if let Some(fp) = opts.frequency_penalty {
        body.insert("frequency_penalty".to_owned(), Value::from(fp));
    }
    if let Some(rf) = opts.response_format {
        body.insert("response_format".to_owned(), rf.clone());
    }
    if let Some(tl) = opts.tools.and_then(Value::as_array) {
        if !tl.is_empty() {
            let converted: Vec<Value> = tl.iter().filter_map(anthropic_tool_to_openai).collect();
            if !converted.is_empty() {
                body.insert("tools".to_owned(), Value::Array(converted));
            }
        }
    }
    if let Some(tc) = opts.tool_choice {
        body.insert(
            "tool_choice".to_owned(),
            anthropic_tool_choice_to_openai(tc),
        );
    }
    if let Some(ptc) = opts.parallel_tool_calls {
        body.insert("parallel_tool_calls".to_owned(), Value::Bool(ptc));
    }
    if let Some(effort) = opts.reasoning_effort {
        body.insert(
            "reasoning_effort".to_owned(),
            Value::String(effort.to_owned()),
        );
    } else if let Some(th) = opts.thinking.and_then(Value::as_object) {
        if th.get("type").and_then(Value::as_str) == Some("enabled") {
            let effort = match th
                .get("budget_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(8192)
            {
                0..=3000 => "low",
                3001..=10000 => "medium",
                _ => "high",
            };
            body.insert("reasoning_effort".to_owned(), Value::String(effort.into()));
        }
    }
    if let Some(r) = opts.reasoning {
        body.insert("reasoning".to_owned(), r.clone());
    }
    if let Some(u) = opts.user {
        body.insert("user".to_owned(), Value::String(u.to_owned()));
    }
    if let Some(meta) = opts.metadata {
        body.insert("metadata".to_owned(), meta.clone());
    }
    if let Some(tier) = opts.service_tier {
        body.insert("service_tier".to_owned(), Value::String(tier.to_owned()));
    }
    if let Some(store) = opts.store {
        body.insert("store".to_owned(), Value::Bool(store));
    }
    let url = tofu_core_utils::provider_endpoint::openai_chat(&target.base_url);
    let bytes = serde_json::to_vec(&Value::Object(body)).unwrap_or_else(|_| b"{}".to_vec());
    (url, hdrs, bytes)
}

fn extract_responses_sse_terminal(body: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(body).ok()?;
    let mut completed: Option<Value> = None;
    for raw_line in text.lines() {
        let line = raw_line.trim();
        let Some(data) = line.strip_prefix("data:") else {
            continue;
        };
        let payload = data.trim();
        if payload.is_empty() || payload == "[DONE]" {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(payload) else {
            continue;
        };
        if matches!(
            ev.get("type").and_then(Value::as_str),
            Some("response.completed" | "response.incomplete" | "response.done")
        ) {
            if let Some(resp) = ev.get("response").filter(|v| v.is_object()) {
                completed = Some(resp.clone());
            }
        }
    }
    completed
}

pub(super) fn parse_blocking_completion(
    protocol: &str,
    body: &[u8],
) -> Result<Value, &'static str> {
    let raw = serde_json::from_slice::<Value>(body)
        .ok()
        .filter(Value::is_object)
        .or_else(|| {
            is_responses_protocol(protocol)
                .then(|| extract_responses_sse_terminal(body))
                .flatten()
        })
        .ok_or("Provider returned invalid JSON.")?;
    let has_finish_reason = |value: &Value| {
        value
            .as_str()
            .is_some_and(|reason| !reason.trim().is_empty())
    };
    let terminal = if is_anthropic_protocol(protocol) {
        raw["content"].is_array() && has_finish_reason(&raw["stop_reason"])
    } else if is_responses_protocol(protocol) {
        raw["output"].is_array() || raw["object"].as_str() == Some("response")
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

struct RelayPumpOutcome {
    content: String,
    terminal_chunk: Option<OpenAiRelayChunk>,
    aborted: bool,
    journal_error: Option<RouteStorageError>,
}

/// Forward SSE chunks immediately while coalescing replay delta commits behind
/// at most one in-flight storage write (zero timers, zero debounce). Flushes
/// all pending deltas synchronously before returning so terminal checkpoints
/// and `[DONE]` frames always observe durable delta completion.
async fn pump_headless_stream_with_coalescing(
    journal: &mut TaskJournal,
    owner: i64,
    task_id: &str,
    protocol: &str,
    completion_id: &str,
    model_id: &str,
    chunk_kind: &'static str,
    lines: &mut mpsc::Receiver<String>,
    sender: &mpsc::Sender<Bytes>,
) -> RelayPumpOutcome {
    enum Step {
        Line(Option<String>),
        CommitDone(Result<Value, RouteStorageError>),
    }

    let mut content = String::new();
    let mut pending_delta = String::new();
    let mut inflight_commit: Option<PendingDeltaFuture> = None;
    let mut terminal_chunk = None;
    let mut aborted = false;
    let mut journal_error = None;

    loop {
        if is_task_abort_requested(owner, task_id) {
            aborted = true;
            break;
        }
        let step = if let Some(commit) = inflight_commit.as_mut() {
            tokio::select! {
                biased;
                res = commit => Step::CommitDone(res),
                line = lines.recv() => Step::Line(line),
            }
        } else {
            Step::Line(lines.recv().await)
        };
        match step {
            Step::CommitDone(res) => {
                inflight_commit = None;
                if let Err(error) = journal.finish_delta_commit(res) {
                    if matches!(journal.adopt_durable_stop().await, Ok(true)) {
                        aborted = true;
                    } else {
                        journal_error = Some(error);
                    }
                    break;
                }
                if !pending_delta.is_empty() {
                    let batch = std::mem::take(&mut pending_delta);
                    inflight_commit = Some(journal.start_delta_commit(&batch));
                }
            }
            Step::Line(None) => break,
            Step::Line(Some(line)) => {
                if is_task_abort_requested(owner, task_id) {
                    aborted = true;
                    break;
                }
                let Some(chunk) = translate_sse_line_to_openai_chunk(
                    protocol,
                    &line,
                    completion_id,
                    model_id,
                    chunk_kind,
                ) else {
                    continue;
                };
                if let Some(delta) = &chunk.delta {
                    content.push_str(delta);
                    if !delta.is_empty() {
                        pending_delta.push_str(delta);
                        if inflight_commit.is_none() {
                            let batch = std::mem::take(&mut pending_delta);
                            inflight_commit = Some(journal.start_delta_commit(&batch));
                        }
                    }
                }
                if chunk.finish_reason.is_some() {
                    terminal_chunk = Some(chunk);
                } else if !sender.is_closed() {
                    let _ = sender.send(Bytes::from(chunk.frame)).await;
                }
            }
        }
    }

    // Synchronous flush of any in-flight commit and coalesced tail BEFORE
    // returning to terminal checkpoint / `[DONE]` emission.
    if journal_error.is_none() {
        if let Some(commit) = inflight_commit.take() {
            if let Err(error) = journal.finish_delta_commit(commit.await) {
                if !aborted {
                    if matches!(journal.adopt_durable_stop().await, Ok(true)) {
                        aborted = true;
                    } else {
                        journal_error = Some(error);
                    }
                }
            }
        }
    }
    if journal_error.is_none() && !aborted && !pending_delta.is_empty() {
        let tail = std::mem::take(&mut pending_delta);
        if let Err(error) = journal.append_delta(&tail).await {
            if matches!(journal.adopt_durable_stop().await, Ok(true)) {
                aborted = true;
            } else {
                journal_error = Some(error);
            }
        }
    }

    RelayPumpOutcome {
        content,
        terminal_chunk,
        aborted,
        journal_error,
    }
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
        let RelayPumpOutcome {
            content,
            terminal_chunk,
            mut aborted,
            journal_error,
        } = pump_headless_stream_with_coalescing(
            &mut journal,
            owner,
            &task_id,
            &target.protocol,
            &completion_id,
            &target.model_id,
            chunk_kind,
            &mut lines,
            &sender,
        )
        .await;
        if let Some(error) = journal_error {
            drop(lines);
            clear_task_abort_requested(owner, &task_id);
            let _ = sender.send(sse_task_error(&error.message)).await;
            let _ = provider.await;
            return;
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

enum ParsedSseLine<'a> {
    Ignore,
    Done {
        has_data_prefix: bool,
    },
    Json {
        has_data_prefix: bool,
        raw: &'a str,
        value: Value,
    },
    InvalidJson {
        has_data_prefix: bool,
    },
}

fn parse_sse_line(line: &str) -> ParsedSseLine<'_> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with(':') || trimmed.starts_with("event:") {
        return ParsedSseLine::Ignore;
    }
    let (has_data_prefix, data_str) = match trimmed.strip_prefix("data:") {
        Some(rest) => (true, rest.trim()),
        None => (false, trimmed),
    };
    if data_str == "[DONE]" {
        return ParsedSseLine::Done { has_data_prefix };
    }
    match serde_json::from_str::<Value>(data_str) {
        Ok(value) => ParsedSseLine::Json {
            has_data_prefix,
            raw: data_str,
            value,
        },
        Err(_) => ParsedSseLine::InvalidJson { has_data_prefix },
    }
}

/// Single-parse mirror of `tofu_contracts::direct_model_pricing::OpenAiChatUsage`
/// operating on an already-parsed `&ParsedSseLine` so direct streams parse each
/// SSE `data:` payload once instead of up to three times.
#[derive(Default)]
struct ParsedOpenAiChatUsage {
    finish_reason: Option<String>,
    usage: Option<Value>,
    done: bool,
    invalid: bool,
}

impl ParsedOpenAiChatUsage {
    fn observe_parsed(&mut self, parsed: &ParsedSseLine<'_>) {
        match parsed {
            ParsedSseLine::Ignore
            | ParsedSseLine::Done {
                has_data_prefix: false,
            }
            | ParsedSseLine::Json {
                has_data_prefix: false,
                ..
            }
            | ParsedSseLine::InvalidJson {
                has_data_prefix: false,
            } => {}
            ParsedSseLine::Done {
                has_data_prefix: true,
            } => {
                if self.done {
                    self.invalid = true;
                } else {
                    self.done = true;
                }
            }
            ParsedSseLine::InvalidJson {
                has_data_prefix: true,
            } => {
                self.invalid = true;
            }
            ParsedSseLine::Json {
                has_data_prefix: true,
                value: event,
                ..
            } => {
                if self.done {
                    self.invalid = true;
                    return;
                }
                if !event.is_object() || event.get("error").is_some_and(|error| !error.is_null()) {
                    self.invalid = true;
                    return;
                }
                if let Some(choices) = event.get("choices") {
                    match choices.as_array().map(Vec::as_slice) {
                        Some([choice])
                            if choice.is_object()
                                && choice.get("index").is_none_or(|index| index == 0) =>
                        {
                            if let Some(reason) = choice
                                .get("finish_reason")
                                .filter(|reason| !reason.is_null())
                            {
                                match reason.as_str() {
                                    Some(reason)
                                        if self
                                            .finish_reason
                                            .as_deref()
                                            .is_none_or(|seen| seen == reason) =>
                                    {
                                        self.finish_reason = Some(reason.to_owned());
                                    }
                                    _ => self.invalid = true,
                                }
                            }
                        }
                        Some([]) => {}
                        _ => self.invalid = true,
                    }
                }
                if let Some(usage) = event.get("usage").filter(|usage| !usage.is_null()) {
                    if !usage.is_object() || self.usage.as_ref().is_some_and(|seen| seen != usage) {
                        self.invalid = true;
                    } else if self.usage.is_none() {
                        self.usage = Some(usage.clone());
                    }
                }
            }
        }
    }

    fn finish(self, terminal_reason: &str) -> Option<Value> {
        self.usage.filter(|_| {
            self.done && !self.invalid && self.finish_reason.as_deref() == Some(terminal_reason)
        })
    }
}

fn translate_parsed_sse_to_openai_chunk(
    protocol: &str,
    parsed: &ParsedSseLine<'_>,
    completion_id: &str,
    model: &str,
    object_kind: &str,
) -> Option<OpenAiRelayChunk> {
    let ParsedSseLine::Json {
        raw: data_str,
        value: parsed,
        ..
    } = parsed
    else {
        return None;
    };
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

fn translate_sse_line_to_openai_chunk(
    protocol: &str,
    line: &str,
    completion_id: &str,
    model: &str,
    object_kind: &str,
) -> Option<OpenAiRelayChunk> {
    let parsed = parse_sse_line(line);
    translate_parsed_sse_to_openai_chunk(protocol, &parsed, completion_id, model, object_kind)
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
    let config_obj = obj
        .get("config")
        .or_else(|| obj.get("capabilities"))
        .and_then(Value::as_object);
    let agentic_workspace = extract_headless_workspace(&obj, config_obj);
    let agentic_profile = extract_headless_profile(&obj, config_obj);
    let builtin_tool_names = extract_builtin_tool_names(tools);
    let wants_agentic_runner = !stream
        && agentic_workspace.is_some()
        && (agentic_profile.is_some()
            || tools.and_then(Value::as_str) == Some("*")
            || builtin_tool_names.is_some());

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

    if wants_agentic_runner {
        if let Some(execution) = routes.task_execution().cloned() {
            let workspace = agentic_workspace.unwrap_or_default();
            let profile = agentic_profile.unwrap_or_else(|| "minimal".to_owned());
            let reasoning_effort = obj
                .get("reasoning_effort")
                .or_else(|| obj.get("reasoningEffort"))
                .or_else(|| obj.get("reasoning").and_then(|v| v.get("effort")))
                .or_else(|| {
                    obj.get("config").and_then(|c| {
                        c.get("reasoningEffort")
                            .or_else(|| c.get("reasoning_effort"))
                    })
                })
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let run_req = super::execution::HeadlessAgentRunRequest {
                task_id: task_id.clone(),
                conversation_id: conv_id.clone().unwrap_or_else(|| task_id.clone()),
                workspace,
                profile,
                model_id: target.model_id.clone(),
                wire_model: target.wire_model.clone(),
                provider_id: target.provider_id.clone(),
                base_url: target.base_url.clone(),
                api_key: target.api_key.clone(),
                protocol: target.protocol.clone(),
                extra_headers: target.extra_headers.clone(),
                messages: messages.clone(),
                system_prompt: system_prompt.map(str::to_owned),
                reasoning_effort,
                temperature,
                max_tokens,
                allowed_tool_names: builtin_tool_names,
                trajectory_mode: obj
                    .get("trajectory")
                    .and_then(Value::as_str)
                    .unwrap_or("none")
                    .to_owned(),
            };
            let run_res =
                crate::spawn_blocking(move || execution.run_headless_agent(owner_id, &run_req))
                    .await
                    .map_err(|_| {
                        super::execution::TaskExecutionFailure::new(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "headless_agent_panicked",
                            "Headless agent execution failed",
                            "Headless agent worker panicked",
                        )
                    })
                    .and_then(|r| r);
            match run_res {
                Ok(agent_out) => {
                    let content = agent_out
                        .get("output")
                        .or_else(|| agent_out.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let finish_reason = agent_out
                        .get("finish_reason")
                        .and_then(Value::as_str)
                        .unwrap_or("stop")
                        .to_owned();
                    let usage = agent_out.get("usage").cloned().unwrap_or_else(|| json!({}));
                    let mut resp_body = json!({
                        "id": completion_id,
                        "object": "chat.completion",
                        "created": now_seconds() as i64,
                        "model": target.model_id,
                        "provider_id": target.provider_id,
                        "task_id": task_id,
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": content },
                            "finish_reason": finish_reason,
                        }],
                        "usage": usage,
                    });
                    if let Some(traj) = agent_out.get("trajectory") {
                        resp_body["trajectory"] = traj.clone();
                    }
                    let mut http_resp =
                        v4_json_response(method, StatusCode::OK, &resp_body, request_id);
                    if let Ok(hv) = HeaderValue::from_str(&task_id) {
                        http_resp.headers_mut().insert(X_TOFU_TASK_ID, hv);
                    }
                    return http_resp;
                }
                Err(err) => {
                    return super::v4_problem(
                        method,
                        err.status,
                        &err.code,
                        &err.title,
                        &err.detail,
                        path,
                        request_id,
                    );
                }
            }
        }
    }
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
        )
        .await
        {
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
        let is_anthropic = is_anthropic_protocol(&protocol);
        let mut paid_usage = ParsedOpenAiChatUsage::default();
        while let Some(line) = line_rx.recv().await {
            let parsed = parse_sse_line(&line);
            if settlement.is_some() {
                paid_usage.observe_parsed(&parsed);
            }
            if is_anthropic {
                anthropic_stopped |= matches!(
                    &parsed,
                    ParsedSseLine::Json {
                        has_data_prefix: true,
                        value,
                        ..
                    } if value.get("type").and_then(Value::as_str) == Some("message_stop")
                );
            }
            if let Some(chunk) = translate_parsed_sse_to_openai_chunk(
                &protocol,
                &parsed,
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
    if !matches!(trajectory, "none" | "summary" | "full" | "atif") {
        return v4_bad_request(
            method,
            "trajectory must be one of: none, summary, full, atif",
            path,
            request_id,
        );
    }

    let config_obj = obj
        .get("config")
        .or_else(|| obj.get("capabilities"))
        .and_then(Value::as_object);
    let headless_workspace = extract_headless_workspace(&obj, config_obj);
    let headless_profile = extract_headless_profile(&obj, config_obj);
    let builtin_tool_names = extract_builtin_tool_names(obj.get("tools"));
    let builtin_tools_star = obj.get("tools").and_then(Value::as_str) == Some("*");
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
    let wants_builtin_agent_runner = client_tools.is_none()
        && (headless_workspace.is_some()
            || headless_profile.is_some()
            || builtin_tool_names.is_some()
            || builtin_tools_star);
    if wants_builtin_agent_runner {
        let preferred_provider = obj
            .get("routing")
            .and_then(|routing| routing["preferred_provider_id"].as_str())
            .or(preferred_provider);
        let tenant = tenant_id_str(Some(ctx));
        let target = if obj.get("model").is_some_and(Value::is_object) {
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
            match super::http_client::resolve_owner_chat_target(
                routes,
                owner_id,
                &tenant,
                requested_model,
                preferred_provider,
                Some(&selection),
            )
            .await
            {
                Ok(t) => t,
                Err(msg) => return v4_service_unavailable(method, &msg, path, request_id),
            }
        } else {
            match resolve_owner_provider_target(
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
            }
        };
        let Some(execution) = routes.task_execution().cloned() else {
            return v4_service_unavailable(
                method,
                "Headless agent execution is unavailable.",
                path,
                request_id,
            );
        };
        let task_id = format!(
            "agent_{}",
            random_hex(12).unwrap_or_else(|_| format!("{}", now_millis()))
        );
        let workspace =
            headless_workspace.unwrap_or_else(|| routes.data_dir().to_string_lossy().into_owned());
        let profile = headless_profile.unwrap_or_else(|| "minimal".to_owned());
        let reasoning_effort = obj
            .get("reasoning_effort")
            .or_else(|| obj.get("reasoningEffort"))
            .or_else(|| obj.get("reasoning").and_then(|v| v.get("effort")))
            .or_else(|| {
                obj.get("config").and_then(|c| {
                    c.get("reasoningEffort")
                        .or_else(|| c.get("reasoning_effort"))
                })
            })
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let run_req = super::execution::HeadlessAgentRunRequest {
            task_id: task_id.clone(),
            conversation_id: conv_id.clone().unwrap_or_else(|| task_id.clone()),
            workspace,
            profile,
            model_id: target.model_id.clone(),
            wire_model: target.wire_model.clone(),
            provider_id: target.provider_id.clone(),
            base_url: target.base_url.clone(),
            api_key: target.api_key.clone(),
            protocol: target.protocol.clone(),
            extra_headers: target.extra_headers.clone(),
            messages: messages.clone(),
            system_prompt: system_prompt.map(str::to_owned),
            reasoning_effort,
            temperature,
            max_tokens,
            allowed_tool_names: builtin_tool_names,
            trajectory_mode: trajectory.to_owned(),
        };
        let mut journal = match persist_task_upsert(
            &routes.store_arc(),
            owner_id,
            &task_id,
            conv_id.as_deref(),
            &target.model_id,
            &messages,
            Some(&target.provider_id),
            None,
        )
        .await
        {
            Ok(journal) => journal,
            Err(error) => return v4_storage_problem(method, &error, path, request_id, false),
        };
        if is_async {
            crate::spawn_task(async move {
                let res =
                    crate::spawn_blocking(move || execution.run_headless_agent(owner_id, &run_req))
                        .await;
                let (status, details) = match res {
                    Ok(Ok(val)) => {
                        let st = if val["status"].as_str() == Some("done") {
                            "done"
                        } else {
                            "error"
                        };
                        (st, val)
                    }
                    Ok(Err(err)) => ("error", json!({"error": err.detail})),
                    Err(_) => ("error", json!({"error": "headless agent task panicked"})),
                };
                let _ = journal.checkpoint(status, details).await;
            });
            return client_task::accepted(method, &task_id, request_id);
        }
        let run_res =
            crate::spawn_blocking(move || execution.run_headless_agent(owner_id, &run_req))
                .await
                .map_err(|_| {
                    super::execution::TaskExecutionFailure::new(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "headless_agent_panicked",
                        "Headless agent execution failed",
                        "Headless agent worker panicked",
                    )
                })
                .and_then(|r| r);
        match run_res {
            Ok(val) => {
                let st = if val["status"].as_str() == Some("done") {
                    "done"
                } else {
                    "error"
                };
                let _ = journal.checkpoint(st, val.clone()).await;
                let mut http_resp = v4_json_response(method, StatusCode::OK, &val, request_id);
                if let Ok(hv) = HeaderValue::from_str(&task_id) {
                    http_resp.headers_mut().insert(X_TOFU_TASK_ID, hv);
                }
                return http_resp;
            }
            Err(err) => {
                let _ = journal
                    .checkpoint("error", json!({"error": err.detail}))
                    .await;
                return super::v4_problem(
                    method,
                    err.status,
                    &err.code,
                    &err.title,
                    &err.detail,
                    path,
                    request_id,
                );
            }
        }
    }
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
        && super::billing::billing_enabled_async(routes.data_dir()).await;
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
                )
                .await
                else {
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
    out.insert("content".to_owned(), Value::String(content.clone()));
    out.insert("model".to_owned(), Value::String(target.model_id.clone()));
    out.insert("provider_id".to_owned(), Value::String(target.provider_id));
    out.insert("finish_reason".to_owned(), Value::String(finish_reason));
    out.insert("usage".to_owned(), usage.clone());
    if trajectory != "none" {
        out.insert(
            "trajectory".to_owned(),
            build_direct_trajectory(
                trajectory,
                &task_id,
                &target.model_id,
                &messages,
                &content,
                &usage,
            ),
        );
    }
    let mut http_resp = v4_json_response(method, StatusCode::OK, &Value::Object(out), request_id);
    if let Ok(hv) = HeaderValue::from_str(&task_id) {
        http_resp.headers_mut().insert(X_TOFU_TASK_ID, hv);
    }
    http_resp
}

fn extract_headless_workspace(
    obj: &Map<String, Value>,
    config: Option<&Map<String, Value>>,
) -> Option<String> {
    let pick = |m: &Map<String, Value>| {
        m.get("workspace")
            .or_else(|| m.get("projectPath"))
            .or_else(|| m.get("project_path"))
            .or_else(|| m.get("workingDir"))
            .or_else(|| m.get("working_dir"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    pick(obj).or_else(|| config.and_then(pick))
}

fn extract_headless_profile(
    obj: &Map<String, Value>,
    config: Option<&Map<String, Value>>,
) -> Option<String> {
    let pick = |m: &Map<String, Value>| {
        m.get("profile")
            .or_else(|| m.get("toolProfile"))
            .or_else(|| m.get("tool_profile"))
            .or_else(|| m.get("tools").and_then(|t| t.get("profile")))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
    };
    pick(obj).or_else(|| config.and_then(pick))
}

fn extract_builtin_tool_names(tools: Option<&Value>) -> Option<Vec<String>> {
    let arr = tools.and_then(Value::as_array)?;
    if arr.is_empty() || !arr.iter().all(Value::is_string) {
        return None;
    }
    let names: Vec<String> = arr
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.starts_with("custom__"))
        .map(str::to_owned)
        .collect();
    (!names.is_empty()).then_some(names)
}

fn build_direct_trajectory(
    mode: &str,
    session_id: &str,
    model: &str,
    messages: &[Value],
    assistant_content: &str,
    usage: &Value,
) -> Value {
    let prompt_tokens = usage
        .get("prompt_tokens")
        .or_else(|| usage.get("input_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let completion_tokens = usage
        .get("completion_tokens")
        .or_else(|| usage.get("output_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    match mode {
        "atif" => {
            let mut steps = Vec::with_capacity(messages.len() + 1);
            let mut step_id = 1u64;
            for msg in messages {
                let role = msg["role"].as_str().unwrap_or("user");
                let source = match role {
                    "system" => "system",
                    "assistant" => "agent",
                    _ => "user",
                };
                steps.push(json!({
                    "step_id": step_id,
                    "source": source,
                    "message": msg["content"].as_str().unwrap_or(""),
                }));
                step_id += 1;
            }
            steps.push(json!({
                "step_id": step_id,
                "source": "agent",
                "model_name": model,
                "message": assistant_content,
                "llm_call_count": 1,
                "metrics": {
                    "prompt_tokens": prompt_tokens,
                    "completion_tokens": completion_tokens,
                },
            }));
            json!({
                "schema_version": "ATIF-v1.7",
                "session_id": session_id,
                "trajectory_id": session_id,
                "agent": {
                    "name": "tofu",
                    "version": env!("CARGO_PKG_VERSION"),
                    "model_name": model,
                },
                "steps": steps,
                "final_metrics": {
                    "total_prompt_tokens": prompt_tokens,
                    "total_completion_tokens": completion_tokens,
                    "total_steps": steps.len(),
                },
            })
        }
        "full" => {
            let mut all_msgs = messages.to_vec();
            all_msgs.push(json!({"role": "assistant", "content": assistant_content}));
            json!({
                "mode": "full",
                "rounds": 1,
                "messages": all_msgs,
                "usage": usage,
            })
        }
        _ => json!({
            "mode": mode,
            "rounds": 1,
            "steps": [{
                "round": 1,
                "role": "assistant",
                "content_chars": assistant_content.len(),
                "tool_calls": [],
            }],
            "usage": usage,
        }),
    }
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

    #[test]
    fn single_parse_usage_matches_contract_openai_chat_usage_and_anthropic_stop() {
        let cases: &[(&[&str], &str)] = &[
            (
                &[
                    ": keepalive",
                    "event: message",
                    r#"data: {"choices":[{"index":0,"delta":{"content":"hi"},"finish_reason":null}]}"#,
                    r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#,
                    r#"data: {"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
                    "data: [DONE]",
                ],
                "stop",
            ),
            (
                &[
                    r#"data: {"choices":[{"index":0,"finish_reason":"length"}],"usage":{"prompt_tokens":3,"completion_tokens":2}}"#,
                    "data: [DONE]",
                    "data: {\"choices\":[]}",
                ],
                "length",
            ),
            (
                &[
                    r#"data: {"error":{"message":"boom"}}"#,
                    r#"data: {"choices":[{"index":0,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "data: [DONE]",
                ],
                "stop",
            ),
            (
                &[
                    "data: not-json",
                    r#"data: {"choices":[{"index":0,"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#,
                    "data: [DONE]",
                ],
                "stop",
            ),
        ];
        for (lines, reason) in cases {
            let mut contract = tofu_contracts::direct_model_pricing::OpenAiChatUsage::default();
            let mut single = ParsedOpenAiChatUsage::default();
            for line in *lines {
                contract.observe(line);
                let parsed = parse_sse_line(line);
                single.observe_parsed(&parsed);
            }
            assert_eq!(single.finish(reason), contract.finish(reason));
        }

        let stop_parsed = parse_sse_line(r#"data: {"type":"message_stop"}"#);
        assert!(matches!(
            &stop_parsed,
            ParsedSseLine::Json {
                has_data_prefix: true,
                value,
                ..
            } if value.get("type").and_then(Value::as_str) == Some("message_stop")
        ));
        let delta_parsed = parse_sse_line(
            r#"data: {"type":"content_block_delta","delta":{"type":"text_delta","text":"ok"}}"#,
        );
        let translated = translate_parsed_sse_to_openai_chunk(
            "anthropic",
            &delta_parsed,
            "cmpl-1",
            "claude",
            "chat.completion.chunk",
        )
        .expect("anthropic delta translates");
        assert_eq!(translated.delta.as_deref(), Some("ok"));
    }

    #[tokio::test]
    async fn headless_stream_forwards_immediately_and_coalesces_deltas_behind_slow_storage() {
        use crate::routes::ApiStoragePort;
        use std::sync::Mutex;
        use tokio::sync::Notify;

        struct SlowFirstCommitStore {
            first_entered: Arc<Notify>,
            release_first: Arc<Notify>,
            appended: Arc<Mutex<Vec<(u64, String)>>>,
        }

        impl ApiStoragePort for SlowFirstCommitStore {
            fn query(
                &self,
                _name: &str,
                _payload: &Map<String, Value>,
            ) -> Result<Value, RouteStorageError> {
                Ok(json!({}))
            }

            fn command(
                &self,
                name: &str,
                payload: &Map<String, Value>,
                _command_id: Option<&str>,
            ) -> Result<Value, RouteStorageError> {
                if name == "event.append" {
                    let seq = payload["sequence"].as_u64().unwrap_or(0);
                    let content = payload["event"]["content"]
                        .as_str()
                        .unwrap_or("")
                        .to_owned();
                    self.appended.lock().unwrap().push((seq, content));
                    return Ok(json!({
                        "task_id": payload["task_id"],
                        "sequence": seq,
                        "inserted": true,
                    }));
                }
                Ok(json!({}))
            }

            fn command_async<'a>(
                &'a self,
                name: &'a str,
                payload: &'a Map<String, Value>,
                _command_id: Option<&'a str>,
            ) -> Option<crate::routes::storage_port::StorageFuture<'a, Value>> {
                let first_entered = Arc::clone(&self.first_entered);
                let release_first = Arc::clone(&self.release_first);
                let appended = Arc::clone(&self.appended);
                let name = name.to_owned();
                let seq = payload["sequence"].as_u64().unwrap_or(0);
                let task_id = payload["task_id"].clone();
                let content = payload["event"]["content"]
                    .as_str()
                    .unwrap_or("")
                    .to_owned();
                Some(Box::pin(async move {
                    if name == "event.append" {
                        if seq == 1 {
                            first_entered.notify_one();
                            release_first.notified().await;
                        }
                        appended.lock().unwrap().push((seq, content));
                        return Ok(json!({
                            "task_id": task_id,
                            "sequence": seq,
                            "inserted": true,
                        }));
                    }
                    Ok(json!({}))
                }))
            }
        }

        let first_entered = Arc::new(Notify::new());
        let release_first = Arc::new(Notify::new());
        let appended = Arc::new(Mutex::new(Vec::new()));
        let store: Arc<dyn ApiStoragePort> = Arc::new(SlowFirstCommitStore {
            first_entered: Arc::clone(&first_entered),
            release_first: Arc::clone(&release_first),
            appended: Arc::clone(&appended),
        });
        let mut journal = TaskJournal::new(store, 7, "task-coalesce", Some("c1"), "gpt-4.1", &[]);
        let (line_tx, mut line_rx) = mpsc::channel::<String>(16);
        let (out_tx, mut out_rx) = mpsc::channel::<Bytes>(16);

        let pump = tokio::spawn(async move {
            pump_headless_stream_with_coalescing(
                &mut journal,
                7,
                "task-coalesce",
                "openai",
                "cmpl-1",
                "gpt-4.1",
                "chat.completion.chunk",
                &mut line_rx,
                &out_tx,
            )
            .await
        });

        // Push 5 delta tokens; the first starts the slow storage commit.
        for tok in ["a", "b", "c", "d", "e"] {
            line_tx
                .send(format!(
                    r#"data: {{"choices":[{{"index":0,"delta":{{"content":"{tok}"}},"finish_reason":null}}]}}"#
                ))
                .await
                .unwrap();
        }
        // Wait until commit #1 is definitely in flight inside storage.
        first_entered.notified().await;

        // All 5 SSE chunks MUST already reach the client without waiting on commit #1!
        for expected in ["a", "b", "c", "d", "e"] {
            let frame = out_rx
                .recv()
                .await
                .expect("SSE chunk forwarded immediately");
            let text = std::str::from_utf8(&frame).unwrap();
            assert!(text.contains(expected), "expected {expected} in {text}");
        }

        // Send terminal chunk and close stream, then release the slow commit.
        line_tx
            .send(r#"data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#.into())
            .await
            .unwrap();
        drop(line_tx);
        release_first.notify_one();

        let outcome = pump.await.unwrap();
        assert!(outcome.journal_error.is_none());
        assert!(!outcome.aborted);
        assert_eq!(outcome.content, "abcde");
        assert_eq!(
            outcome
                .terminal_chunk
                .as_ref()
                .and_then(|c| c.finish_reason.as_deref()),
            Some("stop")
        );

        // Commit #1 wrote "a"; the 4 tokens arriving while commit #1 was in
        // flight coalesced into ONE second commit "bcde" before pump returned!
        let commits = appended.lock().unwrap().clone();
        assert_eq!(commits, vec![(1, "a".to_owned()), (2, "bcde".to_owned())]);
    }
}
