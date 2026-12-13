//! Conversation message projection helpers: image MIME sniffing, reply quote
//! and conversation reference formatting, diagnostic transcript planning and
//! assistant message reconstruction, and base64 snapshot redaction.

use serde_json::{json, Map, Value};

use crate::util::{
    as_int_like, format_commas_usize, is_truthy, opt_val_to_py_str, value_to_py_str,
};

const SOURCE_FIELDS: &[&str] = &[
    "_turnId",
    "_sourceActor",
    "_initiator",
    "_isMeta",
    "_contextComposer",
    "_isVuDirective",
    "_isVirtualUser",
    "_isInboxInject",
    "_containsHumanSteer",
];

const VALID_INITIATORS: &[&str] = &[
    "human",
    "autopilot",
    "proactive",
    "timer",
    "brain",
    "peer",
    "operator",
    "swarm",
    "channel",
];

/// Sniff a supported raster image MIME type from raw file magic bytes.
pub fn sniff_image_mime_from_bytes(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some("image/png");
    }
    if data.len() >= 3 && data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Some("image/jpeg");
    }
    if data.len() >= 6 && (data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a")) {
        return Some("image/gif");
    }
    if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Render the user's quoted excerpts for the model prompt.
pub fn format_reply_quotes(mo: &Map<String, Value>, text: &str) -> String {
    let quotes: Vec<String> = if let Some(arr) = mo.get("replyQuotes").and_then(Value::as_array) {
        if !arr.is_empty() {
            arr.iter().map(value_to_py_str).collect()
        } else if let Some(q) = mo.get("replyQuote").filter(|v| is_truthy(Some(*v))) {
            vec![value_to_py_str(q)]
        } else {
            Vec::new()
        }
    } else if let Some(q) = mo.get("replyQuote").filter(|v| is_truthy(Some(*v))) {
        vec![value_to_py_str(q)]
    } else {
        Vec::new()
    };

    if quotes.is_empty() {
        text.to_owned()
    } else {
        let quotes_block = if quotes.len() == 1 {
            format!("[引用]\n{}\n[/引用]", quotes[0])
        } else {
            quotes
                .iter()
                .enumerate()
                .map(|(i, q)| format!("[引用{}]\n{q}\n[/引用{}]", i + 1, i + 1))
                .collect::<Vec<_>>()
                .join("\n\n")
        };
        format!("{quotes_block}\n\n{text}")
    }
}

/// Render the model-facing wrapper around the selected conversation transcripts.
pub fn format_conversation_references(refs: &[Value], text: &str) -> String {
    if refs.is_empty() {
        return text.to_owned();
    }
    let refs_block = if refs.len() == 1 {
        let cr = &refs[0];
        let title = cr.get("title").map(value_to_py_str).unwrap_or_default();
        let id = cr.get("id").map(value_to_py_str).unwrap_or_default();
        let ref_text = cr.get("text").map(value_to_py_str).unwrap_or_default();
        format!(
            "[REFERENCED_CONVERSATION title=\"{title}\" id=\"{id}\"]\n{ref_text}\n[/REFERENCED_CONVERSATION]"
        )
    } else {
        refs.iter()
            .enumerate()
            .map(|(i, cr)| {
                let title = cr.get("title").map(value_to_py_str).unwrap_or_default();
                let id = cr.get("id").map(value_to_py_str).unwrap_or_default();
                let ref_text = cr.get("text").map(value_to_py_str).unwrap_or_default();
                format!(
                    "[REFERENCED_CONVERSATION #{} title=\"{title}\" id=\"{id}\"]\n{ref_text}\n[/REFERENCED_CONVERSATION]",
                    i + 1
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    };
    format!(
        "The user has attached the following conversation(s) for reference:\n\n{refs_block}\n\n---\n\n{text}"
    )
}

fn same_source_boundary(left: &Value, right: &Value) -> bool {
    let (Some(lo), Some(ro)) = (left.as_object(), right.as_object()) else {
        return false;
    };
    if is_truthy(lo.get("_turnId")) || is_truthy(ro.get("_turnId")) {
        return false;
    }
    SOURCE_FIELDS
        .iter()
        .all(|key| lo.get(*key).unwrap_or(&Value::Null) == ro.get(*key).unwrap_or(&Value::Null))
}

fn same_logical_user_turn(left: &Value, right: &Value) -> bool {
    let (Some(lo), Some(ro)) = (left.as_object(), right.as_object()) else {
        return false;
    };
    let left_id = lo.get("_turnId");
    let right_id = ro.get("_turnId");
    if is_truthy(left_id) || is_truthy(right_id) {
        return matches!(left_id, Some(Value::String(s)) if !s.is_empty()) && left_id == right_id;
    }
    let right_ts = ro.get("timestamp");
    let left_ts = lo.get("timestamp");
    matches!(right_ts, Some(v) if !v.is_null())
        && left_ts == right_ts
        && same_source_boundary(left, right)
}

fn dedup_duplicate_user_messages(src: &[Value]) -> (Vec<Value>, usize) {
    if src.is_empty() {
        return (Vec::new(), 0);
    }
    let mut result: Vec<Value> = Vec::with_capacity(src.len());
    let mut dropped = 0usize;
    for msg in src {
        let is_plain_user = msg.as_object().is_some_and(|o| {
            o.get("role").and_then(Value::as_str) == Some("user")
                && !is_truthy(o.get("_isFlowReview"))
        });
        if is_plain_user {
            if let Some(prev) = result.last() {
                let prev_plain_user = prev.as_object().is_some_and(|o| {
                    o.get("role").and_then(Value::as_str) == Some("user")
                        && !is_truthy(o.get("_isFlowReview"))
                });
                if prev_plain_user && same_logical_user_turn(prev, msg) {
                    *result.last_mut().unwrap() = msg.clone();
                    dropped += 1;
                    continue;
                }
            }
        }
        result.push(msg.clone());
    }
    (result, dropped)
}

fn is_flow_msg(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    is_truthy(obj.get("_isFlowReview"))
        || is_truthy(obj.get("_isFlowPlanner"))
        || is_truthy(obj.get("_flowIteration"))
}

fn collapse_historical_flow_sessions(src: &[Value]) -> Vec<Value> {
    if src.is_empty() {
        return Vec::new();
    }
    let mut result: Vec<Value> = Vec::with_capacity(src.len());
    let mut i = 0usize;
    while i < src.len() {
        if !is_flow_msg(&src[i]) {
            result.push(src[i].clone());
            i += 1;
            continue;
        }
        let block_start = i;
        let mut last_worker: Option<&Value> = None;
        while i < src.len() && is_flow_msg(&src[i]) {
            let m = &src[i];
            if is_truthy(m.get("_flowIteration"))
                && m.get("role").and_then(Value::as_str) == Some("assistant")
            {
                last_worker = Some(m);
            }
            i += 1;
        }
        if i < src.len() {
            if let Some(worker) = last_worker {
                if let Some(obj) = worker.as_object() {
                    let mut clean = obj.clone();
                    clean.remove("_flowIteration");
                    result.push(Value::Object(clean));
                }
            }
        } else {
            for item in &src[block_start..i] {
                result.push(item.clone());
            }
        }
    }
    result
}

fn count_image_blocks(msg: &Value) -> usize {
    let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
        return 0;
    };
    blocks
        .iter()
        .filter(|b| {
            b.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("image_url")
        })
        .count()
}

fn should_drop_trailing_empty_assistant(last: &Value) -> bool {
    let Some(lo) = last.as_object() else {
        return false;
    };
    lo.get("role").and_then(Value::as_str) == Some("assistant")
        && !is_truthy(lo.get("content"))
        && !is_truthy(lo.get("toolSummary"))
        && !is_truthy(lo.get("toolRounds"))
        && !is_truthy(lo.get("_responsesItems"))
        && !is_truthy(lo.get("_anthropicContentBlocks"))
}

fn should_skip_raw_message(msg: &Value) -> bool {
    let Some(mo) = msg.as_object() else {
        return true;
    };
    if is_truthy(mo.get("_isFlowReview"))
        || is_truthy(mo.get("_isFlowPlanner"))
        || is_truthy(mo.get("_flowIteration"))
        || is_truthy(mo.get("_isAutopilotSummary"))
    {
        return true;
    }
    mo.get("_turnKind")
        .and_then(Value::as_str)
        .is_some_and(|k| k.starts_with("coordinator_report."))
}

fn resolve_initiator(message: &Value) -> &'static str {
    let Some(map) = message.as_object() else {
        return "human";
    };
    match map.get("_initiator") {
        None | Some(Value::Null) => match map.get("origin") {
            None | Some(Value::Null) => "human",
            Some(origin) => {
                let init = origin
                    .as_object()
                    .and_then(|o| o.get("initiator"))
                    .and_then(Value::as_str);
                match init {
                    Some(s) => VALID_INITIATORS
                        .iter()
                        .copied()
                        .find(|v| *v == s)
                        .unwrap_or("unknown"),
                    None => "unknown",
                }
            }
        },
        Some(Value::String(s)) => {
            if s == "unknown" {
                "unknown"
            } else {
                VALID_INITIATORS
                    .iter()
                    .copied()
                    .find(|v| *v == s.as_str())
                    .unwrap_or("unknown")
            }
        }
        Some(_) => "unknown",
    }
}

fn is_request_message(message: &Value) -> bool {
    let Some(map) = message.as_object() else {
        return false;
    };
    if map.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    for key in [
        "_isMeta",
        "_contextComposer",
        "_isVuDirective",
        "_isVirtualUser",
    ] {
        if is_truthy(map.get(key)) {
            return false;
        }
    }
    if is_truthy(map.get("_containsHumanSteer")) {
        return true;
    }
    if is_truthy(map.get("_isInboxInject")) {
        return false;
    }
    let actor = match map.get("_sourceActor") {
        None => Some("human"),
        Some(Value::String(s)) => Some(s.as_str()),
        Some(_) => None,
    };
    if !matches!(actor, Some("human") | Some("operator")) {
        return false;
    }
    is_truthy(map.get("_turnId")) || matches!(resolve_initiator(message), "human" | "operator")
}

fn reviewed_silence_note(segments: &[Value]) -> Option<Value> {
    segments
        .iter()
        .find(|seg| {
            seg.as_object().is_some_and(|o| {
                o.get("type").and_then(Value::as_str) == Some("system_note")
                    && o.get("noteKind").and_then(Value::as_str) == Some("deliberate-silence")
                    && o.get("text")
                        .and_then(Value::as_str)
                        .is_some_and(|t| !t.trim().is_empty())
            })
        })
        .cloned()
}

fn build_legacy_tool_summary_json(rounds: &[Value]) -> String {
    let mut calls = Vec::new();
    for r in rounds {
        let Some(ro) = r.as_object() else {
            continue;
        };
        let mut call = Map::new();
        call.insert(
            "name".to_string(),
            ro.get("toolName")
                .cloned()
                .unwrap_or_else(|| Value::String("unknown".to_string())),
        );
        let parsed_args = match ro.get("toolArgs") {
            Some(Value::String(s)) => serde_json::from_str::<Value>(s).ok(),
            Some(v @ Value::Object(_)) => Some(v.clone()),
            _ => None,
        };
        if let Some(Value::Object(args_map)) = parsed_args {
            for (k, v) in args_map {
                call.insert(k, v);
            }
        } else if let Some(q) = ro.get("query").filter(|v| is_truthy(Some(*v))) {
            call.insert("query".to_string(), q.clone());
        }
        calls.push(Value::Object(call));
    }
    serde_json::to_string(&calls).unwrap_or_else(|_| "[]".to_string())
}

fn preserve_source_into(source: &Value, target: &mut Map<String, Value>) {
    let Some(sobj) = source.as_object() else {
        return;
    };
    for &key in SOURCE_FIELDS {
        if let Some(val) = sobj.get(key) {
            target.insert(key.to_string(), val.clone());
        }
    }
}

fn assemble_assistant_messages(payload: &Value) -> Value {
    let has_rounds = is_truthy(payload.get("has_rounds"));
    let final_content = opt_val_to_py_str(payload.get("final_content"));
    let final_thinking = opt_val_to_py_str(payload.get("final_thinking"));
    let replay_reasoning = is_truthy(payload.get("replay_reasoning"));
    let responses_items = payload
        .get("responses_items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let anthropic_blocks = payload
        .get("anthropic_blocks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let tool_summary = opt_val_to_py_str(payload.get("tool_summary"));

    let attach_extras = |m: &mut Map<String, Value>, include_reasoning: bool| {
        if include_reasoning && replay_reasoning && !final_thinking.is_empty() {
            m.insert(
                "reasoning_content".to_string(),
                Value::String(final_thinking.clone()),
            );
        }
        if !responses_items.is_empty() {
            m.insert(
                "_responses_items".to_string(),
                Value::Array(responses_items.clone()),
            );
        }
        if !anthropic_blocks.is_empty() {
            m.insert(
                "_anthropic_content_blocks".to_string(),
                Value::Array(anthropic_blocks.clone()),
            );
        }
    };

    if !has_rounds {
        if !final_content.is_empty() || !responses_items.is_empty() || !anthropic_blocks.is_empty()
        {
            let mut m = Map::new();
            m.insert("role".to_string(), Value::String("assistant".to_string()));
            m.insert("content".to_string(), Value::String(final_content));
            attach_extras(&mut m, true);
            return json!({"messages": [Value::Object(m)], "dropped_empty": false});
        }
        if !tool_summary.is_empty() {
            return json!({"messages": [{"role": "assistant", "content": tool_summary}], "dropped_empty": false});
        }
        return json!({"messages": [], "dropped_empty": true});
    }

    if let Some(mut structured) = payload.get("structured").and_then(Value::as_array).cloned() {
        if !final_content.is_empty() {
            let mut m = Map::new();
            m.insert("role".to_string(), Value::String("assistant".to_string()));
            m.insert("content".to_string(), Value::String(final_content));
            attach_extras(&mut m, true);
            structured.push(Value::Object(m));
        } else if !responses_items.is_empty() || !anthropic_blocks.is_empty() {
            let mut m = Map::new();
            m.insert("role".to_string(), Value::String("assistant".to_string()));
            m.insert("content".to_string(), Value::String(String::new()));
            attach_extras(&mut m, false);
            structured.push(Value::Object(m));
        }
        return json!({"messages": structured, "dropped_empty": false});
    }

    let legacy_summary = opt_val_to_py_str(payload.get("legacy_summary"));
    let content = if !final_content.is_empty() {
        final_content.clone()
    } else if !tool_summary.is_empty() {
        tool_summary
    } else {
        legacy_summary
    };
    let mut m = Map::new();
    m.insert("role".to_string(), Value::String("assistant".to_string()));
    m.insert("content".to_string(), Value::String(content));
    if !final_content.is_empty() && replay_reasoning && !final_thinking.is_empty() {
        m.insert(
            "reasoning_content".to_string(),
            Value::String(final_thinking),
        );
    }
    json!({"messages": [Value::Object(m)], "dropped_empty": false})
}

/// Prepare the initial message list, deduplicated source rows, and skip flags for transcript transformation.
pub fn prepare_transform_plan(payload: &Value) -> Value {
    let raw_messages = payload
        .get("raw_messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let config = payload.get("config").unwrap_or(&Value::Null);
    let exclude_last = is_truthy(payload.get("exclude_last"));
    let prefix_messages = payload
        .get("prefix_messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut messages = prefix_messages.clone();
    let retained_count = messages.len();

    let resolved_user_id: Option<i64> = match payload.get("user_id") {
        Some(v) if !v.is_null() => as_int_like(Some(v)).filter(|&id| id > 0),
        _ => as_int_like(config.get("userId")).filter(|&id| id > 0),
    };

    let sys_prompt = opt_val_to_py_str(config.get("systemPrompt"))
        .trim()
        .to_string();
    if !sys_prompt.is_empty() && prefix_messages.is_empty() {
        messages.push(json!({"role": "system", "content": sys_prompt}));
    }

    let model = if config.is_object() {
        opt_val_to_py_str(config.get("model"))
    } else {
        String::new()
    };
    let initial_images_used: usize = messages.iter().map(count_image_blocks).sum();
    let prefix_attachment_chars: i64 = messages
        .iter()
        .map(|m| as_int_like(m.get("_attachmentTextChars")).unwrap_or(0))
        .sum();

    let mut src: Vec<Value> = if exclude_last && !raw_messages.is_empty() {
        raw_messages[..raw_messages.len() - 1].to_vec()
    } else {
        raw_messages.to_vec()
    };

    if !exclude_last && src.last().is_some_and(should_drop_trailing_empty_assistant) {
        src.pop();
    }

    let (deduped, _dropped_dups) = dedup_duplicate_user_messages(&src);
    let collapsed = collapse_historical_flow_sessions(&deduped);

    let mut attachment_count = 0usize;
    let mut has_attachments = false;
    let mut history_end: i64 = -1;
    let mut opening_human_index: Option<usize> = None;
    let mut latest_human_index: Option<usize> = None;

    for (idx, msg) in collapsed.iter().enumerate() {
        if let Some(atts) = msg.get("attachments").and_then(Value::as_array) {
            if !atts.is_empty() {
                has_attachments = true;
                attachment_count += atts.len();
            }
        }
        if is_truthy(msg.get("_isCompactionSummary")) {
            history_end = idx as i64;
        }
        if is_request_message(msg) {
            if opening_human_index.is_none() {
                opening_human_index = Some(idx);
            }
            latest_human_index = Some(idx);
        }
    }

    let skip_flags: Vec<bool> = collapsed.iter().map(should_skip_raw_message).collect();

    json!({
        "initial_messages": messages,
        "retained_count": retained_count,
        "user_id": resolved_user_id,
        "model": model,
        "initial_images_used": initial_images_used,
        "prefix_attachment_chars": prefix_attachment_chars,
        "src": collapsed,
        "skip_flags": skip_flags,
        "has_attachments": has_attachments,
        "attachment_count": attachment_count,
        "history_end": history_end,
        "opening_human_index": opening_human_index,
        "latest_human_index": latest_human_index,
    })
}

/// Reconstruct assistant wire messages from a stored assistant row with optional tool rounds.
pub fn prepare_and_assemble_assistant_messages(payload: &Value) -> Value {
    let msg = payload.get("msg").unwrap_or(&Value::Null);
    let replay_reasoning_model = is_truthy(payload.get("replay_reasoning_model"));
    let structured = payload.get("structured").filter(|v| v.is_array()).cloned();

    let rounds = msg
        .get("toolRounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let has_rounds = !rounds.is_empty();

    let mut final_content = msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if final_content.is_empty() {
        if let Some(segs) = msg.get("segments").and_then(Value::as_array) {
            if reviewed_silence_note(segs).is_some() {
                final_content = "[SILENT]".to_string();
            }
        }
    }

    let final_thinking = msg
        .get("thinking")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let replay_reasoning = !final_thinking.is_empty() && replay_reasoning_model;

    let responses_items: Vec<Value> = msg
        .get("_responsesItems")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    let anthropic_blocks: Vec<Value> = msg
        .get("_anthropicContentBlocks")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|v| v.is_object()).cloned().collect())
        .unwrap_or_default();
    let tool_summary = msg
        .get("toolSummary")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    let legacy_summary = if has_rounds && structured.is_none() && tool_summary.is_empty() {
        build_legacy_tool_summary_json(rounds)
    } else {
        String::new()
    };

    let assembled = assemble_assistant_messages(&json!({
        "has_rounds": has_rounds,
        "structured": structured,
        "final_content": final_content,
        "final_thinking": final_thinking,
        "replay_reasoning": replay_reasoning,
        "responses_items": responses_items,
        "anthropic_blocks": anthropic_blocks,
        "tool_summary": tool_summary,
        "legacy_summary": legacy_summary,
    }));

    let dropped_empty = is_truthy(assembled.get("dropped_empty"));
    if dropped_empty {
        return json!({
            "dropped_empty": true,
            "messages": [],
            "image_count": 0,
            "final_thinking_len": final_thinking.chars().count(),
        });
    }

    let turn_completed = msg.get("_turnStatus").and_then(Value::as_str) == Some("completed");
    let mut out_msgs: Vec<Value> = assembled
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let mut image_count = 0usize;
    for m in &mut out_msgs {
        if let Some(mobj) = m.as_object_mut() {
            preserve_source_into(msg, mobj);
            if turn_completed
                && mobj.get("role").and_then(Value::as_str) == Some("assistant")
                && (is_truthy(mobj.get("thinking_signature"))
                    || is_truthy(mobj.get("_anthropic_content_blocks")))
            {
                mobj.insert(
                    "_reasoning_continuity".to_string(),
                    Value::String("completed_turn".to_string()),
                );
            }
        }
        image_count += count_image_blocks(m);
    }

    json!({
        "dropped_empty": false,
        "messages": out_msgs,
        "image_count": image_count,
        "final_thinking_len": final_thinking.chars().count(),
    })
}

/// Strip inline image URLs, replay fields, and oversized string payloads for diagnostic snapshots.
pub fn strip_base64_for_snapshot(messages: &[Value]) -> Vec<Value> {
    let mut stripped = Vec::with_capacity(messages.len());
    for msg in messages {
        let Some(orig) = msg.as_object() else {
            stripped.push(msg.clone());
            continue;
        };
        let mut m = orig.clone();
        m.remove("_responses_items");
        m.remove("_anthropic_content_blocks");
        m.remove("_tofuSameRoleSeam");

        if let Some(content) = m.get("content").cloned() {
            match content {
                Value::Array(blocks) => {
                    let mut new_blocks = Vec::with_capacity(blocks.len());
                    for block in blocks {
                        if let Some(b_obj) = block.as_object() {
                            if b_obj.get("type").and_then(Value::as_str) == Some("image_url") {
                                let url = b_obj
                                    .get("image_url")
                                    .and_then(Value::as_object)
                                    .and_then(|iu| iu.get("url"))
                                    .and_then(Value::as_str)
                                    .unwrap_or("");
                                let size = url.chars().count();
                                new_blocks.push(json!({
                                    "type": "image_url",
                                    "image_url": {
                                        "url": format!("[base64 image, {} chars]", format_commas_usize(size))
                                    }
                                }));
                                continue;
                            }
                        }
                        new_blocks.push(block);
                    }
                    m.insert("content".to_string(), Value::Array(new_blocks));
                }
                Value::String(s) => {
                    let total = s.chars().count();
                    if total > 100_000 {
                        let head: String = s.chars().take(1000).collect();
                        m.insert(
                            "content".to_string(),
                            Value::String(format!(
                                "{head}\n... [{} chars total]",
                                format_commas_usize(total)
                            )),
                        );
                    }
                }
                _ => {}
            }
        }

        if let Some(Value::Array(tcs)) = m.get("tool_calls").cloned() {
            let mut new_tcs = Vec::with_capacity(tcs.len());
            for tc in tcs {
                if let Some(tc_obj) = tc.as_object() {
                    let mut tc2 = tc_obj.clone();
                    if let Some(fn_obj) = tc2.get("function").and_then(Value::as_object).cloned() {
                        let truncated_args = fn_obj
                            .get("arguments")
                            .and_then(Value::as_str)
                            .and_then(|args_str| {
                                let total = args_str.chars().count();
                                if total > 50_000 {
                                    let head: String = args_str.chars().take(2000).collect();
                                    Some(format!(
                                        "{head}\n... [{} chars total]",
                                        format_commas_usize(total)
                                    ))
                                } else {
                                    None
                                }
                            });
                        if let Some(replacement) = truncated_args {
                            let mut fn2 = fn_obj;
                            fn2.insert("arguments".to_string(), Value::String(replacement));
                            tc2.insert("function".to_string(), Value::Object(fn2));
                        }
                    }
                    new_tcs.push(Value::Object(tc2));
                } else {
                    new_tcs.push(tc);
                }
            }
            m.insert("tool_calls".to_string(), Value::Array(new_tcs));
        }

        stripped.push(Value::Object(m));
    }
    stripped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sniffs_supported_image_signatures() {
        assert_eq!(
            sniff_image_mime_from_bytes(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime_from_bytes(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(sniff_image_mime_from_bytes(b"GIF89a..."), Some("image/gif"));
        assert_eq!(
            sniff_image_mime_from_bytes(b"RIFF\x00\x00\x00\x00WEBP"),
            Some("image/webp")
        );
        assert_eq!(sniff_image_mime_from_bytes(b"plain text"), None);
    }

    #[test]
    fn formats_quotes_and_conversation_references() {
        let mo = json!({"replyQuotes": ["q1", "q2"]})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            format_reply_quotes(&mo, "body"),
            "[引用1]\nq1\n[/引用1]\n\n[引用2]\nq2\n[/引用2]\n\nbody"
        );
        let formatted = format_conversation_references(
            &[json!({"title": "Spec", "id": "c1", "text": "hello"})],
            "question",
        );
        assert!(formatted.contains(
            "[REFERENCED_CONVERSATION title=\"Spec\" id=\"c1\"]\nhello\n[/REFERENCED_CONVERSATION]"
        ));
        assert!(formatted.ends_with("\n\n---\n\nquestion"));
    }

    #[test]
    fn plans_transform_assembles_assistant_and_strips_base64() {
        let plan = prepare_transform_plan(&json!({
            "raw_messages": [
                {"role": "user", "timestamp": 100, "content": "orig"},
                {"role": "user", "timestamp": 100, "content": "deduped"},
                {"role": "assistant", "_isFlowPlanner": true, "content": "plan"},
                {"role": "assistant", "_flowIteration": 1, "content": "w1"},
                {"role": "user", "timestamp": 200, "content": "next"},
                {"role": "assistant", "content": ""},
            ],
            "config": {"systemPrompt": "  sys  "},
            "user_id": 7,
        }));
        assert_eq!(
            plan["initial_messages"],
            json!([{"role": "system", "content": "sys"}])
        );
        assert_eq!(plan["src"].as_array().unwrap().len(), 3);
        assert_eq!(plan["src"][0]["content"], "deduped");
        assert_eq!(plan["src"][1]["content"], "w1");

        let rebuilt = prepare_and_assemble_assistant_messages(&json!({
            "msg": {
                "role": "assistant",
                "content": "",
                "toolRounds": [{"toolName": "read_files", "toolArgs": "{\"path\":\"a.rs\"}"}]
            }
        }));
        assert_eq!(rebuilt["dropped_empty"], false);
        assert!(rebuilt["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("read_files"));

        let stripped = strip_base64_for_snapshot(&[json!({
            "role": "user",
            "_responses_items": ["drop"],
            "content": [{"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}]
        })]);
        assert!(stripped[0].get("_responses_items").is_none());
        assert_eq!(
            stripped[0]["content"][0]["image_url"]["url"],
            "[base64 image, 26 chars]"
        );
    }

    #[test]
    fn quotes_references_and_sniffing_cover_edge_boundaries() {
        // Sniffing rejects truncated or non-WEBP RIFF headers and accepts GIF87a.
        assert_eq!(sniff_image_mime_from_bytes(b"GIF87a"), Some("image/gif"));
        assert_eq!(
            sniff_image_mime_from_bytes(b"RIFF\x00\x00\x00\x00WAVE"),
            None
        );
        assert_eq!(sniff_image_mime_from_bytes(b"\x89PNG"), None);
        assert_eq!(sniff_image_mime_from_bytes(&[0xFF, 0xD8]), None);

        // Single replyQuote fallback when replyQuotes is absent or empty.
        let single_q = json!({"replyQuotes": [], "replyQuote": "only one"})
            .as_object()
            .unwrap()
            .clone();
        assert_eq!(
            format_reply_quotes(&single_q, "ask"),
            "[引用]\nonly one\n[/引用]\n\nask"
        );
        assert_eq!(format_reply_quotes(&Map::new(), "plain"), "plain");

        // Multi conversation references and empty passthrough.
        assert_eq!(format_conversation_references(&[], "hi"), "hi");
        let multi = format_conversation_references(
            &[
                json!({"title": "A", "id": "1", "text": "t1"}),
                json!({"title": "B", "id": "2", "text": "t2"}),
            ],
            "compare",
        );
        assert!(multi.contains("[REFERENCED_CONVERSATION #1 title=\"A\" id=\"1\"]"));
        assert!(multi.contains("[REFERENCED_CONVERSATION #2 title=\"B\" id=\"2\"]"));
    }

    #[test]
    fn transform_plan_assistant_assembly_and_base64_truncation_enforce_boundaries() {
        // Transform plan: prefix_messages suppresses systemPrompt, tracks images/attachments/history_end,
        // preserves trailing active flow session, deduplicates identical _turnId, and computes skip_flags.
        let plan = prepare_transform_plan(&json!({
            "prefix_messages": [
                {
                    "role": "user",
                    "_attachmentTextChars": 120,
                    "content": [{"type": "image_url", "image_url": {"url": "data:x"}}]
                }
            ],
            "raw_messages": [
                {"role": "user", "_turnId": "u1", "content": "first"},
                {"role": "user", "_turnId": "u1", "content": "first-updated", "attachments": [{"id": "a1"}]},
                {"role": "assistant", "_isCompactionSummary": true, "content": "sum"},
                {"role": "user", "_isInboxInject": true, "content": "not human"},
                {"role": "user", "_isInboxInject": true, "_containsHumanSteer": true, "content": "steer"},
                {"role": "assistant", "_turnKind": "coordinator_report.progress", "content": "rep"},
                {"role": "assistant", "_flowIteration": 2, "content": "active trailing flow"},
            ],
            "config": {"systemPrompt": "ignored when prefix present", "userId": 19, "model": "m-1"},
        }));
        assert_eq!(plan["retained_count"], 1);
        assert_eq!(plan["initial_messages"].as_array().unwrap().len(), 1);
        assert_eq!(plan["initial_images_used"], 1);
        assert_eq!(plan["prefix_attachment_chars"], 120);
        assert_eq!(plan["user_id"], 19);
        assert_eq!(plan["model"], "m-1");
        assert_eq!(plan["has_attachments"], true);
        assert_eq!(plan["attachment_count"], 1);
        assert_eq!(plan["history_end"], 1);
        assert_eq!(plan["opening_human_index"], 0);
        assert_eq!(plan["latest_human_index"], 3);
        // Active flow session at the tail stays intact (not collapsed) and is flagged in skip_flags.
        let src = plan["src"].as_array().unwrap();
        assert_eq!(src[0]["content"], "first-updated");
        assert_eq!(src.last().unwrap()["_flowIteration"], 2);
        let skips = plan["skip_flags"].as_array().unwrap();
        assert_eq!(skips[4], true); // coordinator_report.progress
        assert_eq!(skips[5], true); // _flowIteration

        // Assistant assembly: empty dropped, deliberate silence -> [SILENT], completed turn continuity,
        // structured rounds + empty final content with _responsesItems.
        let empty = prepare_and_assemble_assistant_messages(&json!({"msg": {"role": "assistant"}}));
        assert_eq!(empty["dropped_empty"], true);
        assert_eq!(empty["messages"], json!([]));

        let silent = prepare_and_assemble_assistant_messages(&json!({
            "msg": {
                "role": "assistant",
                "content": "",
                "thinking": "decided to stay quiet",
                "_turnId": "t-s",
                "_turnStatus": "completed",
                "_anthropicContentBlocks": [{"type": "thinking", "thinking": "x"}],
                "segments": [{"type": "system_note", "noteKind": "deliberate-silence", "text": "no reply needed"}]
            },
            "replay_reasoning_model": true
        }));
        assert_eq!(silent["dropped_empty"], false);
        assert_eq!(silent["messages"][0]["content"], "[SILENT]");
        assert_eq!(
            silent["messages"][0]["reasoning_content"],
            "decided to stay quiet"
        );
        assert_eq!(silent["messages"][0]["_turnId"], "t-s");
        assert_eq!(
            silent["messages"][0]["_reasoning_continuity"],
            "completed_turn"
        );

        let structured_resp = prepare_and_assemble_assistant_messages(&json!({
            "msg": {
                "role": "assistant",
                "content": "",
                "toolRounds": [{"toolName": "read_files"}],
                "_responsesItems": [{"type": "function_call", "id": "fc1"}]
            },
            "structured": [{"role": "assistant", "content": "calling"}]
        }));
        let sms = structured_resp["messages"].as_array().unwrap();
        assert_eq!(sms.len(), 2);
        assert_eq!(sms[1]["_responses_items"][0]["id"], "fc1");

        // strip_base64_for_snapshot truncates oversized content (>100k) and tool_call arguments (>50k).
        let huge_content = "c".repeat(100_005);
        let huge_args = "a".repeat(50_005);
        let stripped = strip_base64_for_snapshot(&[
            Value::Null,
            json!({
                "role": "assistant",
                "_anthropic_content_blocks": [1],
                "_tofuSameRoleSeam": true,
                "content": huge_content,
                "tool_calls": [
                    {"function": {"name": "write_file", "arguments": huge_args}}
                ]
            }),
        ]);
        assert_eq!(stripped[0], Value::Null);
        assert!(stripped[1].get("_anthropic_content_blocks").is_none());
        assert!(stripped[1].get("_tofuSameRoleSeam").is_none());
        let sc = stripped[1]["content"].as_str().unwrap();
        assert!(sc.ends_with("... [100,005 chars total]"));
        assert!(sc.len() < 1100);
        let sa = stripped[1]["tool_calls"][0]["function"]["arguments"]
            .as_str()
            .unwrap();
        assert!(sa.ends_with("... [50,005 chars total]"));
        assert!(sa.len() < 2100);
    }
}
