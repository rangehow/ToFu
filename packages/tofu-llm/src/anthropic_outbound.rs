//! Pure-Rust outbound OpenAI Chat Completions → Anthropic Messages converters.

use std::collections::{BTreeMap, HashSet};

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Map, Value};

use crate::conversion;
use crate::rpc::RpcError;

pub fn sniff_image_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG") {
        return Some("image/png");
    }
    if head.starts_with(&[0xff, 0xd8]) {
        return Some("image/jpeg");
    }
    if head.starts_with(b"GIF8") {
        return Some("image/gif");
    }
    if head.len() >= 12 && &head[..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

fn decode_b64_prefix(data: &str) -> Option<Vec<u8>> {
    let prefix: String = data
        .chars()
        .take(1364)
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if prefix.is_empty() {
        return None;
    }
    let rem = prefix.len() % 4;
    let padded = if rem == 0 {
        prefix
    } else if rem == 1 {
        return None;
    } else {
        format!("{prefix}{}", "=".repeat(4 - rem))
    };
    BASE64_STANDARD.decode(padded.as_bytes()).ok()
}

pub fn media_type_and_data(url: &str) -> Option<(String, String, Option<String>)> {
    if !url.starts_with("data:") {
        return None;
    }
    let (header, data) = url.split_once(',')?;
    let raw_media = header["data:".len()..].split(';').next().unwrap_or("");
    let mut media_type = if raw_media.is_empty() {
        "image/png".to_owned()
    } else {
        raw_media.to_owned()
    };
    let mut reconciled_from = None;
    if let Some(sample) = decode_b64_prefix(data) {
        if let Some(true_mime) = sniff_image_mime(&sample) {
            if true_mime != media_type {
                reconciled_from = Some(media_type);
                media_type = true_mime.to_owned();
            }
        }
    }
    Some((media_type, data.to_owned(), reconciled_from))
}

pub fn image_block(image_url: &Value) -> (Value, Option<(String, String)>) {
    let url = image_url
        .as_object()
        .and_then(|m| m.get("url"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if let Some((media_type, data, reconciled_from)) = media_type_and_data(url) {
        let warn = reconciled_from.map(|old| (old, media_type.clone()));
        let block = json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data,
            }
        });
        (block, warn)
    } else {
        let block = json!({
            "type": "image",
            "source": {
                "type": "url",
                "url": url,
            }
        });
        (block, None)
    }
}

pub fn block_cache_control(content: &Value) -> Option<Value> {
    let arr = content.as_array()?;
    for block in arr {
        if let Some(obj) = block.as_object() {
            if let Some(cc) = obj.get("cache_control") {
                let truthy = match cc {
                    Value::Null => false,
                    Value::Bool(b) => *b,
                    Value::String(s) => !s.is_empty(),
                    Value::Array(a) => !a.is_empty(),
                    Value::Object(m) => !m.is_empty(),
                    Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
                };
                if truthy {
                    return Some(cc.clone());
                }
            }
        }
    }
    None
}

pub fn strip_cc(blocks: &[Value]) -> Vec<Value> {
    blocks
        .iter()
        .map(|b| {
            if let Some(obj) = b.as_object() {
                if obj.contains_key("cache_control") {
                    let mut out = Map::new();
                    for (k, v) in obj {
                        if k != "cache_control" {
                            out.insert(k.clone(), v.clone());
                        }
                    }
                    return Value::Object(out);
                }
            }
            b.clone()
        })
        .collect()
}

pub fn key_sorted_copy(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let sorted: BTreeMap<&String, &Value> = map.iter().collect();
            let mut out = Map::new();
            for (k, v) in sorted {
                out.insert(k.clone(), key_sorted_copy(v));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(arr.iter().map(key_sorted_copy).collect()),
        other => other.clone(),
    }
}

fn is_blank_text_block(block: &Value) -> bool {
    let Some(obj) = block.as_object() else {
        return false;
    };
    if obj.get("type").and_then(Value::as_str) != Some("text") {
        return false;
    }
    match obj.get("text") {
        None | Some(Value::Null) => true,
        Some(Value::String(s)) => s.trim().is_empty(),
        _ => false,
    }
}

pub fn normalize_text_blocks(blocks: &[Value]) -> Vec<Value> {
    let mut out: Vec<Value> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut previous_plain_text = false;

    let fold_left = |out: &mut Vec<Value>, pending: &mut Vec<String>, prev: bool| {
        if !pending.is_empty() && prev {
            if let Some(Value::Object(last)) = out.last_mut() {
                let cur = last
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let suffix: String = pending.concat();
                last.insert("text".to_owned(), Value::String(format!("{cur}{suffix}")));
            }
        }
        pending.clear();
    };

    for block in blocks {
        let plain = block.as_object().is_some_and(|obj| {
            obj.len() == 2
                && obj.get("type").and_then(Value::as_str) == Some("text")
                && obj.get("text").is_some_and(Value::is_string)
        });
        if !plain {
            fold_left(&mut out, &mut pending, previous_plain_text);
            previous_plain_text = false;
            if !is_blank_text_block(block) {
                out.push(block.clone());
            }
            continue;
        }
        let text = block
            .as_object()
            .and_then(|m| m.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if text.trim().is_empty() {
            if !text.is_empty() {
                pending.push(text.to_owned());
            }
            continue;
        }
        if previous_plain_text {
            fold_left(&mut out, &mut pending, true);
            out.push(block.clone());
        } else if !pending.is_empty() {
            let prefix = pending.concat();
            pending.clear();
            let mut copy = block.as_object().cloned().unwrap_or_default();
            copy.insert("text".to_owned(), Value::String(format!("{prefix}{text}")));
            out.push(Value::Object(copy));
        } else {
            out.push(block.clone());
        }
        previous_plain_text = true;
    }

    fold_left(&mut out, &mut pending, previous_plain_text);
    out
}

fn value_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Number(n) => n.as_f64().is_some_and(|x| x != 0.0),
    }
}

pub fn convert_content_blocks(content: &Value) -> (Vec<Value>, Vec<(String, String)>) {
    let mut warnings = Vec::new();
    if let Some(s) = content.as_str() {
        if !s.trim().is_empty() {
            return (vec![json!({"type": "text", "text": s})], warnings);
        }
        return (Vec::new(), warnings);
    }
    let Some(arr) = content.as_array() else {
        return (Vec::new(), warnings);
    };
    let mut out = Vec::new();
    for block in normalize_text_blocks(arr) {
        let Some(obj) = block.as_object() else {
            continue;
        };
        let btype = obj.get("type").and_then(Value::as_str);
        let cc = obj.get("cache_control").filter(|v| value_is_truthy(v));
        if btype == Some("text") {
            let text = obj.get("text").and_then(Value::as_str).unwrap_or("");
            let mut nb = Map::new();
            nb.insert("type".to_owned(), Value::String("text".to_owned()));
            nb.insert("text".to_owned(), Value::String(text.to_owned()));
            if let Some(cc_val) = cc {
                nb.insert("cache_control".to_owned(), cc_val.clone());
            }
            out.push(Value::Object(nb));
        } else if btype == Some("image_url") {
            let img_val = obj.get("image_url").cloned().unwrap_or_else(|| json!({}));
            let (mut nb, warn) = image_block(&img_val);
            if let Some(w) = warn {
                warnings.push(w);
            }
            if let Some(cc_val) = cc {
                if let Some(m) = nb.as_object_mut() {
                    m.insert("cache_control".to_owned(), cc_val.clone());
                }
            }
            out.push(nb);
        }
    }
    (out, warnings)
}

pub fn converted_tool(tool: &Value) -> Option<Value> {
    let obj = tool.as_object()?;
    let fn_val = obj.get("function")?;
    if !value_is_truthy(fn_val) {
        return None;
    }
    let fn_obj = fn_val.as_object()?;
    let mut at = Map::new();
    at.insert(
        "name".to_owned(),
        fn_obj
            .get("name")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    at.insert(
        "description".to_owned(),
        fn_obj
            .get("description")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    at.insert(
        "input_schema".to_owned(),
        fn_obj
            .get("parameters")
            .cloned()
            .unwrap_or_else(|| json!({"type": "object", "properties": {}})),
    );
    if let Some(strict) = fn_obj.get("strict") {
        at.insert("strict".to_owned(), strict.clone());
    }
    if let Some(cc) = fn_obj.get("cache_control").filter(|v| value_is_truthy(v)) {
        at.insert("cache_control".to_owned(), cc.clone());
    }
    Some(Value::Object(at))
}

fn wire_id_for<'a>(wire_ids: &'a Map<String, Value>, raw: &'a str) -> String {
    wire_ids
        .get(raw)
        .and_then(Value::as_str)
        .unwrap_or(raw)
        .to_owned()
}

pub fn build_assistant_blocks(
    msg: &Value,
    replay_unsigned_reasoning: bool,
    wire_ids: &Map<String, Value>,
    parsed_inputs: Option<&[Value]>,
    skip_appended_arg_parse: bool,
) -> Result<Value, RpcError> {
    let Some(msg_obj) = msg.as_object() else {
        return Ok(json!({
            "blocks": [],
            "omitted_native_count": 0,
            "warnings": [],
            "replayed_call_ids": [],
            "appended_tool_call_indices": [],
        }));
    };
    let tool_calls = msg_obj
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let resolve_input = |tc_idx: usize, args_val: Option<&Value>| -> Result<Value, RpcError> {
        if let Some(pre) = parsed_inputs.and_then(|s| s.get(tc_idx)) {
            if !pre.is_null() {
                return Ok(pre.clone());
            }
        }
        if skip_appended_arg_parse {
            return Ok(Value::Object(Map::new()));
        }
        let default_args = Value::String("{}".to_owned());
        let raw = args_val.unwrap_or(&default_args);
        conversion::object_arguments(raw)
    };

    // Opaque native Anthropic replay state branch
    if let Some(opaque) = msg_obj
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        let canonical_call_ids: HashSet<Value> = tool_calls
            .iter()
            .filter_map(|tc| tc.as_object())
            .map(|tc| tc.get("id").cloned().unwrap_or(Value::Null))
            .collect();
        let total_dict_count = opaque.iter().filter(|b| b.is_object()).count();
        let mut blocks: Vec<Value> = opaque
            .iter()
            .filter(|b| {
                b.as_object().is_some_and(|obj| {
                    obj.get("type").and_then(Value::as_str) != Some("tool_use")
                        || canonical_call_ids.contains(obj.get("id").unwrap_or(&Value::Null))
                })
            })
            .map(key_sorted_copy)
            .collect();
        let omitted_native_count = total_dict_count.saturating_sub(blocks.len());

        let mut replayed_call_ids: HashSet<Value> = HashSet::new();
        let mut replayed_list: Vec<Value> = Vec::new();
        for b in blocks.iter().filter_map(Value::as_object) {
            if matches!(
                b.get("type").and_then(Value::as_str),
                Some("tool_use" | "server_tool_use")
            ) {
                let id_val = b.get("id").cloned().unwrap_or(Value::Null);
                if replayed_call_ids.insert(id_val.clone()) {
                    replayed_list.push(id_val);
                }
            }
        }

        for block in &mut blocks {
            if let Some(obj) = block.as_object_mut() {
                if obj.get("type").and_then(Value::as_str) == Some("tool_use") {
                    if let Some(id_str) = obj.get("id").and_then(Value::as_str) {
                        if let Some(mapped) = wire_ids.get(id_str).and_then(Value::as_str) {
                            obj.insert("id".to_owned(), Value::String(mapped.to_owned()));
                        }
                    }
                }
            }
        }

        let mut appended_tool_call_indices: Vec<usize> = Vec::new();
        for (tc_idx, tc) in tool_calls.iter().enumerate() {
            let Some(tc_obj) = tc.as_object() else {
                continue;
            };
            let tc_id_val = tc_obj.get("id").unwrap_or(&Value::Null);
            if replayed_call_ids.contains(tc_id_val) {
                continue;
            }
            let raw_id = tc_obj.get("id").and_then(Value::as_str).unwrap_or("");
            let fn_obj = tc_obj.get("function").and_then(Value::as_object);
            let name = fn_obj
                .and_then(|f| f.get("name"))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let input = resolve_input(tc_idx, fn_obj.and_then(|f| f.get("arguments")))?;
            appended_tool_call_indices.push(tc_idx);
            blocks.push(json!({
                "type": "tool_use",
                "id": wire_id_for(wire_ids, raw_id),
                "name": name,
                "input": input,
            }));
        }

        if let Some(cc) = msg_obj.get("content").and_then(block_cache_control) {
            if !blocks.is_empty() {
                blocks = strip_cc(&blocks);
                if let Some(Value::Object(last)) = blocks.last_mut() {
                    last.insert("cache_control".to_owned(), cc);
                }
            }
        }
        return Ok(json!({
            "blocks": blocks,
            "omitted_native_count": omitted_native_count,
            "warnings": [],
            "replayed_call_ids": replayed_list,
            "appended_tool_call_indices": appended_tool_call_indices,
        }));
    }

    // Standard assistant message branch
    let mut blocks: Vec<Value> = Vec::new();
    let rc_val = msg_obj.get("reasoning_content");
    if replay_unsigned_reasoning && rc_val.is_some_and(|v| !v.is_null() && !v.is_string()) {
        return Err(RpcError::coded(
            "ProtocolConversionError",
            "native_content_invalid",
            "protocol_conversion:native_content_invalid",
        ));
    }
    let th_sig = msg_obj
        .get("thinking_signature")
        .and_then(Value::as_str)
        .unwrap_or("");
    let rc_truthy = rc_val.is_some_and(value_is_truthy);
    if rc_truthy && (!th_sig.is_empty() || replay_unsigned_reasoning) {
        let Some(th_text) = rc_val.and_then(Value::as_str) else {
            return Err(RpcError::coded(
                "ProtocolConversionError",
                "native_content_invalid",
                "protocol_conversion:native_content_invalid",
            ));
        };
        let mut thinking = Map::new();
        thinking.insert("type".to_owned(), Value::String("thinking".to_owned()));
        thinking.insert("thinking".to_owned(), Value::String(th_text.to_owned()));
        if !th_sig.is_empty() {
            thinking.insert("signature".to_owned(), Value::String(th_sig.to_owned()));
        }
        blocks.push(Value::Object(thinking));
    }

    let content_val = msg_obj
        .get("content")
        .filter(|v| !v.is_null())
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let (content_blocks, warnings) = convert_content_blocks(&content_val);
    blocks.extend(content_blocks);

    let mut appended_tool_call_indices: Vec<usize> = Vec::new();
    for (tc_idx, tc) in tool_calls.iter().enumerate() {
        let tc_obj = tc.as_object();
        let fn_obj = tc_obj
            .and_then(|t| t.get("function"))
            .and_then(Value::as_object);
        let raw_id = tc_obj
            .and_then(|t| t.get("id"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let name = fn_obj
            .and_then(|f| f.get("name"))
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let input = resolve_input(tc_idx, fn_obj.and_then(|f| f.get("arguments")))?;
        appended_tool_call_indices.push(tc_idx);
        blocks.push(json!({
            "type": "tool_use",
            "id": wire_id_for(wire_ids, raw_id),
            "name": name,
            "input": input,
        }));
    }

    if let Some(cc) = msg_obj.get("content").and_then(block_cache_control) {
        if !blocks.is_empty() {
            blocks = strip_cc(&blocks);
            if let Some(Value::Object(last)) = blocks.last_mut() {
                last.insert("cache_control".to_owned(), cc);
            }
        }
    }

    Ok(json!({
        "blocks": blocks,
        "omitted_native_count": 0,
        "warnings": warnings,
        "replayed_call_ids": [],
        "appended_tool_call_indices": appended_tool_call_indices,
    }))
}

pub fn tool_result_block(msg: &Value, wire_id: &str) -> (Value, Vec<(String, String)>) {
    let content = msg.as_object().and_then(|m| m.get("content"));
    let mut warnings = Vec::new();
    let mut tool_content = if let Some(Value::String(s)) = content {
        Value::String(s.clone())
    } else if let Some(c) = content {
        let (converted, w) = convert_content_blocks(c);
        warnings = w;
        if converted.is_empty() {
            Value::String(String::new())
        } else {
            Value::Array(converted)
        }
    } else {
        Value::String(String::new())
    };
    let cc = content.and_then(block_cache_control);
    if cc.is_some() {
        if let Value::Array(arr) = &tool_content {
            tool_content = Value::Array(strip_cc(arr));
        }
    }
    let mut block = Map::new();
    block.insert("type".to_owned(), Value::String("tool_result".to_owned()));
    block.insert("tool_use_id".to_owned(), Value::String(wire_id.to_owned()));
    block.insert("content".to_owned(), tool_content);
    if let Some(cc_val) = cc {
        block.insert("cache_control".to_owned(), cc_val);
    }
    (Value::Object(block), warnings)
}

pub fn build_anthropic_envelope(body: &Value, stops: Option<&Value>) -> Result<Value, RpcError> {
    let obj = body
        .as_object()
        .ok_or_else(|| RpcError::value_error("body must be an object"))?;
    let mut out = Map::new();
    out.insert(
        "model".to_owned(),
        obj.get("model")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new())),
    );
    out.insert(
        "max_tokens".to_owned(),
        obj.get("max_tokens")
            .cloned()
            .unwrap_or_else(|| Value::from(4096)),
    );
    if obj.get("stream").is_some_and(value_is_truthy) {
        out.insert("stream".to_owned(), Value::Bool(true));
    }
    for k in [
        "temperature",
        "top_p",
        "top_k",
        "stop_sequences",
        "thinking",
        "tool_choice",
    ] {
        if let Some(v) = obj.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    if let Some(s) = stops {
        if !s.is_null() {
            out.insert("stop_sequences".to_owned(), s.clone());
        }
    }

    let choice = obj.get("tool_choice");
    if let Some(Value::String(s)) = choice {
        let mapped = if s == "required" { "any" } else { s.as_str() };
        out.insert("tool_choice".to_owned(), json!({"type": mapped}));
    } else if let Some(Value::Object(c)) = choice {
        if c.get("type").and_then(Value::as_str) == Some("function") {
            let name = c
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .cloned()
                .unwrap_or(Value::Null);
            out.insert(
                "tool_choice".to_owned(),
                json!({"type": "tool", "name": name}),
            );
        }
    }

    if let Some(Value::Object(c)) = choice {
        if let Some(dptu) = c.get("disable_parallel_tool_use") {
            let Some(dptu_bool) = dptu.as_bool() else {
                return Err(RpcError::coded(
                    "ProtocolConversionError",
                    "parallel_tool_calls_boolean_required",
                    "protocol_conversion:parallel_tool_calls_boolean_required",
                ));
            };
            if let Some(ptc) = obj.get("parallel_tool_calls") {
                if ptc.as_bool() == Some(dptu_bool) {
                    return Err(RpcError::coded(
                        "ProtocolConversionError",
                        "parallel_tool_calls_conflict",
                        "protocol_conversion:parallel_tool_calls_conflict",
                    ));
                }
            }
        }
    }

    if let Some(ptc) = obj.get("parallel_tool_calls") {
        let mut native_choice = out
            .get("tool_choice")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("type".to_owned(), Value::String("auto".to_owned()));
                m
            });
        native_choice.insert(
            "disable_parallel_tool_use".to_owned(),
            Value::Bool(!value_is_truthy(ptc)),
        );
        out.insert("tool_choice".to_owned(), Value::Object(native_choice));
    }

    let mut output_config = obj
        .get("output_config")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    if let Some(fmt) = obj.get("response_format") {
        let Some(fmt_obj) = fmt.as_object() else {
            return Err(RpcError::coded(
                "ProtocolConversionError",
                "response_format_unrepresentable",
                "protocol_conversion:response_format_unrepresentable",
            ));
        };
        let schema = fmt_obj.get("json_schema").and_then(Value::as_object);
        let extra_fmt_keys = fmt_obj
            .keys()
            .any(|k| !matches!(k.as_str(), "type" | "json_schema"));
        let valid = fmt_obj.get("type").and_then(Value::as_str) == Some("json_schema")
            && !extra_fmt_keys
            && schema.is_some_and(|s| {
                s.get("schema").is_some_and(Value::is_object)
                    && !s
                        .keys()
                        .any(|k| !matches!(k.as_str(), "name" | "schema" | "strict"))
                    && s.get("strict").is_none_or(|v| v.as_bool() == Some(true))
            });
        if !valid {
            return Err(RpcError::coded(
                "ProtocolConversionError",
                "response_format_unrepresentable",
                "protocol_conversion:response_format_unrepresentable",
            ));
        }
        let native_format = json!({
            "type": "json_schema",
            "schema": schema.unwrap()["schema"].clone(),
        });
        if let Some(existing) = output_config.get("format") {
            if *existing != native_format {
                return Err(RpcError::coded(
                    "ProtocolConversionError",
                    "response_format_conflict",
                    "protocol_conversion:response_format_conflict",
                ));
            }
        }
        output_config.insert("format".to_owned(), native_format);
    }

    if let Some(effort) = obj.get("effort") {
        output_config.insert("effort".to_owned(), effort.clone());
    } else if let Some(effort) = obj.get("reasoning_effort") {
        output_config.insert("effort".to_owned(), effort.clone());
    }
    if !output_config.is_empty() {
        out.insert("output_config".to_owned(), Value::Object(output_config));
    }

    Ok(Value::Object(out))
}

/// Resumed conversion report over `source_messages[start..]` for Anthropic
/// (`lib/llm/anthropic_outbound/_to_anthropic.py::_resumed_report`).
pub fn anthropic_out_resumed_report(
    source_messages: &[Value],
    start: usize,
    resumed_omitted: usize,
    resumed_losses: &[(String, usize)],
    replay_unsigned_reasoning: bool,
) -> Result<Value, RpcError> {
    let mut omitted = resumed_omitted;
    let mut losses: Vec<(String, usize)> = resumed_losses.to_vec();
    let mut omitted_by_row: Vec<usize> = Vec::new();
    let mut losses_by_row: Vec<Vec<(String, usize)>> = Vec::new();
    let empty_types: HashSet<String> = HashSet::new();

    let limit = conversion::REPORT_COUNT_LIMIT.max(0) as usize;
    for msg in source_messages.iter().skip(start) {
        if let Some(mobj) = msg.as_object() {
            if conversion::reasoning_omitted(mobj, "anthropic", false, replay_unsigned_reasoning) {
                omitted = (omitted + 1).min(limit);
            }
        }
        omitted_by_row.push(omitted);
    }

    for msg in source_messages.iter().skip(start) {
        if let Some(mobj) = msg.as_object() {
            let codes = conversion::message_losses(mobj, "anthropic", false, &empty_types)?;
            for code in codes {
                if let Some((_, count)) = losses.iter_mut().find(|(k, _)| *k == code) {
                    *count = (*count + 1).min(limit);
                } else {
                    losses.push((code, 1));
                }
            }
        }
        losses_by_row.push(losses.clone());
    }

    let mut report = Map::new();
    if omitted > 0 {
        report.insert("optional_reasoning_omitted".to_owned(), json!(omitted));
    }
    for (k, v) in &losses {
        report.insert(k.clone(), json!(*v));
    }

    let losses_by_row_json: Vec<Value> = losses_by_row
        .into_iter()
        .map(|row| Value::Array(row.into_iter().map(|(k, v)| json!([k, v])).collect()))
        .collect();

    Ok(json!({
        "report": Value::Object(report),
        "omitted_by_row": omitted_by_row,
        "losses_by_row": losses_by_row_json,
    }))
}

/// Convert an unsettled slice of canonical OpenAI messages into Anthropic
/// `system_blocks` + `messages` (batching consecutive `tool` rows into a
/// single `user` turn, preserving open-batch continuity, and collecting
/// lineage emissions & warnings).
#[allow(clippy::too_many_arguments)]
pub fn anthropic_out_convert_unsettled_slice(
    messages: &[Value],
    start_index: usize,
    initial_system_len: usize,
    initial_message_len: usize,
    initial_open_batch: Option<&[Value]>,
    replay_unsigned_reasoning: bool,
    wire_ids: &Map<String, Value>,
) -> Result<Value, RpcError> {
    let mut system_blocks: Vec<Value> = Vec::new();
    let mut out_messages: Vec<Value> = Vec::new();
    let mut open_batch: Option<Vec<Value>> = initial_open_batch.map(|b| b.to_vec());
    let mut lineage_emits: Vec<Value> = Vec::new();
    let mut mime_warnings: Vec<(String, String)> = Vec::new();
    let mut omitted_native_counts: Vec<usize> = Vec::new();
    let mut ghost_assistant_count: usize = 0;
    let mut empty_user_count: usize = 0;

    let flush_open_batch = |batch_opt: &mut Option<Vec<Value>>, msgs: &mut Vec<Value>| {
        if let Some(batch) = batch_opt.take() {
            msgs.push(json!({"role": "user", "content": batch}));
        }
    };

    let mut cur_sys_offset = initial_system_len;
    let cur_msg_offset = initial_message_len;

    for (rel_idx, msg) in messages.iter().enumerate() {
        let source_index = start_index + rel_idx;
        let Some(msg_obj) = msg.as_object() else {
            continue;
        };
        let role = msg_obj.get("role").and_then(Value::as_str).unwrap_or("");
        match role {
            "system" | "developer" => {
                let content_val = msg_obj
                    .get("content")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                let (blocks, warns) = convert_content_blocks(&content_val);
                mime_warnings.extend(warns);
                let block_len = blocks.len();
                lineage_emits.push(json!({
                    "source_index": source_index,
                    "region": "system",
                    "part_offset": cur_sys_offset,
                    "blocks": blocks,
                }));
                cur_sys_offset += block_len;
                system_blocks.extend(blocks);
            }
            "tool" => {
                let raw_id = msg_obj
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let wid = wire_id_for(wire_ids, raw_id);
                let (block, warns) = tool_result_block(msg, &wid);
                mime_warnings.extend(warns);
                match &mut open_batch {
                    Some(batch) => batch.push(block),
                    None => open_batch = Some(vec![block]),
                }
            }
            "assistant" => {
                flush_open_batch(&mut open_batch, &mut out_messages);
                let res =
                    build_assistant_blocks(msg, replay_unsigned_reasoning, wire_ids, None, false)?;
                if let Some(omitted) = res.get("omitted_native_count").and_then(Value::as_u64) {
                    if omitted > 0 {
                        omitted_native_counts.push(omitted as usize);
                    }
                }
                if let Some(warns) = res.get("warnings").and_then(Value::as_array) {
                    for w in warns {
                        if let Some(pair) = w.as_array() {
                            if pair.len() == 2 {
                                if let (Some(a), Some(b)) = (pair[0].as_str(), pair[1].as_str()) {
                                    mime_warnings.push((a.to_owned(), b.to_owned()));
                                }
                            }
                        }
                    }
                }
                let mut blocks = res
                    .get("blocks")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                if blocks.is_empty() {
                    ghost_assistant_count += 1;
                    blocks.push(json!({"type": "text", "text": "[empty response]"}));
                }
                let msg_pos = cur_msg_offset + out_messages.len();
                lineage_emits.push(json!({
                    "source_index": source_index,
                    "region": "messages",
                    "message_index": msg_pos,
                    "blocks": blocks,
                }));
                out_messages.push(json!({"role": "assistant", "content": blocks}));
            }
            "user" => {
                flush_open_batch(&mut open_batch, &mut out_messages);
                let content_val = msg_obj
                    .get("content")
                    .filter(|v| !v.is_null())
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                let (mut blocks, warns) = convert_content_blocks(&content_val);
                mime_warnings.extend(warns);
                if blocks.is_empty() {
                    empty_user_count += 1;
                    blocks.push(json!({"type": "text", "text": "[empty message]"}));
                }
                let msg_pos = cur_msg_offset + out_messages.len();
                lineage_emits.push(json!({
                    "source_index": source_index,
                    "region": "messages",
                    "message_index": msg_pos,
                    "blocks": blocks,
                }));
                out_messages.push(json!({"role": "user", "content": blocks}));
            }
            _ => {}
        }
    }
    flush_open_batch(&mut open_batch, &mut out_messages);
    let _ = cur_msg_offset;

    let mime_warnings_json: Vec<Value> = mime_warnings
        .into_iter()
        .map(|(a, b)| json!([a, b]))
        .collect();

    Ok(json!({
        "system_blocks": system_blocks,
        "messages": out_messages,
        "lineage_emits": lineage_emits,
        "mime_warnings": mime_warnings_json,
        "omitted_native_counts": omitted_native_counts,
        "ghost_assistant_count": ghost_assistant_count,
        "empty_user_count": empty_user_count,
    }))
}
