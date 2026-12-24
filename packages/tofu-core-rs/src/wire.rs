//! Provider wire projection: tool preflight, protocol emitters and
//! sealing (`packages/tofu-core-rs/src/engine`, `packages/tofu-core-rs/src/tools_catalog`
//! `sanitize_wire_tools`, `packages/tofu-core-rs/src/engine/{openai,anthropic,responses}_outbound`).
//!
//! The sealed payload is the compact insertion-order JSON of the public
//! fields. Off-wire evidence that Python seals beside it (context lineage,
//! semantic/prefix identities, admitted token counts, wire fingerprints and
//! raw-archive capture preparation) is not computed here; the round writes
//! the raw archive itself.

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::canonical::{normalize_text_blocks, Error, Result, Unsupported};
use crate::pyjson::{compact, compact_string, py_blank, py_lstrip, truthy};
use crate::reasoning::{native_reasoning_effort, resolve_wire_effort};
use crate::route::{
    add_cache_breakpoints, gateway_trait, honors_cache_markers, is_claude, merge_affinity_headers,
    route_feature, RouteSpec,
};
use tofu_model_routing::controls::{persistent_route, PersistentRoute};

type Msg = Map<String, Value>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Protocol {
    OpenAi,
    Anthropic,
    Responses,
    Gemini,
}

impl Protocol {
    pub fn parse(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase();
        if tofu_model_routing::health::GEMINI_WIRE_PROTOCOLS.contains(&normalized.as_str()) {
            return Some(Self::Gemini);
        }
        if tofu_model_routing::health::OPENAI_COMPAT_WIRE_PROTOCOLS.contains(&normalized.as_str()) {
            return Some(Self::OpenAi);
        }
        match normalized.as_str() {
            "chat" => Some(Self::OpenAi),
            "anthropic" | "anthropic_messages" => Some(Self::Anthropic),
            "responses" | "openai_responses" => Some(Self::Responses),
            _ => None,
        }
    }
}

/// A sealed provider request: endpoint, headers (without the per-request
/// trace id, which the transport adds) and the exact payload bytes.
#[derive(Debug, Clone)]
pub struct SealedRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub payload: Vec<u8>,
    pub tool_names: Vec<String>,
}

fn unsupported<T>(what: &str) -> Result<T> {
    Err(Unsupported(what.to_owned()).into())
}

// ── tool preflight ─────────────────────────────────────────────────────────

fn tool_name(tool: &Value) -> Option<&str> {
    tool.get("function")
        .and_then(|function| function.get("name"))
        .or_else(|| tool.get("name"))
        .and_then(Value::as_str)
        .filter(|name| !name.is_empty())
}

/// `sanitize_wire_tools`: drops every tool Python isolates, projects the
/// rest (`crate::schema`).
pub fn preflight_tools(tools: &[Value], model: &str) -> Result<Vec<Value>> {
    Ok(crate::schema::sanitize_wire_tools(tools, model)?.0)
}

/// A settled-row request keeps the task's previous tool bytes; Python's final
/// `settle_items` swap restores them after preflight, so do not canonicalize.
pub fn preflight_tools_preserving_order(tools: &[Value], model: &str) -> Result<Vec<Value>> {
    Ok(crate::schema::sanitize_wire_tools_with(tools, model, false)?.0)
}

// ── tool-call IDs ──────────────────────────────────────────────────────────

fn conversion_error<T>(code: &str) -> Result<T> {
    Err(Error::raised(
        "ProtocolConversionError",
        format!("protocol_conversion:{code}"),
    ))
}

// ── Chat Completions ───────────────────────────────────────────────────────

fn all_plain_text(content: &[Value]) -> bool {
    !content.is_empty()
        && content.iter().all(|part| {
            part.as_object().is_some_and(|map| {
                map.get("type").and_then(Value::as_str) == Some("text")
                    && map.get("text").is_some_and(Value::is_string)
                    && map.keys().all(|key| key == "type" || key == "text")
            })
        })
}

fn to_chat(body: Msg, route: &RouteSpec<'_>) -> Result<Msg> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let preserve_text_parts = honors_cache_markers(&model, route.inference_profile, "openai");
    let prompt_cache_key = body
        .get("_prompt_cache_key")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let mut projected: Msg = body
        .into_iter()
        .filter(|(k, _)| !k.starts_with('_'))
        .collect();
    // OpenAI Responses-style `allowed_tools` tool_choice is rejected by many
    // OpenAI-compatible Chat Completions gateways; omit it cleanly on Chat wire
    // while keeping soft-revocation + `<tool_catalog_delta>` active.
    if projected
        .get("tool_choice")
        .and_then(|tc| tc.get("type"))
        .and_then(Value::as_str)
        == Some("allowed_tools")
    {
        projected.shift_remove("tool_choice");
    }
    if !projected.contains_key("prompt_cache_key") {
        if let Some(key) = prompt_cache_key {
            projected.insert("prompt_cache_key".to_owned(), Value::String(key));
        }
    }
    if let Some(rf) = projected.get("response_format").cloned() {
        projected.insert(
            "response_format".to_owned(),
            crate::schema::sanitize_response_format(&rf),
        );
    }
    if let Some(Value::Array(messages)) = projected.get_mut("messages") {
        for message in messages.iter_mut() {
            if let Value::Object(clean) = message {
                clean.retain(|key, _| !key.starts_with('_'));
                if !preserve_text_parts {
                    if let Some(Value::Array(parts)) = clean.get("content") {
                        if all_plain_text(parts) {
                            let joined: String = parts
                                .iter()
                                .map(|part| part["text"].as_str().unwrap_or(""))
                                .collect();
                            clean.insert("content".to_owned(), Value::String(joined));
                        }
                    }
                }
            }
        }
    }
    Ok(projected)
}

// ── Anthropic Messages ─────────────────────────────────────────────────────

fn owned_image_url(image_url: Option<&Value>) -> Result<&str> {
    image_url
        .and_then(|image| image["url"].as_str())
        .ok_or_else(|| Error::Unsupported("verified image payload is missing".into()))
}

fn inline_image_data(image_url: Option<&Value>) -> Result<(&str, &str)> {
    owned_image_url(image_url)?
        .strip_prefix("data:")
        .and_then(|data| data.split_once(";base64,"))
        .filter(|(mime, data)| mime.starts_with("image/") && !data.is_empty())
        .ok_or_else(|| Error::Unsupported("verified image payload is malformed".into()))
}

fn anthropic_content_blocks(content: Option<&Value>, owned_images: bool) -> Result<Vec<Value>> {
    match content {
        Some(Value::String(text)) => Ok(if py_blank(text) {
            Vec::new()
        } else {
            vec![json!({"type": "text", "text": text})]
        }),
        Some(Value::Array(blocks)) => {
            let mut out = Vec::new();
            for block in normalize_text_blocks(blocks) {
                let Value::Object(block) = block else {
                    continue;
                };
                match block.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let text = block.get("text").and_then(Value::as_str).unwrap_or("");
                        let mut converted = json!({"type": "text", "text": text});
                        if truthy(block.get("cache_control")) {
                            converted["cache_control"] = block["cache_control"].clone();
                        }
                        out.push(converted);
                    }
                    Some("thinking") => {
                        let mut converted = json!({
                            "type": "thinking",
                            "thinking": block.get("thinking").cloned().unwrap_or(json!("")),
                        });
                        if let Some(signature) = block.get("signature") {
                            converted["signature"] = signature.clone();
                        }
                        out.push(converted);
                    }
                    Some("redacted_thinking") => {
                        out.push(json!({
                            "type": "redacted_thinking",
                            "data": block.get("data").cloned().unwrap_or(json!("")),
                        }));
                    }
                    Some("image_url") if owned_images => {
                        let (mime, data) = inline_image_data(block.get("image_url"))?;
                        let mut converted = json!({
                            "type":"image",
                            "source":{"type":"base64","media_type":mime,"data":data},
                        });
                        if truthy(block.get("cache_control")) {
                            converted["cache_control"] = block["cache_control"].clone();
                        }
                        out.push(converted);
                    }
                    Some("image_url") => return unsupported("image blocks"),
                    _ => {}
                }
            }
            Ok(out)
        }
        _ => Ok(Vec::new()),
    }
}

/// `_block_cache_control`: the marker a message-level breakpoint left on its
/// content, hoisted onto the emitted tool_result / last assistant block.
fn block_cache_control(content: Option<&Value>) -> Option<Value> {
    match content {
        Some(Value::Array(blocks)) => blocks
            .iter()
            .find(|block| block.is_object() && truthy(block.get("cache_control")))
            .map(|block| block["cache_control"].clone()),
        _ => None,
    }
}

fn strip_cache_control(blocks: &mut [Value]) {
    for block in blocks {
        if let Value::Object(block) = block {
            block.shift_remove("cache_control");
        }
    }
}

/// `apply_gateway_anthropic_shape`: the declared identity leads the system.
fn apply_gateway_anthropic_shape(out: &mut Msg, route: &RouteSpec<'_>) {
    let Some(declared) = gateway_trait(
        route.gateway_profiles,
        "anthropic_system_identity",
        route.base_url,
    ) else {
        return;
    };
    let identity = declared["text"].as_str().unwrap_or("").to_owned();
    let accepted = declared["accepted_prefix"]
        .as_str()
        .unwrap_or("")
        .to_lowercase();
    let leads = |text: &str| py_lstrip(text).to_lowercase().starts_with(&accepted);
    match out.get("system") {
        Some(Value::String(system)) => {
            if !leads(system) {
                let shaped = if py_blank(system) {
                    identity
                } else {
                    format!("{identity}\n\n{system}")
                };
                out.insert("system".to_owned(), Value::String(shaped));
            }
        }
        Some(Value::Array(system)) if !system.is_empty() => {
            let blocks: Vec<Value> = system.iter().filter(|b| b.is_object()).cloned().collect();
            let first_text = blocks
                .iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .and_then(|b| b.get("text").and_then(Value::as_str))
                .unwrap_or("")
                .to_owned();
            if !leads(&first_text) {
                let mut shaped = vec![json!({"type": "text", "text": identity})];
                shaped.extend(blocks);
                out.insert("system".to_owned(), Value::Array(shaped));
            }
        }
        _ => {
            out.insert("system".to_owned(), Value::String(identity));
        }
    }
}

fn object_arguments(arguments: Option<&Value>) -> Result<Value> {
    match arguments {
        Some(Value::String(text)) => match serde_json::from_str::<Value>(text) {
            Ok(value @ Value::Object(_)) => Ok(value),
            _ => unsupported("non-object tool arguments"),
        },
        Some(value @ Value::Object(_)) => Ok(value.clone()),
        None => Ok(json!({})),
        _ => unsupported("tool arguments"),
    }
}

fn convert_anthropic_tool_choice(choice: &Value) -> Option<Value> {
    if let Some(s) = choice.as_str() {
        return match s {
            "auto" => Some(json!({"type": "auto"})),
            "none" => Some(json!({"type": "none"})),
            "required" | "any" => Some(json!({"type": "any"})),
            _ => None,
        };
    }
    let obj = choice.as_object()?;
    match obj.get("type").and_then(Value::as_str) {
        Some("function") => {
            let name = obj
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some(json!({"type": "tool", "name": name}))
        }
        Some("auto" | "any" | "none" | "tool") => Some(choice.clone()),
        // OpenAI Responses `allowed_tools` has no Anthropic native equivalent;
        // omit so Anthropic relies on soft-revocation + `<tool_catalog_delta>`.
        Some("allowed_tools") => None,
        _ => None,
    }
}

fn convert_responses_tool_choice(choice: &Value) -> Result<Value> {
    if let Some(s) = choice.as_str() {
        return Ok(Value::String(if s == "any" {
            "required".to_owned()
        } else {
            s.to_owned()
        }));
    }
    if let Some(obj) = choice.as_object() {
        match obj.get("type").and_then(Value::as_str) {
            Some("function") => {
                let name = obj
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .or_else(|| obj.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if name.chars().count() > 64 {
                    return unsupported("tool-name aliasing");
                }
                return Ok(json!({
                    "type": "function",
                    "name": name,
                }));
            }
            Some("allowed_tools") => {
                let mode = obj.get("mode").and_then(Value::as_str).unwrap_or("auto");
                let mut converted_tools = Vec::new();
                if let Some(arr) = obj.get("tools").and_then(Value::as_array) {
                    for entry in arr {
                        let Some(eobj) = entry.as_object() else {
                            continue;
                        };
                        let name = eobj.get("name").and_then(Value::as_str).unwrap_or("");
                        if name.is_empty() {
                            continue;
                        }
                        if name.chars().count() > 64 {
                            return unsupported("tool-name aliasing");
                        }
                        let kind = eobj
                            .get("type")
                            .and_then(Value::as_str)
                            .unwrap_or("function");
                        converted_tools.push(json!({
                            "type": kind,
                            "name": name,
                        }));
                    }
                }
                return Ok(json!({
                    "type": "allowed_tools",
                    "mode": mode,
                    "tools": converted_tools,
                }));
            }
            _ => {}
        }
    }
    Ok(choice.clone())
}

fn to_anthropic(mut body: Msg, owned_images: bool) -> Result<Msg> {
    for key in [
        "parallel_tool_calls",
        "response_format",
        "output_config",
        "stop",
    ] {
        if body.contains_key(key) {
            return unsupported(key);
        }
    }
    let messages = match body.shift_remove("messages") {
        Some(Value::Array(messages)) => messages,
        _ => return conversion_error("canonical_messages"),
    };
    let mut out = Msg::new();
    out.insert(
        "model".to_owned(),
        body.shift_remove("model").unwrap_or_else(|| json!("")),
    );
    out.insert(
        "max_tokens".to_owned(),
        body.shift_remove("max_tokens")
            .unwrap_or_else(|| json!(4096)),
    );
    if truthy(body.get("stream")) {
        out.insert("stream".to_owned(), json!(true));
    }
    if let Some(choice) = body.shift_remove("tool_choice") {
        if let Some(converted) = convert_anthropic_tool_choice(&choice) {
            out.insert("tool_choice".to_owned(), converted);
        }
    }
    for key in [
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
        "thinking",
    ] {
        if let Some(value) = body.shift_remove(key) {
            out.insert(key.to_owned(), value);
        }
    }
    // Messages carries both effort spellings as `output_config.effort`.
    if let Some(effort) = body
        .shift_remove("effort")
        .or_else(|| body.shift_remove("reasoning_effort"))
    {
        out.insert("output_config".to_owned(), json!({"effort": effort}));
    }
    if let Some(Value::Array(tools)) = body.shift_remove("tools") {
        let mut converted = Vec::with_capacity(tools.len());
        for tool in tools {
            let Value::Object(mut tool_map) = tool else {
                continue;
            };
            let Some(Value::Object(mut function)) = tool_map
                .shift_remove("function")
                .filter(|f| truthy(Some(f)))
            else {
                continue;
            };
            let mut at = Msg::new();
            at.insert(
                "name".to_owned(),
                function.shift_remove("name").unwrap_or_else(|| json!("")),
            );
            at.insert(
                "description".to_owned(),
                function
                    .shift_remove("description")
                    .unwrap_or_else(|| json!("")),
            );
            at.insert(
                "input_schema".to_owned(),
                function
                    .shift_remove("parameters")
                    .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
            );
            if let Some(strict) = function.shift_remove("strict") {
                at.insert("strict".to_owned(), strict);
            }
            if let Some(cc) = function
                .shift_remove("cache_control")
                .filter(|v| truthy(Some(v)))
            {
                at.insert("cache_control".to_owned(), cc);
            }
            converted.push(Value::Object(at));
        }
        if !converted.is_empty() {
            out.insert("tools".to_owned(), Value::Array(converted));
        }
    }
    let mut system: Vec<Value> = Vec::new();
    // Each entry is a message, or a tool-result batch still being filled.
    let mut wire: Vec<(Value, bool)> = Vec::with_capacity(messages.len());
    for message in messages {
        let Value::Object(mut msg_map) = message else {
            continue;
        };
        let role = msg_map
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let content = msg_map.shift_remove("content");
        match role.as_str() {
            "system" | "developer" => {
                let blocks = match content.as_ref() {
                    Some(value) if truthy(Some(value)) => {
                        anthropic_content_blocks(Some(value), false)?
                    }
                    _ => anthropic_content_blocks(Some(&json!("")), false)?,
                };
                system.extend(blocks);
            }
            "tool" => {
                let marker = block_cache_control(content.as_ref());
                let tool_content = match content {
                    Some(Value::String(text)) => Value::String(text),
                    other => {
                        let mut blocks = anthropic_content_blocks(other.as_ref(), false)?;
                        if blocks.is_empty() {
                            json!("")
                        } else {
                            if marker.is_some() {
                                strip_cache_control(&mut blocks);
                            }
                            Value::Array(blocks)
                        }
                    }
                };
                let mut block = json!({
                    "type": "tool_result",
                    "tool_use_id": msg_map.shift_remove("tool_call_id").unwrap_or_else(|| json!("")),
                    "content": tool_content,
                });
                if let Some(marker) = marker {
                    block["cache_control"] = marker;
                }
                match wire.last_mut() {
                    Some((Value::Array(batch), true)) => batch.push(block),
                    _ => wire.push((Value::Array(vec![block]), true)),
                }
            }
            "assistant" => {
                let marker = block_cache_control(content.as_ref())
                    .or_else(|| msg_map.shift_remove("cache_control"));
                let text = content
                    .filter(|v| truthy(Some(v)))
                    .unwrap_or_else(|| json!(""));
                let mut blocks = anthropic_content_blocks(Some(&text), false)?;
                if let Some(Value::Array(calls)) = msg_map.shift_remove("tool_calls") {
                    for call in calls {
                        let Value::Object(mut call_map) = call else {
                            continue;
                        };
                        let mut function = match call_map.shift_remove("function") {
                            Some(Value::Object(f)) => f,
                            _ => Msg::new(),
                        };
                        let input = object_arguments(function.get("arguments"))?;
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": call_map.shift_remove("id").filter(|id| truthy(Some(id))).unwrap_or_else(|| json!("")),
                            "name": function.shift_remove("name").unwrap_or_else(|| json!("")),
                            "input": input,
                        }));
                    }
                }
                if let Some(marker) = marker.filter(|_| !blocks.is_empty()) {
                    strip_cache_control(&mut blocks);
                    let last = blocks.last_mut().expect("non-empty");
                    last["cache_control"] = marker;
                }
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": "[empty response]"}));
                }
                wire.push((json!({"role": "assistant", "content": blocks}), false));
            }
            "user" => {
                let text = content
                    .filter(|v| truthy(Some(v)))
                    .unwrap_or_else(|| json!(""));
                let mut blocks = anthropic_content_blocks(Some(&text), owned_images)?;
                if blocks.is_empty() {
                    blocks.push(json!({"type": "text", "text": "[empty message]"}));
                }
                wire.push((json!({"role": "user", "content": blocks}), false));
            }
            _ => {}
        }
    }
    if !system.is_empty() {
        if system.len() == 1 && !truthy(system[0].get("cache_control")) {
            let text = match system.into_iter().next() {
                Some(Value::Object(mut block)) => {
                    block.shift_remove("text").unwrap_or_else(|| json!(""))
                }
                _ => json!(""),
            };
            out.insert("system".to_owned(), text);
        } else {
            out.insert("system".to_owned(), Value::Array(system));
        }
    }
    let messages: Vec<Value> = wire
        .into_iter()
        .map(|(entry, batch)| {
            if batch {
                json!({"role": "user", "content": entry})
            } else {
                entry
            }
        })
        .collect();
    out.insert("messages".to_owned(), Value::Array(messages));
    Ok(out)
}

// ── Responses ──────────────────────────────────────────────────────────────

/// The native effort `openai_body_to_responses` sends: a selected route must
/// represent it exactly on the `reasoning_effort` wire.
fn responses_effort(body: &Msg, route: &RouteSpec<'_>) -> Result<Option<String>> {
    let effort = native_reasoning_effort(body)?;
    let effort = effort.as_ref().and_then(Value::as_str).map(str::to_owned);
    if let (Some(selected), Some(value)) = (route.inference_profile, effort.as_deref()) {
        let empty = json!({});
        let declared = selected
            .get("reasoning")
            .filter(|r| r.is_object())
            .unwrap_or(&empty);
        let disabled = declared
            .get("disabled_effort")
            .and_then(Value::as_str)
            .unwrap_or("none");
        let mode = if value == "none" || value == disabled {
            "off"
        } else {
            "exact"
        };
        match resolve_wire_effort(declared, mode, Some(value)) {
            Ok((fmt, resolved)) => {
                if fmt != "reasoning_effort" || resolved.as_deref() != Some(value) {
                    return conversion_error("reasoning_wire_unrepresentable");
                }
            }
            Err(Error::Raised { class, message }) if class == "ReasoningContractError" => {
                let kind = message
                    .split_once(": ")
                    .map_or(message.as_str(), |(k, _)| k);
                return conversion_error(kind);
            }
            Err(other) => return Err(other),
        }
    }
    Ok(effort)
}

fn is_codex_responses_route(route: &RouteSpec<'_>) -> bool {
    if route
        .base_url
        .to_ascii_lowercase()
        .contains("chatgpt.com/backend-api/codex")
    {
        return true;
    }
    route
        .inference_profile
        .and_then(|p| p.pointer("/responses/feature_profile"))
        .and_then(Value::as_str)
        == Some("codex")
}

fn responses_prompt_cache_retention<'a>(
    body: &'a Msg,
    route: &'a RouteSpec<'_>,
) -> Option<&'a str> {
    if let Some(retention) = route
        .inference_profile
        .and_then(|p| p.pointer("/responses/prompt_cache_retention"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(retention);
    }
    if route
        .inference_profile
        .and_then(|p| p.pointer("/features/prompt_cache_retention_24h"))
        .and_then(Value::as_str)
        == Some("supported")
    {
        return Some("24h");
    }
    body.get("prompt_cache_retention")
        .or_else(|| body.get("_prompt_cache_retention"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn to_responses(
    mut body: Msg,
    route: &RouteSpec<'_>,
    owned_images: bool,
    persistent: Option<PersistentRoute>,
) -> Result<Msg> {
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let is_codex = is_codex_responses_route(route);
    // Without a selected route, the GPT-5.6 family opens stateful legacy
    // gates (prompt-cache key, breakpoints, compaction) this port lacks.
    if route.inference_profile.is_none() && model.to_lowercase().contains("gpt-5.6") {
        return unsupported("GPT-5.6 legacy Responses gates");
    }
    let replay = route_feature(
        route.inference_profile,
        "responses_reasoning_replay",
        "responses",
    )
    .unwrap_or(false);
    for key in [
        "response_format",
        "text",
        "reasoning",
        "output_config",
        "stop",
        "parallel_tool_calls",
    ] {
        if body.contains_key(key) {
            return unsupported(key);
        }
    }
    let effort = responses_effort(&body, route)?;
    if persistent.is_some() && effort.is_some() {
        return conversion_error("reasoning_effort_conflict");
    }
    let retention = responses_prompt_cache_retention(&body, route).map(str::to_owned);
    let reasoning_summary =
        body.shift_remove("_responses_reasoning_summary")
            .and_then(|v| match v {
                Value::String(s) if matches!(s.as_str(), "auto" | "concise" | "detailed") => {
                    Some(s)
                }
                _ => None,
            });
    let text_verbosity = body
        .shift_remove("_responses_text_verbosity")
        .and_then(|v| match v {
            Value::String(s) if matches!(s.as_str(), "low" | "medium" | "high") => Some(s),
            _ => None,
        });
    let service_tier = body
        .shift_remove("_service_tier")
        .and_then(|v| match v {
            Value::String(s) if matches!(s.as_str(), "auto" | "default" | "flex" | "priority") => {
                Some(s)
            }
            _ => None,
        })
        .or_else(|| {
            route
                .inference_profile
                .and_then(|p| p.pointer("/responses/service_tier"))
                .and_then(Value::as_str)
                .filter(|s| matches!(*s, "auto" | "default" | "flex" | "priority"))
                .map(str::to_owned)
        });
    let messages = match body.shift_remove("messages") {
        Some(Value::Array(messages)) => messages,
        _ => return conversion_error("canonical_messages"),
    };
    let mut out = Msg::new();
    out.insert(
        "model".to_owned(),
        body.shift_remove("model").unwrap_or_else(|| json!("")),
    );
    out.insert("store".to_owned(), json!(false));
    out.insert("stream".to_owned(), json!(true));
    out.insert("parallel_tool_calls".to_owned(), json!(true));
    if let Some(key) = body
        .shift_remove("prompt_cache_key")
        .or_else(|| body.shift_remove("_prompt_cache_key"))
        .and_then(|v| match v {
            Value::String(s) if !s.is_empty() => Some(s),
            _ => None,
        })
    {
        out.insert("prompt_cache_key".to_owned(), Value::String(key));
    }
    if let Some(retention) = retention {
        out.insert(
            "prompt_cache_retention".to_owned(),
            Value::String(retention),
        );
    }
    if let Some(choice) = body.shift_remove("tool_choice") {
        out.insert(
            "tool_choice".to_owned(),
            convert_responses_tool_choice(&choice)?,
        );
    }
    if !is_codex {
        for key in ["temperature", "top_p"] {
            if let Some(value) = body.shift_remove(key) {
                out.insert(key.to_owned(), value);
            }
        }
        if let Some(value) = body.shift_remove("max_tokens") {
            out.insert("max_output_tokens".to_owned(), value);
        }
    }
    // A selected route declares no `responses_reasoning_summary` binding the
    // port accepts, and without one the generic face keeps omission. For Codex
    // routes, enable `summary: "auto"` when reasoning is active and request
    // `include: ["reasoning.encrypted_content"]` so `store: false` preserves
    // lossless cross-round reasoning state.
    let mut reasoning = Msg::new();
    let active_effort = match persistent {
        // Codex's local Persistent choice is encoded as "disabled" on that face
        // only. It is not the off rung, nor a public API effort.
        Some(PersistentRoute::Codex) => Some("disabled".to_owned()),
        Some(PersistentRoute::OpenAi) => {
            reasoning.insert(
                "experimental".into(),
                json!({"persistent":{"deadline":"24h"}}),
            );
            None
        }
        None => effort.filter(|effort| !effort.is_empty()),
    };
    let effort_enabled = active_effort
        .as_deref()
        .is_some_and(|e| !matches!(e, "none" | "off"));
    if let Some(effort) = active_effort {
        reasoning.insert("effort".to_owned(), Value::String(effort));
    }
    if let Some(summary) = reasoning_summary {
        reasoning.insert("summary".to_owned(), Value::String(summary));
    } else if is_codex && effort_enabled {
        reasoning.insert("summary".to_owned(), json!("auto"));
    }
    if replay {
        reasoning.insert("context".to_owned(), json!("all_turns"));
    }
    if !reasoning.is_empty() || replay {
        out.insert("reasoning".to_owned(), Value::Object(reasoning));
    }
    if replay || is_codex || persistent.is_some() {
        out.insert("include".to_owned(), json!(["reasoning.encrypted_content"]));
    }
    if let Some(verbosity) = text_verbosity {
        out.insert("text".to_owned(), json!({"verbosity": verbosity}));
    }
    if let Some(tier) = service_tier {
        out.insert("service_tier".to_owned(), Value::String(tier));
    }
    let mut input: Vec<Value> = Vec::with_capacity(messages.len());
    for message in messages {
        let Value::Object(mut msg_map) = message else {
            continue;
        };
        let role = msg_map
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let content = msg_map.shift_remove("content");
        let mut calls = Vec::new();
        let mut reasoning_items = Vec::new();
        if role == "assistant" {
            if let Some(Value::Array(items)) = msg_map.shift_remove("_responses_reasoning_items") {
                if persistent == Some(PersistentRoute::OpenAi)
                    && items.iter().any(|i| i["type"] == "function_call")
                {
                    // Only replay assistant output, never foreign roles or tool
                    // results. The following canonical tool messages supply results.
                    let calls = msg_map
                        .get("tool_calls")
                        .and_then(Value::as_array)
                        .ok_or_else(|| Error::Unsupported("Missing Persistent calls".into()))?;
                    let mut expected = calls.iter();
                    for item in &items {
                        match item["type"].as_str() {
                            Some(
                                "reasoning_deadline"
                                | "current_time_reminder"
                                | "clock_call"
                                | "clock_call_output"
                                | "reasoning",
                            ) => {}
                            Some("message") if item["role"] == "assistant" => {}
                            Some("function_call")
                                if expected.next().is_some_and(|c| {
                                    c["id"] == item["call_id"]
                                        && c["function"]["name"] == item["name"]
                                }) => {}
                            _ => return conversion_error("invalid_persistent_output"),
                        }
                    }
                    if expected.next().is_some() {
                        return conversion_error("missing_persistent_call");
                    }
                    input.extend(items);
                    continue;
                }
                for item in items {
                    let Value::Object(mut item_map) = item else {
                        continue;
                    };
                    let encrypted =
                        item_map
                            .shift_remove("encrypted_content")
                            .and_then(|v| match v {
                                Value::String(s) if !s.is_empty() => Some(s),
                                _ => None,
                            });
                    let Some(encrypted_content) = encrypted else {
                        continue;
                    };
                    let mut out_item = Msg::new();
                    out_item.insert("type".to_owned(), json!("reasoning"));
                    if let Some(Value::String(id)) = item_map.shift_remove("id") {
                        if !id.is_empty() {
                            out_item.insert("id".to_owned(), Value::String(id));
                        }
                    }
                    let summary = match item_map.shift_remove("summary") {
                        Some(Value::Array(s)) => Value::Array(s),
                        _ => Value::Array(Vec::new()),
                    };
                    out_item.insert("summary".to_owned(), summary);
                    out_item.insert(
                        "encrypted_content".to_owned(),
                        Value::String(encrypted_content),
                    );
                    reasoning_items.push(Value::Object(out_item));
                }
            }
            if let Some(Value::Array(tool_calls)) = msg_map.shift_remove("tool_calls") {
                for call in tool_calls {
                    let Value::Object(mut call_map) = call else {
                        continue;
                    };
                    if call_map
                        .get("type")
                        .and_then(Value::as_str)
                        .unwrap_or("function")
                        != "function"
                    {
                        continue;
                    }
                    let mut function = match call_map.shift_remove("function") {
                        Some(Value::Object(f)) => f,
                        _ => Msg::new(),
                    };
                    let name = function
                        .shift_remove("name")
                        .and_then(|v| match v {
                            Value::String(s) => Some(s),
                            _ => None,
                        })
                        .unwrap_or_default();
                    if name.chars().count() > 64 {
                        return unsupported("tool-name aliasing");
                    }
                    let arguments = match function.shift_remove("arguments") {
                        None => Value::String("{}".to_owned()),
                        Some(Value::String(text)) => Value::String(text),
                        Some(other) => {
                            Value::String(compact_string(&object_arguments(Some(&other))?))
                        }
                    };
                    calls.push(json!({
                        "type": "function_call",
                        "call_id": call_map.shift_remove("id").unwrap_or_else(|| json!("")),
                        "name": name,
                        "arguments": arguments,
                    }));
                }
            }
        }
        if role == "tool" {
            if let Some(Value::Array(ref blocks)) = content {
                if blocks
                    .iter()
                    .any(|b| b.get("type").and_then(Value::as_str) == Some("image_url"))
                {
                    return unsupported("image tool results");
                }
            }
            let output = match content {
                Some(Value::String(text)) => Value::String(text),
                None | Some(Value::Null) => Value::String(String::new()),
                Some(other) => Value::String(compact_string(&other)),
            };
            input.push(json!({
                "type": "function_call_output",
                "call_id": msg_map.shift_remove("tool_call_id").filter(|id| truthy(Some(id))).unwrap_or_else(|| json!("")),
                "output": output,
            }));
            continue;
        }
        let api_role = if role == "system" {
            "developer"
        } else {
            role.as_str()
        };
        let part_type = if role == "assistant" {
            "output_text"
        } else {
            "input_text"
        };
        let mut parts: Vec<Value> = Vec::new();
        match content {
            Some(Value::String(text)) if !text.is_empty() => {
                parts.push(json!({"type": part_type, "text": text}));
            }
            Some(Value::Array(blocks)) => {
                for block in blocks {
                    let Value::Object(mut block_map) = block else {
                        continue;
                    };
                    match block_map.get("type").and_then(Value::as_str) {
                        Some("text") => parts.push(json!({
                            "type": part_type,
                            "text": block_map.shift_remove("text").unwrap_or_else(|| json!("")),
                        })),
                        Some("image_url") if role == "user" && owned_images => {
                            let url = owned_image_url(block_map.get("image_url"))?.to_owned();
                            parts.push(json!({"type":"input_image","image_url":url}));
                        }
                        Some("image_url") if role == "user" => return unsupported("image input"),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
        input.extend(reasoning_items);
        if (!matches!(role.as_str(), "assistant" | "system" | "developer")) || !parts.is_empty() {
            input.push(json!({"type": "message", "role": api_role, "content": parts}));
        }
        input.extend(calls);
    }
    if is_codex {
        // ChatGPT Codex Responses (`chatgpt.com/backend-api/codex/responses`)
        // requires a non-empty `instructions` string, but excludes `instructions`
        // from KV prefix caching while caching `tools + input` (including
        // leading `role: "developer"` messages). Keeping `instructions` fixed
        // and minimal mirrors Codex CLI and preserves full prompt-cache hits
        // on large Layer-1 workspace instructions (`AGENTS.md`, memory rules).
        out.insert(
            "instructions".to_owned(),
            Value::String("You are a helpful coding assistant.".to_owned()),
        );
    }
    out.insert("input".to_owned(), Value::Array(input));
    if let Some(Value::Array(tools)) = body
        .shift_remove("tools")
        .filter(|tools| truthy(Some(tools)))
    {
        let mut converted = Vec::with_capacity(tools.len());
        for tool in tools {
            let Value::Object(mut tool_map) = tool else {
                continue;
            };
            if tool_map.get("type").and_then(Value::as_str) != Some("function") {
                converted.push(Value::Object(tool_map));
                continue;
            }
            let mut function = match tool_map.shift_remove("function") {
                Some(Value::Object(f)) => f,
                _ => Msg::new(),
            };
            let name = function
                .shift_remove("name")
                .and_then(|v| match v {
                    Value::String(s) => Some(s),
                    _ => None,
                })
                .unwrap_or_default();
            if name.chars().count() > 64 {
                return unsupported("tool-name aliasing");
            }
            let mut converted_tool = Msg::new();
            converted_tool.insert("type".to_owned(), json!("function"));
            converted_tool.insert("name".to_owned(), Value::String(name));
            if let Some(desc) = function
                .shift_remove("description")
                .filter(|d| truthy(Some(d)))
            {
                converted_tool.insert("description".to_owned(), desc);
            }
            if let Some(parameters) = function.shift_remove("parameters") {
                converted_tool.insert("parameters".to_owned(), parameters);
            }
            converted_tool.insert(
                "strict".to_owned(),
                function
                    .shift_remove("strict")
                    .unwrap_or_else(|| json!(false)),
            );
            converted.push(Value::Object(converted_tool));
        }
        out.insert("tools".to_owned(), Value::Array(converted));
    }
    if persistent == Some(PersistentRoute::OpenAi) {
        // Hosted, not a local tool: add it after local tool projection/preflight.
        let tools = out
            .entry("tools")
            .or_insert_with(|| json!([]))
            .as_array_mut()
            .expect("converted tools");
        tools.retain(|tool| tool["type"] != "clock");
        tools.push(json!({"type":"clock"}));
    }
    Ok(out)
}

// ── Google Gemini (`streamGenerateContent?alt=sse`) ────────────────────────

fn sanitize_gemini_schema(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema" | "$id" | "additionalProperties" | "strict" | "title" | "default"
                ) {
                    continue;
                }
                out.insert(k.clone(), sanitize_gemini_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_gemini_schema).collect()),
        other => other.clone(),
    }
}

fn gemini_text_from_content(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut buf = String::new();
            for part in parts {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    buf.push_str(text);
                }
            }
            buf
        }
        _ => String::new(),
    }
}

fn to_gemini(mut body: Msg, owned_media: bool) -> Result<Msg> {
    let Some(Value::Array(messages)) = body.shift_remove("messages") else {
        return conversion_error("canonical_messages");
    };
    let mut out = Msg::new();
    let mut system_parts: Vec<Value> = Vec::new();
    let mut contents: Vec<Value> = Vec::new();
    let mut call_id_to_name: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();

    for message in messages {
        let Value::Object(mut msg_obj) = message else {
            continue;
        };
        let role = msg_obj
            .shift_remove("role")
            .and_then(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .unwrap_or_default();
        let content_val = msg_obj.shift_remove("content");
        let text = match &content_val {
            Some(Value::String(s)) => s.clone(),
            other => gemini_text_from_content(other.as_ref()),
        };
        match role.as_str() {
            "system" | "developer" => {
                let text = match content_val {
                    Some(Value::String(s)) => s,
                    _ => text,
                };
                if !py_blank(&text) {
                    system_parts.push(json!({"text": text}));
                }
            }
            "user" => {
                let mut parts = Vec::new();
                let mut fallback_text = text;
                if owned_media {
                    if let Some(Value::Array(blocks)) = content_val {
                        for block in blocks {
                            let Value::Object(mut block_obj) = block else {
                                continue;
                            };
                            match block_obj.get("type").and_then(Value::as_str) {
                                Some("text") => {
                                    let text_val =
                                        block_obj.shift_remove("text").unwrap_or(Value::Null);
                                    parts.push(json!({"text": text_val}));
                                }
                                Some("image_url") => {
                                    let (mime, data) =
                                        inline_image_data(block_obj.get("image_url"))?;
                                    parts.push(json!({"inlineData":{"mimeType":mime,"data":data}}));
                                }
                                Some("video_inline") => {
                                    let mime =
                                        block_obj.shift_remove("mimeType").unwrap_or(Value::Null);
                                    let data =
                                        block_obj.shift_remove("data").unwrap_or(Value::Null);
                                    parts.push(json!({"inlineData":{"mimeType":mime,"data":data}}));
                                }
                                _ => {}
                            }
                        }
                    }
                } else if let Some(Value::String(s)) = content_val {
                    fallback_text = s;
                }
                if parts.is_empty() {
                    let text = if fallback_text.is_empty() {
                        "[empty message]".to_owned()
                    } else {
                        fallback_text
                    };
                    parts.push(json!({"text": text}));
                }
                contents.push(json!({
                    "role": "user",
                    "parts": parts,
                }));
            }
            "assistant" => {
                let text = match content_val {
                    Some(Value::String(s)) => s,
                    _ => text,
                };
                let mut parts: Vec<Value> = Vec::new();
                if !py_blank(&text) {
                    parts.push(json!({"text": text}));
                }
                if let Some(Value::Array(calls)) = msg_obj.shift_remove("tool_calls") {
                    for call in calls {
                        let Value::Object(mut call_obj) = call else {
                            continue;
                        };
                        let id = call_obj
                            .shift_remove("id")
                            .and_then(|v| match v {
                                Value::String(s) => Some(s),
                                _ => None,
                            })
                            .unwrap_or_default();
                        let mut function = match call_obj.shift_remove("function") {
                            Some(Value::Object(map)) => map,
                            _ => Map::new(),
                        };
                        let name = function
                            .shift_remove("name")
                            .and_then(|v| match v {
                                Value::String(s) => Some(s),
                                _ => None,
                            })
                            .unwrap_or_default();
                        if !id.is_empty() && !name.is_empty() {
                            call_id_to_name.insert(id.clone(), name.clone());
                        }
                        let args = match function.shift_remove("arguments") {
                            Some(Value::String(raw)) => serde_json::from_str::<Value>(&raw)
                                .ok()
                                .filter(Value::is_object)
                                .unwrap_or_else(|| json!({})),
                            Some(val @ Value::Object(_)) => val,
                            _ => json!({}),
                        };
                        let mut fc = json!({"name": name, "args": args});
                        if !id.is_empty() {
                            fc["id"] = Value::String(id);
                        }
                        if let Some(signature) = call_obj
                            .shift_remove("extra_content")
                            .and_then(|mut extra| {
                                extra.as_object_mut().and_then(|e| e.shift_remove("google"))
                            })
                            .and_then(|mut google| {
                                google
                                    .as_object_mut()
                                    .and_then(|g| g.shift_remove("thought_signature"))
                            })
                        {
                            fc["thoughtSignature"] = signature;
                        }
                        parts.push(json!({"functionCall": fc}));
                    }
                }
                if parts.is_empty() {
                    parts.push(json!({"text": "[empty response]"}));
                }
                contents.push(json!({
                    "role": "model",
                    "parts": parts,
                }));
            }
            "tool" => {
                let text = match content_val {
                    Some(Value::String(s)) => s,
                    _ => text,
                };
                let call_id = msg_obj
                    .shift_remove("tool_call_id")
                    .and_then(|v| match v {
                        Value::String(s) => Some(s),
                        _ => None,
                    })
                    .unwrap_or_default();
                let name = call_id_to_name
                    .get(&call_id)
                    .cloned()
                    .or_else(|| {
                        msg_obj.shift_remove("name").and_then(|v| match v {
                            Value::String(s) => Some(s),
                            _ => None,
                        })
                    })
                    .unwrap_or_else(|| "tool".to_owned());
                let mut fr = json!({
                    "name": name,
                    "response": {"output": text},
                });
                if !call_id.is_empty() {
                    fr["id"] = Value::String(call_id);
                }
                let part = json!({"functionResponse": fr});
                let merged_into_last = contents.last_mut().is_some_and(|last| {
                    last.get("role").and_then(Value::as_str) == Some("user")
                        && last
                            .get("parts")
                            .and_then(Value::as_array)
                            .is_some_and(|p| {
                                p.first()
                                    .is_some_and(|x| x.get("functionResponse").is_some())
                            })
                });
                if merged_into_last {
                    if let Some(parts) = contents
                        .last_mut()
                        .and_then(|last| last.get_mut("parts"))
                        .and_then(Value::as_array_mut)
                    {
                        parts.push(part);
                    }
                } else {
                    contents.push(json!({
                        "role": "user",
                        "parts": [part],
                    }));
                }
            }
            _ => {}
        }
    }

    let cached_content_name = body
        .get("_gemini_cached_content")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned);
    let cached_prefix_contents = body
        .get("_gemini_cached_prefix_contents")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let apply_cached = cached_content_name
        .as_ref()
        .is_some_and(|_| cached_prefix_contents < contents.len());

    if let Some(cache_name) = cached_content_name.filter(|_| apply_cached) {
        if cached_prefix_contents > 0 {
            contents.drain(..cached_prefix_contents);
        }
        out.insert("cachedContent".to_owned(), json!(cache_name));
        out.insert("contents".to_owned(), Value::Array(contents));
    } else {
        if !system_parts.is_empty() {
            out.insert(
                "systemInstruction".to_owned(),
                json!({"parts": system_parts}),
            );
        }
        out.insert("contents".to_owned(), Value::Array(contents));

        if let Some(Value::Array(tools)) = body.get("tools").filter(|t| truthy(Some(t))) {
            let mut decls = Vec::new();
            for tool in tools {
                let Some(function) = tool.get("function").filter(|f| truthy(Some(f))) else {
                    continue;
                };
                let name = function.get("name").and_then(Value::as_str).unwrap_or("");
                if name.is_empty() {
                    continue;
                }
                let mut decl = Map::new();
                decl.insert("name".to_owned(), json!(name));
                if let Some(desc) = function.get("description").and_then(Value::as_str) {
                    decl.insert("description".to_owned(), json!(desc));
                }
                if let Some(params) = function.get("parameters") {
                    decl.insert("parameters".to_owned(), sanitize_gemini_schema(params));
                }
                decls.push(Value::Object(decl));
            }
            if !decls.is_empty() {
                out.insert("tools".to_owned(), json!([{"functionDeclarations": decls}]));
            }
        }
    }

    let mut gen_cfg = Map::new();
    if let Some(max_tok) = body.get("max_tokens") {
        gen_cfg.insert("maxOutputTokens".to_owned(), max_tok.clone());
    }
    if let Some(temp) = body.get("temperature") {
        gen_cfg.insert("temperature".to_owned(), temp.clone());
    }
    if let Some(top_p) = body.get("top_p") {
        gen_cfg.insert("topP".to_owned(), top_p.clone());
    }
    if let Some(top_k) = body.get("top_k") {
        gen_cfg.insert("topK".to_owned(), top_k.clone());
    }
    if let Some(stop) = body.get("stop_sequences").or_else(|| body.get("stop")) {
        gen_cfg.insert("stopSequences".to_owned(), stop.clone());
    }
    if let Some(effort) = body
        .get("reasoning_effort")
        .or_else(|| body.get("effort"))
        .and_then(Value::as_str)
    {
        let model = body.get("model").and_then(Value::as_str).unwrap_or("");
        let normalized_model = model
            .strip_prefix("models/")
            .unwrap_or(model)
            .to_ascii_lowercase();
        let uses_thinking_level = normalized_model.starts_with("gemini-3")
            || normalized_model.starts_with("gemini-4")
            || normalized_model.starts_with("gemini-helium");
        if uses_thinking_level {
            let level = match effort.to_ascii_lowercase().as_str() {
                "none" | "off" => Some("minimal"),
                "minimal" => Some("minimal"),
                "low" => Some("low"),
                "medium" => Some("medium"),
                "high" => Some("high"),
                "xhigh" | "max" | "ultra" => Some("xhigh"),
                _ => None,
            };
            if let Some(level) = level {
                gen_cfg.insert(
                    "thinkingConfig".to_owned(),
                    json!({"includeThoughts": true, "thinkingLevel": level}),
                );
            }
        } else {
            let budget = match effort.to_ascii_lowercase().as_str() {
                "none" | "off" => Some(0),
                "minimal" | "low" => Some(1024),
                "medium" => Some(8192),
                "high" | "xhigh" | "max" => Some(24576),
                _ => None,
            };
            if let Some(budget) = budget {
                gen_cfg.insert(
                    "thinkingConfig".to_owned(),
                    json!({"includeThoughts": budget > 0, "thinkingBudget": budget}),
                );
            }
        }
    } else if let Some(Value::Object(thinking)) = body.get("thinking") {
        if thinking.get("type").and_then(Value::as_str) == Some("enabled") {
            let budget = thinking
                .get("budget_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(8192);
            gen_cfg.insert(
                "thinkingConfig".to_owned(),
                json!({"includeThoughts": true, "thinkingBudget": budget}),
            );
        }
    }
    if !gen_cfg.is_empty() {
        out.insert("generationConfig".to_owned(), Value::Object(gen_cfg));
    }
    Ok(out)
}

fn gemini_stream_url(base: &str, model: &str) -> String {
    let trimmed = base.trim_end_matches('/');
    if trimmed.contains(":streamGenerateContent") {
        if trimmed.contains("alt=sse") {
            trimmed.to_owned()
        } else if trimmed.contains('?') {
            format!("{trimmed}&alt=sse")
        } else {
            format!("{trimmed}?alt=sse")
        }
    } else {
        let model_path = model.strip_prefix("models/").unwrap_or(model);
        if trimmed.ends_with("/v1beta") || trimmed.ends_with("/v1") || trimmed.ends_with("/v1alpha")
        {
            format!("{trimmed}/models/{model_path}:streamGenerateContent?alt=sse")
        } else {
            format!("{trimmed}/v1beta/models/{model_path}:streamGenerateContent?alt=sse")
        }
    }
}

/// Official Gemini REST `cachedContents` creation endpoint corresponding to `base`.
pub fn gemini_cached_contents_url(base: &str) -> String {
    let no_query = base.split('?').next().unwrap_or(base).trim_end_matches('/');
    let root = match no_query.find("/models/") {
        Some(idx) => &no_query[..idx],
        None => no_query,
    };
    if root.ends_with("/v1beta") || root.ends_with("/v1") || root.ends_with("/v1alpha") {
        format!("{root}/cachedContents")
    } else {
        format!("{root}/v1beta/cachedContents")
    }
}

/// Cacheable prefix extracted from a finalized Gemini `generateContent` body
/// for explicit `POST .../v1beta/cachedContents` creation & reuse.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeminiCacheablePrefix {
    /// Exact SHA-256 hex digest over `(model, systemInstruction, tools, archived_prefix)`.
    pub cache_key: String,
    /// Exact compact JSON payload for `POST .../v1beta/cachedContents`.
    pub create_body: Vec<u8>,
    /// Number of leading `contents` entries included in the cached prefix.
    pub prefix_contents_count: usize,
    /// Byte length of the cacheable prefix material (`systemInstruction`, `tools`,
    /// and leading archived `contents`) before wrapping with model metadata.
    pub prefix_bytes: usize,
    /// Already-parsed request root retained so applying `cachedContent` rewrites
    /// the payload in place without parsing the full request body a second time.
    parsed_root: Value,
}

/// Extract a deterministic cacheable prefix from a finalized Gemini
/// `generateContent` JSON payload in a single parse + single serialize pass.
/// Guarantees at least one live tail entry remains in `contents` so the
/// subsequent `generateContent` call is always valid.
pub fn gemini_extract_cacheable_prefix_from_payload(
    model: &str,
    payload: &[u8],
    requested_prefix_contents: usize,
) -> Option<GeminiCacheablePrefix> {
    let root: Value = serde_json::from_slice(payload).ok()?;
    let obj = root.as_object()?;
    if obj.contains_key("cachedContent") {
        return None;
    }
    let contents = obj.get("contents").and_then(Value::as_array)?;
    if contents.is_empty() {
        return None;
    }
    let prefix_contents_count = requested_prefix_contents.min(contents.len().saturating_sub(1));
    let system = obj.get("systemInstruction").cloned();
    let tools = obj.get("tools").cloned();
    if system.is_none() && tools.is_none() && prefix_contents_count == 0 {
        return None;
    }
    let model_resource = if model.starts_with("models/") {
        model.to_owned()
    } else {
        format!("models/{model}")
    };
    let model_overhead = r#"{"model":""}"#.len() + model_resource.len();
    let mut create_obj = Map::new();
    create_obj.insert("model".to_owned(), Value::String(model_resource));
    let mut field_overhead = model_overhead;
    if let Some(sys) = system {
        field_overhead += r#","systemInstruction":"#.len();
        create_obj.insert("systemInstruction".to_owned(), sys);
    }
    if let Some(tools_val) = tools {
        field_overhead += r#","tools":"#.len();
        create_obj.insert("tools".to_owned(), tools_val);
    }
    if prefix_contents_count > 0 {
        field_overhead += r#","contents":"#.len();
        create_obj.insert(
            "contents".to_owned(),
            Value::Array(contents[..prefix_contents_count].to_vec()),
        );
    }
    let create_body = compact(&Value::Object(create_obj));
    let prefix_bytes = create_body.len().saturating_sub(field_overhead);
    let digest = Sha256::digest(&create_body);
    let cache_key = hex::encode(digest);
    Some(GeminiCacheablePrefix {
        cache_key,
        create_body,
        prefix_contents_count,
        prefix_bytes,
        parsed_root: root,
    })
}

/// Rewrite the already-parsed Gemini request retained inside
/// [`GeminiCacheablePrefix`] to reference an active `cachedContent` resource,
/// avoiding a second full-payload JSON parse.
pub fn gemini_apply_cached_content_from_prefix(
    mut prefix: GeminiCacheablePrefix,
    cache_name: &str,
) -> Option<Vec<u8>> {
    if cache_name.trim().is_empty() {
        return None;
    }
    let obj = prefix.parsed_root.as_object_mut()?;
    let contents = obj.get_mut("contents")?.as_array_mut()?;
    if prefix.prefix_contents_count >= contents.len() {
        return None;
    }
    if prefix.prefix_contents_count > 0 {
        contents.drain(..prefix.prefix_contents_count);
    }
    obj.remove("systemInstruction");
    obj.remove("tools");
    obj.insert(
        "cachedContent".to_owned(),
        Value::String(cache_name.to_owned()),
    );
    Some(compact(&prefix.parsed_root))
}

/// Rewrite a finalized Gemini `generateContent` JSON payload to reference an
/// active `cachedContent` resource, omitting `systemInstruction`, `tools`, and
/// the first `prefix_contents_count` entries of `contents`.
pub fn gemini_apply_cached_content_to_payload(
    payload: &[u8],
    cache_name: &str,
    prefix_contents_count: usize,
) -> Option<Vec<u8>> {
    if cache_name.trim().is_empty() {
        return None;
    }
    let mut root: Value = serde_json::from_slice(payload).ok()?;
    let obj = root.as_object_mut()?;
    let contents = obj.get_mut("contents")?.as_array_mut()?;
    if prefix_contents_count >= contents.len() {
        return None;
    }
    if prefix_contents_count > 0 {
        contents.drain(..prefix_contents_count);
    }
    obj.remove("systemInstruction");
    obj.remove("tools");
    obj.insert(
        "cachedContent".to_owned(),
        Value::String(cache_name.to_owned()),
    );
    Some(compact(&root))
}

// ── prepare + seal ─────────────────────────────────────────────────────────

fn sent_tool_names(payload: &Msg) -> Vec<String> {
    match payload.get("tools") {
        Some(Value::Array(tools)) => {
            let mut names: Vec<String> = tools
                .iter()
                .filter_map(tool_name)
                .map(str::to_owned)
                .collect();
            if names.is_empty() {
                for group in tools {
                    if let Some(decls) = group.get("functionDeclarations").and_then(Value::as_array)
                    {
                        for decl in decls {
                            if let Some(n) = decl.get("name").and_then(Value::as_str) {
                                if !n.is_empty() {
                                    names.push(n.to_owned());
                                }
                            }
                        }
                    }
                }
            }
            names
        }
        _ => Vec::new(),
    }
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::Responses => "responses",
            Self::Gemini => "gemini",
        }
    }
}

/// `prepare_request` for an api-key route without OAuth: the final tool
/// projection (tool-name budget, preflight), cache breakpoints, protocol
/// translation, declared gateway shape and headers, then sealing.
pub fn prepare(body: Msg, protocol: Protocol, route: &RouteSpec<'_>) -> Result<SealedRequest> {
    prepare_scoped_with_hook(body, protocol, route, false, |_| {})
}

/// Prepare and seal a wire request, applying `finalize_payload` to the owned
/// wire object in place right before the single JSON serialization pass (avoiding
/// post-seal deserialize + re-serialize round trips).
pub(crate) fn prepare_with_payload_hook(
    body: Msg,
    protocol: Protocol,
    route: &RouteSpec<'_>,
    owned_media: bool,
    finalize_payload: impl FnOnce(&mut Value),
) -> Result<SealedRequest> {
    prepare_scoped_with_hook(body, protocol, route, owned_media, finalize_payload)
}

fn prepare_scoped_with_hook(
    mut body: Msg,
    protocol: Protocol,
    route: &RouteSpec<'_>,
    owned_media: bool,
    finalize_payload: impl FnOnce(&mut Value),
) -> Result<SealedRequest> {
    crate::route::check_profile(route.inference_profile)?;
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let persistent = if body.shift_remove("_responses_persistent") == Some(Value::Bool(true)) {
        let Some(binding) = route
            .inference_profile
            .and_then(|profile| persistent_route(profile, protocol.name(), route.base_url, &model))
        else {
            return conversion_error("unsupported_persistent_reasoning");
        };
        Some(binding)
    } else {
        None
    };
    crate::tool_wire::project_tool_wire(&mut body, protocol.name(), route)?;
    let contract = crate::call_ids::contract(protocol.name(), &model);
    if let Some(Value::Array(messages)) = body.get_mut("messages") {
        crate::call_ids::respell(messages, &contract);
    }
    if let Some(Value::Array(tools)) = body.get("tools") {
        let tools = if body.get("_wire_tool_rows").is_some() {
            preflight_tools_preserving_order(tools, &model)?
        } else {
            preflight_tools(tools, &model)?
        };
        if tools.is_empty() {
            body.shift_remove("tools");
            body.shift_remove("tool_choice");
        } else {
            body.insert("tools".to_owned(), Value::Array(tools));
        }
    }
    add_cache_breakpoints(&mut body, route, protocol.name());
    let mut extra: Vec<(String, String)> = Vec::new();
    if protocol == Protocol::Anthropic && is_claude(&model) && route.extended_cache_ttl {
        extra.push((
            "anthropic-beta".to_owned(),
            "extended-cache-ttl-2025-04-11".to_owned(),
        ));
    }
    let api_key = route.api_key;
    let base = route.base_url.trim_end_matches('/');
    let (mut payload, url, mut headers) = match protocol {
        Protocol::OpenAi => {
            let mut headers = vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Authorization".to_owned(), format!("Bearer {api_key}")),
            ];
            headers.extend(extra);
            let url = tofu_core_utils::provider_endpoint::openai_chat(route.base_url);
            (to_chat(body, route)?, url, headers)
        }
        Protocol::Anthropic => {
            let url = if base.ends_with("/messages") {
                base.to_owned()
            } else if base.ends_with("/v1") {
                format!("{base}/messages")
            } else {
                format!("{base}/v1/messages")
            };
            let mut payload = to_anthropic(body, owned_media)?;
            apply_gateway_anthropic_shape(&mut payload, route);
            let mut headers = vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("anthropic-version".to_owned(), "2023-06-01".to_owned()),
            ];
            if !api_key.is_empty() {
                headers.push(("x-api-key".to_owned(), api_key.to_owned()));
                headers.push(("Authorization".to_owned(), format!("Bearer {api_key}")));
            }
            headers.extend(extra);
            if let Some(Value::String(header)) = gateway_trait(
                route.gateway_profiles,
                "working_directory_header",
                route.base_url,
            ) {
                let dir = if route.working_dir.is_empty() {
                    "/"
                } else {
                    route.working_dir
                };
                headers.push((header.clone(), dir.to_owned()));
            }
            (payload, url, headers)
        }
        Protocol::Responses => {
            let mut headers = vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("Authorization".to_owned(), format!("Bearer {api_key}")),
            ];
            if is_codex_responses_route(route) && !model.trim().is_empty() {
                headers.push((
                    "x-codex-routing-hint".to_owned(),
                    format!("model={}", model.trim()),
                ));
            }
            headers.extend(extra);
            (
                to_responses(body, route, owned_media, persistent)?,
                tofu_core_utils::provider_endpoint::openai_responses(base),
                headers,
            )
        }
        Protocol::Gemini => {
            let url = gemini_stream_url(base, &model);
            let mut headers = vec![("Content-Type".to_owned(), "application/json".to_owned())];
            if !api_key.is_empty() {
                headers.push(("x-goog-api-key".to_owned(), api_key.to_owned()));
            }
            headers.extend(extra);
            (to_gemini(body, owned_media)?, url, headers)
        }
    };
    merge_affinity_headers(
        &mut headers,
        route.inference_profile,
        protocol.name(),
        route.lineage,
    );
    payload.retain(|name, _| !name.starts_with('_'));
    let tool_names = sent_tool_names(&payload);
    let mut root = Value::Object(payload);
    finalize_payload(&mut root);
    Ok(SealedRequest {
        url,
        headers,
        payload: compact(&root),
        tool_names,
    })
}

/// One `byte-identity` request: `{protocol, model, max_tokens, temperature,
/// tools, messages, base_url, api_key}` plus the optional route facts
/// `inference_profile`, `gateway_profiles`, `extended_cache_ttl`, `lineage`
/// and `working_dir`. `body_extra` (an object) is merged into the canonical
/// body after `build_body`, the way Python callers attach private fields
/// (`_conv_id`, `_executable_tool_catalog`, ...).
pub fn prepare_request_json(request: &Value) -> Result<SealedRequest> {
    // OAuth changes provider headers and payload shaping; it is not a route
    // fact this prototype can safely discard.
    if truthy(request.get("oauth")) {
        return unsupported("OAuth request shaping");
    }
    let protocol = Protocol::parse(request["protocol"].as_str().unwrap_or(""))
        .ok_or_else(|| Unsupported("unknown protocol".to_owned()))?;
    let messages = request["messages"].as_array().cloned().unwrap_or_default();
    let tools = request["tools"].as_array().cloned();
    let profile = request.get("inference_profile").filter(|p| !p.is_null());
    let profiles = request["gateway_profiles"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let body = crate::canonical::build_body(
        &messages,
        &crate::canonical::BodySpec {
            model: request["model"].as_str().unwrap_or(""),
            max_tokens: request["max_tokens"].as_u64().unwrap_or(4096),
            temperature: request["temperature"].as_f64(),
            tools: tools.as_deref(),
            inference_profile: profile,
            reasoning: request.get("reasoning").filter(|r| !r.is_null()),
        },
    )?;
    let mut body = body;
    if let Some(Value::Object(extra)) = request.get("body_extra") {
        for (key, value) in extra {
            body.insert(key.clone(), value.clone());
        }
    }
    let route = RouteSpec {
        base_url: request["base_url"].as_str().unwrap_or(""),
        api_key: request["api_key"].as_str().unwrap_or(""),
        gateway_profiles: &profiles,
        inference_profile: profile,
        extended_cache_ttl: request["extended_cache_ttl"].as_bool().unwrap_or(false),
        lineage: request["lineage"].as_str().unwrap_or(""),
        working_dir: request["working_dir"].as_str().unwrap_or("/"),
    };
    prepare(body, protocol, &route)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_canonical_messages_return_typed_error_not_panic() {
        for protocol in ["anthropic", "responses", "gemini"] {
            let request = json!({
                "model": "gpt-5",
                "protocol": protocol,
                "base_url": "https://api.example.test/v1/",
                "messages": [{"role": "user", "content": "hi"}],
                "body_extra": {"messages": "not-an-array"},
            });
            let error =
                prepare_request_json(&request).expect_err("malformed messages must be rejected");
            let rendered = format!("{error}: {error:?}");
            assert!(
                rendered.contains("protocol_conversion:canonical_messages"),
                "{protocol} returned {rendered}"
            );
        }
    }

    #[test]
    fn persistent_is_scoped_to_declared_responses_routes_and_never_a_fixed_effort() {
        let mut request = json!({
            "model":"gpt-6.3-astra", "protocol":"responses", "base_url":"https://api.openai.com/v1/",
            "messages":[{"role":"user", "content":"test"}],
            "reasoning":{"thinking_depth":"persistent"},
            "inference_profile":{
                "features":{"responses_persistent_reasoning":"supported"},
                "reasoning":{"support":"supported","wire_format":"reasoning_effort","can_disable":false,
                             "supported_efforts":["medium","max"],"default_effort":"medium"}
            }
        });
        let payload = |r: &Value| -> Value {
            serde_json::from_slice(&prepare_request_json(r).unwrap().payload).unwrap()
        };
        let api = payload(&request);
        assert_eq!(
            api["reasoning"],
            json!({"experimental":{"persistent":{"deadline":"24h"}}})
        );
        assert_eq!(api["tools"], json!([{"type":"clock"}]));
        assert_eq!(api["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(api["store"], false);
        for conflict in [
            json!({"effort":"high"}),
            json!({"thinking_enabled":false}),
            json!({"extra":{"reasoning_effort":"high"}}),
        ] {
            let mut invalid = request.clone();
            invalid["reasoning"]
                .as_object_mut()
                .unwrap()
                .extend(conflict.as_object().unwrap().clone());
            assert!(prepare_request_json(&invalid).is_err());
        }
        assert!(api.get("reasoning_effort").is_none());
        request["reasoning"]["thinking_depth"] = json!("max");
        let max = payload(&request);
        assert_eq!(max["reasoning"], json!({"effort":"max"}));
        assert!(max.get("tools").is_none());
        request["reasoning"]["thinking_depth"] = json!("persistent");
        request["base_url"] = json!("https://chatgpt.com/backend-api/codex");
        let codex = payload(&request);
        assert_eq!(codex["reasoning"]["effort"], "disabled");
        assert!(codex["reasoning"].get("experimental").is_none());
        assert!(codex.get("tools").is_none());
        for (field, value) in [
            ("base_url", "https://other.test/v1"),
            ("protocol", "openai"),
            ("model", "gpt-5"),
        ] {
            let mut invalid = request.clone();
            invalid[field] = json!(value);
            assert!(prepare_request_json(&invalid).is_err(), "{field}");
        }
        request["inference_profile"]["features"] = json!({});
        assert!(prepare_request_json(&request).is_err());
    }

    #[test]
    fn decoded_result_schema_moves_into_the_description() {
        let tools = vec![
            json!({"type": "function", "decoded_result_schema": {"b": 1, "a": "\u{e9}"},
                                "function": {"name": "t", "description": "d", "parameters": {"type": "object"}}}),
        ];
        let out = preflight_tools(&tools, "m").unwrap();
        assert_eq!(out[0].get("decoded_result_schema"), None);
        assert_eq!(
            out[0]["function"]["description"],
            "d\nSuccessful decoded JSON value (producer declaration; coverage/freshness unknown): {\"a\":\"\\u00e9\",\"b\":1}"
        );
    }

    #[test]
    fn tool_results_batch_into_one_anthropic_user_turn() {
        let body: Msg = serde_json::from_value(json!({
            "model": "m", "max_tokens": 5, "stream": true,
            "messages": [
                {"role": "system", "content": "s"},
                {"role": "user", "content": "u"},
                {"role": "assistant", "content": "a", "tool_calls": [
                    {"id": "x", "type": "function", "function": {"name": "t", "arguments": "{\"k\": 1}"}},
                    {"id": "y", "type": "function", "function": {"name": "t", "arguments": "{}"}}]},
                {"role": "tool", "tool_call_id": "x", "content": "1"},
                {"role": "tool", "tool_call_id": "y", "content": "2"}]})).unwrap();
        let sealed = prepare(
            body,
            Protocol::Anthropic,
            &RouteSpec::plain("http://h/v1", "k"),
        )
        .unwrap();
        let wire: Value = serde_json::from_slice(&sealed.payload).unwrap();
        assert_eq!(sealed.url, "http://h/v1/messages");
        assert_eq!(wire["system"], "s");
        assert_eq!(wire["messages"].as_array().unwrap().len(), 3);
        assert_eq!(wire["messages"][2]["content"].as_array().unwrap().len(), 2);
        assert_eq!(wire["messages"][1]["content"][1]["input"], json!({"k": 1}));
    }

    #[test]
    fn codex_responses_extracts_instructions_omits_max_output_tokens_and_sets_routing_hint() {
        let body: Msg = serde_json::from_value(json!({
            "model": "gpt-5.5",
            "max_tokens": 2048,
            "temperature": 0.2,
            "stream": true,
            "messages": [
                {"role": "system", "content": "Follow repo rules"},
                {"role": "user", "content": "hi"}
            ]
        }))
        .unwrap();
        let sealed = prepare(
            body,
            Protocol::Responses,
            &RouteSpec::plain("https://chatgpt.com/backend-api/codex", "tok"),
        )
        .unwrap();
        let wire: Value = serde_json::from_slice(&sealed.payload).unwrap();
        assert_eq!(
            sealed.url,
            "https://chatgpt.com/backend-api/codex/responses"
        );
        assert_eq!(wire["instructions"], "You are a helpful coding assistant.");
        assert_eq!(wire["store"], false);
        assert_eq!(wire["stream"], true);
        assert!(wire.get("max_output_tokens").is_none());
        assert!(wire.get("temperature").is_none());
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input.len(), 2);
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[0]["content"][0]["type"], "input_text");
        assert_eq!(input[0]["content"][0]["text"], "Follow repo rules");
        assert_eq!(input[1]["role"], "user");
        assert!(sealed
            .headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("x-codex-routing-hint") && v == "model=gpt-5.5"));
        assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
    }

    #[test]
    fn codex_responses_replays_encrypted_reasoning_and_optional_controls() {
        let body: Msg = serde_json::from_value(json!({
            "model": "gpt-6.2-sol",
            "reasoning_effort": "high",
            "stream": true,
            "_prompt_cache_key": "tofu:stable-cache-key",
            "_responses_text_verbosity": "medium",
            "_service_tier": "priority",
            "messages": [
                {"role": "system", "content": "Be exact"},
                {"role": "user", "content": "check file"},
                {
                    "role": "assistant",
                    "content": "",
                    "_responses_reasoning_items": [
                        {
                            "type": "reasoning",
                            "id": "rs_123",
                            "summary": [{"type": "summary_text", "text": "inspecting file"}],
                            "encrypted_content": "gAAAAA_encrypted_blob"
                        }
                    ],
                    "tool_calls": [
                        {"id": "call_1", "type": "function", "function": {"name": "read_file", "arguments": "{\"path\":\"a.rs\"}"}}
                    ]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
            ]
        }))
        .unwrap();
        let sealed = prepare(
            body,
            Protocol::Responses,
            &RouteSpec::plain("https://chatgpt.com/backend-api/codex", "tok"),
        )
        .unwrap();
        let wire: Value = serde_json::from_slice(&sealed.payload).unwrap();
        assert_eq!(wire["store"], false);
        assert_eq!(wire["stream"], true);
        assert_eq!(wire["parallel_tool_calls"], true);
        assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
        assert_eq!(wire["reasoning"]["effort"], "high");
        assert_eq!(wire["reasoning"]["summary"], "auto");
        assert_eq!(wire["prompt_cache_key"], "tofu:stable-cache-key");
        assert_eq!(wire["text"]["verbosity"], "medium");
        assert_eq!(wire["service_tier"], "priority");
        let input = wire["input"].as_array().unwrap();
        assert_eq!(wire["instructions"], "You are a helpful coding assistant.");
        assert_eq!(input[0]["role"], "developer");
        assert_eq!(input[1]["role"], "user");
        assert_eq!(input[2]["type"], "reasoning");
        assert_eq!(input[2]["id"], "rs_123");
        assert_eq!(input[2]["encrypted_content"], "gAAAAA_encrypted_blob");
        assert_eq!(input[3]["type"], "function_call");
        assert_eq!(input[3]["call_id"], "call_1");
        assert_eq!(input[4]["type"], "function_call_output");
    }

    #[test]
    fn extended_cache_ttl_beta_header_is_strictly_anthropic_protocol_only() {
        let make_body = || -> Msg {
            serde_json::from_value(json!({
                "model": "claude-sonnet-4",
                "max_tokens": 128,
                "stream": true,
                "messages": [{"role": "user", "content": "hi"}],
                "tools": [{"type": "function", "function": {"name": "ping", "parameters": {"type": "object"}}}]
            }))
            .unwrap()
        };
        let mut route = RouteSpec::plain("https://api.example.com/v1", "sk-test");
        route.extended_cache_ttl = true;

        let anthropic = prepare(make_body(), Protocol::Anthropic, &route).unwrap();
        assert!(anthropic
            .headers
            .iter()
            .any(|(k, v)| k == "anthropic-beta" && v == "extended-cache-ttl-2025-04-11"));
        let anthropic_wire: Value = serde_json::from_slice(&anthropic.payload).unwrap();
        assert!(anthropic_wire["tools"][0].get("cache_control").is_some());

        let openai = prepare(make_body(), Protocol::OpenAi, &route).unwrap();
        assert!(
            !openai.headers.iter().any(|(k, _)| k == "anthropic-beta"),
            "OpenAI wire must never send anthropic-beta header"
        );
        let openai_wire: Value = serde_json::from_slice(&openai.payload).unwrap();
        assert!(
            openai_wire["tools"][0]["function"]
                .get("cache_control")
                .is_none(),
            "OpenAI wire must never stamp cache_control on tools[].function"
        );
    }

    #[test]
    fn responses_emits_compact_json_empty_null_output_and_declared_retention() {
        let profile = json!({
            "responses": {"prompt_cache_retention": "24h"}
        });
        let mut route = RouteSpec::plain("https://api.openai.com/v1", "sk-test");
        route.inference_profile = Some(&profile);
        let body: Msg = serde_json::from_value(json!({
            "model": "gpt-5.4",
            "max_tokens": 256,
            "stream": true,
            "messages": [
                {"role": "user", "content": "check"},
                {"role": "assistant", "tool_calls": [
                    {"id": "c1", "type": "function", "function": {"name": "lookup", "arguments": {"b": 2, "a": 1}}}
                ]},
                {"role": "tool", "tool_call_id": "c1", "content": null},
                {"role": "assistant", "tool_calls": [
                    {"id": "c2", "type": "function", "function": {"name": "lookup", "arguments": {"x": "y"}}}
                ]},
                {"role": "tool", "tool_call_id": "c2", "content": [{"type": "text", "text": "ok"}]}
            ]
        }))
        .unwrap();
        let sealed = prepare(body, Protocol::Responses, &route).unwrap();
        let wire: Value = serde_json::from_slice(&sealed.payload).unwrap();
        assert_eq!(wire["prompt_cache_retention"], "24h");
        let items = wire["input"].as_array().unwrap();
        assert_eq!(items[1]["type"], "function_call");
        assert_eq!(items[1]["arguments"], "{\"b\":2,\"a\":1}");
        assert_eq!(items[2]["type"], "function_call_output");
        assert_eq!(items[2]["output"], "");
        assert_eq!(items[4]["type"], "function_call_output");
        assert_eq!(items[4]["output"], "[{\"type\":\"text\",\"text\":\"ok\"}]");
    }

    #[test]
    fn chat_sanitizes_response_format_defs_and_refs() {
        let route = RouteSpec::plain("https://api.example.com/v1", "sk-test");
        let body: Msg = serde_json::from_value(json!({
            "model": "gpt-4o",
            "messages": [{"role": "user", "content": "emit json"}],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "Result",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "$defs": {
                            "Tag": {"type": "string"}
                        },
                        "properties": {
                            "tag": {"$ref": "#/$defs/Tag"}
                        },
                        "required": ["tag"],
                        "additionalProperties": false
                    }
                }
            }
        }))
        .unwrap();
        let sealed = prepare(body, Protocol::OpenAi, &route).unwrap();
        let wire: Value = serde_json::from_slice(&sealed.payload).unwrap();
        let out_schema = &wire["response_format"]["json_schema"]["schema"];
        assert!(out_schema.get("$defs").is_none());
        assert!(!crate::schema::has_schema_defs_or_refs(out_schema));
        assert_eq!(out_schema["properties"]["tag"]["type"], "string");
    }

    #[test]
    fn protocol_parse_accepts_every_supported_native_wire_protocol() {
        for &proto in tofu_model_routing::health::SUPPORTED_NATIVE_WIRE_PROTOCOLS {
            assert!(
                Protocol::parse(proto).is_some(),
                "Protocol::parse rejected {proto}"
            );
        }
        for &proto in tofu_model_routing::health::GEMINI_WIRE_PROTOCOLS {
            assert_eq!(Protocol::parse(proto), Some(Protocol::Gemini), "{proto}");
        }
        assert_eq!(Protocol::parse("local"), Some(Protocol::OpenAi));
        assert_eq!(Protocol::parse("local_serve"), Some(Protocol::OpenAi));
    }

    #[test]
    fn gemini_wire_emits_thinking_level_for_helium_and_gemini4_and_budget_for_gemini25() {
        let route = RouteSpec::plain(
            "https://generativelanguage.googleapis.com/v1beta",
            "AIza-test",
        );
        for (model, effort, expected_level) in [
            ("gemini-helium", "minimal", "minimal"),
            ("gemini-helium", "xhigh", "xhigh"),
            ("models/gemini-4-neon", "xhigh", "xhigh"),
            ("gemini-3.8-flash", "high", "high"),
        ] {
            let body: Msg = serde_json::from_value(json!({
                "model": model,
                "reasoning_effort": effort,
                "messages": [{"role": "user", "content": "hi"}]
            }))
            .unwrap();
            let sealed = prepare(body, Protocol::Gemini, &route).unwrap();
            let wire: Value = serde_json::from_slice(&sealed.payload).unwrap();
            assert_eq!(
                wire["generationConfig"]["thinkingConfig"],
                json!({"includeThoughts": true, "thinkingLevel": expected_level}),
                "model={model} effort={effort}"
            );
        }

        let g25: Msg = serde_json::from_value(json!({
            "model": "gemini-2.5-pro",
            "reasoning_effort": "high",
            "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        let sealed25 = prepare(g25, Protocol::Gemini, &route).unwrap();
        let wire25: Value = serde_json::from_slice(&sealed25.payload).unwrap();
        assert_eq!(
            wire25["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts": true, "thinkingBudget": 24576})
        );
    }

    #[test]
    fn gemini_prefix_apply_from_prefix_matches_reparse_and_exact_byte_count() {
        let system = json!({"parts": [{"text": "You are a helpful coding assistant."}]});
        let tools =
            json!([{"functionDeclarations": [{"name": "read_file", "description": "Read"}]}]);
        let contents = json!([
            {"role": "user", "parts": [{"text": "first prompt"}]},
            {"role": "model", "parts": [{"text": "first reply"}]},
            {"role": "user", "parts": [{"text": "latest question"}]}
        ]);
        let payload = compact(&json!({
            "systemInstruction": system,
            "tools": tools,
            "contents": contents,
            "generationConfig": {"temperature": 0.2}
        }));

        let prefix = gemini_extract_cacheable_prefix_from_payload("gemini-2.5-pro", &payload, 3600)
            .expect("extractable prefix");
        assert_eq!(prefix.prefix_contents_count, 2);
        let expected_prefix_bytes = compact(&system).len()
            + compact(&tools).len()
            + compact(&json!([contents[0], contents[1]])).len();
        assert_eq!(prefix.prefix_bytes, expected_prefix_bytes);

        let via_reparse = gemini_apply_cached_content_to_payload(
            &payload,
            "cachedContents/test-123",
            prefix.prefix_contents_count,
        )
        .expect("reparse rewrite");
        let via_prefix = gemini_apply_cached_content_from_prefix(prefix, "cachedContents/test-123")
            .expect("single-parse prefix rewrite");
        assert_eq!(via_prefix, via_reparse);
    }
}
