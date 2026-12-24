//! Protocol request preparation, reasoning blocks, Gemini extras, and Anthropic cache-control capping.

use super::*;

pub fn prepare(
    request: &ProviderRequest,
    options: &RequestOptions<'_>,
) -> canonical::Result<PreparedRequest> {
    prepare_with_extras(request, options, None)
}

pub fn prepare_with_extras(
    request: &ProviderRequest,
    options: &RequestOptions<'_>,
    body_extras: Option<&serde_json::Map<String, Value>>,
) -> canonical::Result<PreparedRequest> {
    let max_tokens = i64::try_from(options.max_tokens).map_err(|_| {
        canonical::Error::Unsupported("max_tokens exceeds stream parser i64 range".into())
    })?;
    let has_videos = request
        .messages
        .iter()
        .any(|message| !message.videos.is_empty());
    if has_videos && options.protocol != Protocol::Gemini {
        return Err(canonical::Error::Unsupported(
            "Owned video inputs require a Gemini native video route".into(),
        ));
    }
    let has_media = has_videos
        || request
            .messages
            .iter()
            .any(|message| !message.images.is_empty());
    let compiler_breakpoints = request
        .messages
        .iter()
        .any(|message| message.cache_breakpoint);
    let use_cache_markers = options.protocol == Protocol::Anthropic
        && crate::route::honors_cache_markers(
            &request.model,
            options.route.inference_profile,
            options.protocol.name(),
        );
    let stable_marker =
        if options.route.extended_cache_ttl && crate::route::is_claude(&request.model) {
            json!({"type": "ephemeral", "ttl": "1h"})
        } else {
            json!({"type": "ephemeral"})
        };
    let tail_marker = json!({"type": "ephemeral"});
    let last_breakpoint_index = request
        .messages
        .iter()
        .rposition(|message| message.cache_breakpoint);
    let responses_account_hint = body_extras
        .and_then(|m| m.get("_tofuResponsesAccountHint"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let omit_encrypted_reasoning = body_extras
        .and_then(|m| m.get("_tofuOmitEncryptedReasoning"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Never carry a previous turn's deadline into a newly requested window.
    let continuing = options
        .reasoning
        .is_some_and(|r| r["thinking_depth"] == "persistent");
    let turn_start = request
        .messages
        .iter()
        .rposition(|m| m.role == crate::engine::types::Role::User && !m.is_meta)
        .unwrap_or(0);
    let mut messages = Vec::with_capacity(request.messages.len());
    for (index, message) in request.messages.iter().enumerate() {
        let mut row = json!({"role": message.role.as_str(), "content": message.content});
        if !message.images.is_empty() || !message.videos.is_empty() {
            if message.role != crate::engine::types::Role::User {
                return Err(canonical::Error::Unsupported(
                    "Only user messages can have owned media".into(),
                ));
            }
            let mut content = Vec::with_capacity(message.images.len() + message.videos.len() + 1);
            if !message.content.is_empty() {
                content.push(json!({"type":"text","text":message.content}));
            }
            for image in &message.images {
                let uri = image.data_uri().ok_or_else(|| {
                    canonical::Error::Unsupported(
                        "An input image was not resolved under the current owner".into(),
                    )
                })?;
                content.push(json!({"type":"image_url","image_url":{"url":uri}}));
            }
            for video in &message.videos {
                let (mime, data) = video.inline_data().ok_or_else(|| {
                    canonical::Error::Unsupported(
                        "An input video was not resolved under the current owner".into(),
                    )
                })?;
                content.push(json!({"type":"video_inline","mimeType":mime,"data":data}));
            }
            row["content"] = Value::Array(content);
        }
        if !message.tool_calls.is_empty() {
            row["tool_calls"] = Value::Array(
                message
                    .tool_calls
                    .iter()
                    .map(|call| {
                        json!({
                            "id": call.id, "type": "function",
                            "function": {"name": call.name, "arguments": call.arguments}
                        })
                    })
                    .collect(),
            );
        }
        if let Some(id) = &message.tool_call_id {
            row["tool_call_id"] = json!(id);
        }
        if message.is_meta {
            row["_isMeta"] = json!(true);
        }
        if continuing && index >= turn_start && !message.tool_calls.is_empty() {
            for block in &message.reasoning_blocks {
                let Some(account) = block
                    .provider_hint
                    .as_deref()
                    .and_then(|h| h.strip_prefix(PERSISTENT_OUTPUT))
                else {
                    continue;
                };
                if omit_encrypted_reasoning
                    || account
                        != responses_account_hint
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("responses")
                {
                    return Err(canonical::Error::Unsupported("Cannot continue Persistent on a different account or without its encrypted history".into()));
                }
                let items = serde_json::from_str::<Vec<Value>>(
                    block.redacted_data.as_deref().unwrap_or_default(),
                )
                .map_err(|_| {
                    canonical::Error::Unsupported("Invalid Persistent response history".into())
                })?;
                row["_responses_reasoning_items"] = Value::Array(items);
            }
        }
        if !message.reasoning_blocks.is_empty() {
            apply_reasoning_blocks(
                &mut row,
                message,
                options.protocol,
                &request.model,
                responses_account_hint.as_deref(),
                omit_encrypted_reasoning,
            );
        }
        if message.cache_breakpoint && use_cache_markers {
            let marker = if Some(index) == last_breakpoint_index
                && message.role != crate::engine::types::Role::System
            {
                tail_marker.clone()
            } else {
                stable_marker.clone()
            };
            mark_compiler_breakpoint(&mut row, marker);
        }
        messages.push(row);
    }
    let spec = BodySpec {
        model: &request.model,
        max_tokens: options.max_tokens,
        temperature: options.temperature,
        tools: if request.allow_tools {
            options.tools
        } else {
            None
        },
        inference_profile: options.route.inference_profile,
        reasoning: options.reasoning,
    };
    let mut body = canonical::build_body_for_engine_owned(messages, &spec, has_media)?;
    if let Some(extras) = body_extras {
        for (k, v) in extras {
            if k == "tool_choice" && !request.allow_tools {
                continue;
            }
            if !request.allow_tools
                && (k.starts_with("_executable_tool")
                    || k.starts_with("_tool_search")
                    || k.starts_with("_tool_wire")
                    || k.starts_with("_tool_discovery")
                    || k.starts_with("_programmatic"))
            {
                continue;
            }
            body.insert(k.clone(), v.clone());
        }
    }
    if compiler_breakpoints || options.protocol != Protocol::Anthropic {
        // On Anthropic with four-layer compiler breakpoints, preserve those exact
        // breakpoints; on non-Anthropic protocols (OpenAI Chat, Responses, Gemini,
        // OpenCode Go), never inject or slide Anthropic-style `cache_control`
        // markers so every previously sent message stays 100% byte-immutable.
        body.insert("_tofuCompilerBreakpoints".to_owned(), json!(true));
    }
    let omit_stream_options = body
        .shift_remove("_tofuOmitStreamOptions")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let claude_oauth_cloak = body
        .shift_remove("_tofuClaudeOAuthCloak")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let _ = body.shift_remove("_tofuResponsesAccountHint");
    let _ = body.shift_remove("_tofuOmitEncryptedReasoning");
    let _legacy_metered_stream_usage = body.shift_remove("_tofuMeteredStreamUsage");
    let mut claude_tool_name_map: HashMap<String, String> = HashMap::new();
    let sealed = wire::prepare_with_payload_hook(
        body,
        options.protocol,
        &options.route,
        has_media,
        |wire_root| {
            if options.protocol == Protocol::Anthropic && claude_oauth_cloak {
                if let Ok((cloaked, reverse)) = tofu_oauth::cloaking::apply_claude_cloak(wire_root)
                {
                    *wire_root = cloaked;
                    for (k, v) in reverse {
                        if let Some(orig) = v.as_str() {
                            claude_tool_name_map.insert(k, orig.to_owned());
                        }
                    }
                }
            }
            if options.protocol == Protocol::Anthropic {
                cap_anthropic_cache_controls(wire_root, 4);
            }
            if !omit_stream_options && options.protocol == Protocol::OpenAi {
                if let Some(obj) = wire_root.as_object_mut() {
                    let is_streaming = obj.get("stream").and_then(Value::as_bool).unwrap_or(true);
                    if is_streaming && !obj.contains_key("stream_options") {
                        obj.insert("stream_options".to_owned(), json!({"include_usage": true}));
                    }
                }
            }
        },
    )?;
    if has_videos && sealed.payload.len() as u64 > GEMINI_INLINE_VIDEO_REQUEST_BYTES {
        return Err(canonical::Error::Unsupported(
            "The full Gemini inline video request exceeds the provider limit".into(),
        ));
    }
    Ok(PreparedRequest {
        sealed,
        protocol: options.protocol,
        model: request.model.clone(),
        max_tokens,
        claude_tool_name_map,
        responses_account_hint,
    })
}

/// Renders structured reasoning state into the provider's own message fields.
/// Anthropic receives native `thinking` / `redacted_thinking` blocks so a
/// continuation after a tool call keeps its signature; Gemini attaches the
/// thought signature to the first tool call it belongs to; OpenAI Responses
/// receives `reasoning` items carrying `encrypted_content` strictly scoped to
/// the same account so multi-account failover never leaks foreign encrypted state.
pub(in crate::engine) fn apply_reasoning_blocks(
    message: &mut Value,
    source: &Message,
    protocol: Protocol,
    model: &str,
    responses_account_hint: Option<&str>,
    omit_encrypted_reasoning: bool,
) {
    let signed_gemini = source
        .reasoning_blocks
        .iter()
        .filter(|block| {
            !block
                .provider_hint
                .as_deref()
                .is_some_and(|h| h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA))
        })
        .find_map(|block| block.signature.clone());
    match protocol {
        Protocol::Anthropic => {
            let mut blocks = Vec::new();
            for block in &source.reasoning_blocks {
                if block.provider_hint.as_deref().is_some_and(|h| {
                    h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA)
                }) {
                    continue;
                }
                let is_foreign_gemini = block.provider_hint.as_deref() == Some(GEMINI_SIGNATURE);
                if let Some(text) = &block.text {
                    if !text.is_empty() {
                        let mut thinking = json!({"type": "thinking", "thinking": text});
                        if !is_foreign_gemini {
                            if let Some(signature) = &block.signature {
                                thinking["signature"] = json!(signature);
                            }
                        }
                        blocks.push(thinking);
                    }
                }
                if let Some(data) = &block.redacted_data {
                    if !data.is_empty() {
                        blocks.push(json!({"type": "redacted_thinking", "data": data}));
                    }
                }
            }
            if !source.content.is_empty() {
                blocks.push(json!({"type": "text", "text": source.content}));
            }
            if !blocks.is_empty() {
                message["content"] = Value::Array(blocks);
            }
        }
        Protocol::Responses => {
            if omit_encrypted_reasoning {
                return;
            }
            let mut items = Vec::new();
            for block in &source.reasoning_blocks {
                if block.provider_hint.as_deref().is_some_and(|h| {
                    h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA)
                }) {
                    continue;
                }
                let Some(encrypted) = block.redacted_data.as_deref().filter(|s| !s.is_empty())
                else {
                    continue;
                };
                // Enforce cross-account encrypted_content isolation: only replay
                // blobs created by Responses on the same account (or legacy untagged
                // `"responses"` blocks).
                let compatible = match (block.provider_hint.as_deref(), responses_account_hint) {
                    (None, _) | (Some("responses"), _) => true,
                    (Some(hint), Some(target_hint)) if hint == target_hint => true,
                    (Some(hint), None) if hint.starts_with("responses") => true,
                    _ => false,
                };
                if !compatible {
                    continue;
                }
                let mut item = serde_json::Map::new();
                item.insert("type".to_owned(), json!("reasoning"));
                if let Some(id) = block.signature.as_deref().filter(|s| !s.is_empty()) {
                    item.insert("id".to_owned(), json!(id));
                }
                let summary = match block.text.as_deref().filter(|s| !s.is_empty()) {
                    Some(text) => json!([{"type": "summary_text", "text": text}]),
                    None => json!([]),
                };
                item.insert("summary".to_owned(), summary);
                item.insert("encrypted_content".to_owned(), json!(encrypted));
                items.push(Value::Object(item));
            }
            if !items.is_empty() {
                message["_responses_reasoning_items"] = Value::Array(items);
            }
        }
        Protocol::Gemini => {
            attach_gemini_tool_call_extras(message, source, signed_gemini.as_deref());
        }
        _ => {
            let text: String = source
                .reasoning_blocks
                .iter()
                .filter(|block| {
                    !block.provider_hint.as_deref().is_some_and(|h| {
                        h.starts_with(PERSISTENT_OUTPUT) || h.starts_with(TOOL_CALL_EXTRA)
                    })
                })
                .filter_map(|block| block.text.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.is_empty() {
                message["reasoning_content"] = json!(text);
            }
            if protocol == Protocol::OpenAi && crate::family::is_gemini(model) {
                attach_gemini_tool_call_extras(message, source, signed_gemini.as_deref());
            }
        }
    }
}

/// Re-attaches stored per-call Gemini `extra_content` (such as
/// `google.thought_signature`) onto matching tool calls, falling back to the
/// message-level `signed_gemini` signature on the first call when absent.
pub(in crate::engine) fn attach_gemini_tool_call_extras(
    message: &mut Value,
    source: &Message,
    signed_gemini: Option<&str>,
) {
    let Some(Value::Array(calls)) = message.get_mut("tool_calls") else {
        return;
    };
    let mut attached_signature = false;
    for block in &source.reasoning_blocks {
        let Some(call_id) = block
            .provider_hint
            .as_deref()
            .and_then(|hint| hint.strip_prefix(TOOL_CALL_EXTRA))
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let Some(raw) = block.redacted_data.as_deref().filter(|s| !s.is_empty()) else {
            continue;
        };
        let Ok(Value::Object(extra_obj)) = serde_json::from_str::<Value>(raw) else {
            continue;
        };
        if !extra_obj.contains_key("google") {
            continue;
        }
        for call in calls.iter_mut() {
            let Some(call_obj) = call.as_object_mut() else {
                continue;
            };
            if call_obj.get("id").and_then(Value::as_str) == Some(call_id) {
                if extra_obj
                    .get("google")
                    .and_then(|g| g.get("thought_signature"))
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.is_empty())
                {
                    attached_signature = true;
                }
                call_obj.insert("extra_content".to_owned(), Value::Object(extra_obj.clone()));
                break;
            }
        }
    }
    if !attached_signature {
        if let Some(signature) = signed_gemini {
            if let Some(Value::Object(first)) = calls.first_mut() {
                let mut extra = first
                    .get("extra_content")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                let mut google = extra
                    .get("google")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                google.insert("thought_signature".to_owned(), json!(signature));
                extra.insert("google".to_owned(), Value::Object(google));
                first.insert("extra_content".to_owned(), Value::Object(extra));
            }
        }
    }
}

/// Attaches one compiler breakpoint to the last content block, never to an
/// empty `text` block. A pure tool-call assistant keeps only `tool_use`
/// blocks, so the marker lands on the final tool call.
pub(in crate::engine) fn mark_compiler_breakpoint(message: &mut Value, marker: Value) {
    let content = match message.get_mut("content") {
        Some(Value::Array(blocks)) => {
            if let Some(Value::Object(last)) = blocks.last_mut() {
                if last.get("type").and_then(Value::as_str) == Some("text")
                    && last
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                {
                    blocks.pop();
                }
            }
            if let Some(Value::Object(last)) = blocks.last_mut() {
                last.insert("cache_control".to_owned(), marker);
            }
            return;
        }
        Some(Value::String(text)) if !text.is_empty() => Value::Array(vec![
            json!({"type": "text", "text": text, "cache_control": marker}),
        ]),
        _ => {
            // A pure tool-call assistant has no content array yet; the marker
            // is hoisted onto the last `tool_use` block by `to_anthropic`.
            message["cache_control"] = marker;
            return;
        }
    };
    message["content"] = content;
}

/// Ensures Anthropic's global `cache_control` count never exceeds
/// `max_blocks` across `tools`, `system` and `messages`. Returns whether any
/// byte changed, so callers can skip re-encoding an unchanged payload.
pub fn cap_anthropic_cache_controls(req_body: &mut serde_json::Value, max_blocks: usize) -> bool {
    let Some(root) = req_body.as_object_mut() else {
        return false;
    };
    let mut changed = false;

    // A breakpoint on an empty text block is an immediate HTTP 400. Drop the
    // marker (never the block) so a malformed compiler view still sends.
    if let Some(messages) = root.get_mut("messages").and_then(Value::as_array_mut) {
        for message in messages {
            let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) else {
                continue;
            };
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text")
                    && block
                        .get("text")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    && block
                        .as_object_mut()
                        .and_then(|object| object.remove("cache_control"))
                        .is_some()
                {
                    changed = true;
                }
            }
        }
    }

    let count_controls = |root: &serde_json::Map<String, Value>| -> usize {
        let mut count = 0usize;
        for key in ["tools", "system"] {
            if let Some(blocks) = root.get(key).and_then(Value::as_array) {
                count += blocks
                    .iter()
                    .filter(|block| block.get("cache_control").is_some())
                    .count();
            }
        }
        if let Some(messages) = root.get("messages").and_then(Value::as_array) {
            for message in messages {
                if let Some(blocks) = message.get("content").and_then(Value::as_array) {
                    count += blocks
                        .iter()
                        .filter(|block| block.get("cache_control").is_some())
                        .count();
                }
            }
        }
        count
    };

    let mut total = count_controls(root);
    if total <= max_blocks {
        return changed;
    }
    // Only when over Anthropic's ceiling: if `system` already carries a
    // cache_control marker, trim `tools` first because Anthropic caches
    // `tools` + `system` together under `system`'s breakpoint in prefix order.
    let system_has_control = root
        .get("system")
        .and_then(Value::as_array)
        .is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block.get("cache_control").is_some())
        });
    if system_has_control {
        if let Some(tools) = root.get_mut("tools").and_then(Value::as_array_mut) {
            for tool in tools {
                if total <= max_blocks {
                    break;
                }
                if tool
                    .as_object_mut()
                    .and_then(|object| object.remove("cache_control"))
                    .is_some()
                {
                    total -= 1;
                    changed = true;
                }
            }
        }
    }
    if total <= max_blocks {
        return changed;
    }
    if let Some(system) = root.get_mut("system").and_then(Value::as_array_mut) {
        for block in system {
            if total <= max_blocks {
                break;
            }
            if block
                .as_object_mut()
                .and_then(|object| object.remove("cache_control"))
                .is_some()
            {
                total -= 1;
                changed = true;
            }
        }
    }
    if total > max_blocks {
        if let Some(messages) = root.get_mut("messages").and_then(Value::as_array_mut) {
            for message in messages {
                if total <= max_blocks {
                    break;
                }
                if let Some(blocks) = message.get_mut("content").and_then(Value::as_array_mut) {
                    for block in blocks {
                        if total <= max_blocks {
                            break;
                        }
                        if block
                            .as_object_mut()
                            .and_then(|object| object.remove("cache_control"))
                            .is_some()
                        {
                            total -= 1;
                            changed = true;
                        }
                    }
                }
            }
        }
    }
    changed
}
