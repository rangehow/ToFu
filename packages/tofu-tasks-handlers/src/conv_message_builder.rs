//! Pure-Rust conversation message builder transforms (`lib/tasks_pkg/conv_message_builder/`).
//!
//! Deduplication, historical Flow session collapsing, same-role merging,
//! canonical assistant tool-call message assembly, user message formatting
//! (quotes, conv refs, PDF/archive blocks, image blocks, video blocks),
//! and legacy tool-summary reconstruction.

use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use crate::segments::is_truthy;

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

fn nt_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?(?:notranslate|nt)>").expect("valid regex"))
}

pub fn same_source_boundary(left: &Value, right: &Value) -> bool {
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

pub fn same_logical_user_turn(left: &Value, right: &Value) -> bool {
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

/// Returns `(deduped_messages, dropped_count)`.
pub fn dedup_duplicate_user_messages(src: &[Value]) -> (Vec<Value>, usize) {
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

pub fn collapse_historical_flow_sessions(src: &[Value]) -> Vec<Value> {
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

/// Merge consecutive non-structured same-role messages (preserving history-carrier merges).
pub fn merge_consecutive_same_role(mut messages: Vec<Value>) -> Vec<Value> {
    if messages.len() < 2 {
        return messages;
    }
    let mut i = messages.len() - 1;
    while i > 0 {
        let should_merge = {
            let curr = &messages[i];
            let prev = &messages[i - 1];
            let (Some(co), Some(po)) = (curr.as_object(), prev.as_object()) else {
                i -= 1;
                continue;
            };
            if is_truthy(co.get("tool_calls"))
                || is_truthy(po.get("tool_calls"))
                || is_truthy(co.get("tool_call_id"))
                || is_truthy(po.get("tool_call_id"))
                || is_truthy(co.get("_retainedUserHistory"))
                || is_truthy(po.get("_retainedUserHistory"))
                || is_truthy(co.get("_compactionHandoff"))
                || is_truthy(po.get("_compactionHandoff"))
            {
                false
            } else {
                let role = co.get("role").and_then(Value::as_str);
                role == po.get("role").and_then(Value::as_str)
                    && matches!(role, Some("user") | Some("assistant"))
                    && same_source_boundary(prev, curr)
            }
        };
        if should_merge {
            let curr = messages.remove(i);
            let prev = messages[i - 1].as_object_mut().unwrap();
            let co = curr.as_object().unwrap();
            let prev_content = prev
                .get("content")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let curr_content = co
                .get("content")
                .filter(|v| !v.is_null())
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));

            if prev_content.is_array() || curr_content.is_array() {
                let mut blocks: Vec<Value> = match prev_content {
                    Value::Array(a) => a,
                    Value::String(s) if !s.is_empty() => {
                        vec![json!({"type": "text", "text": s})]
                    }
                    _ => Vec::new(),
                };
                match curr_content {
                    Value::Array(a) => blocks.extend(a),
                    Value::String(s) if !s.is_empty() => {
                        blocks.push(json!({"type": "text", "text": s}));
                    }
                    _ => {}
                }
                prev.insert("content".to_string(), Value::Array(blocks));
            } else {
                let ps = prev_content.as_str().unwrap_or("");
                let cs = curr_content.as_str().unwrap_or("");
                let sep = if !ps.is_empty() && !cs.is_empty() {
                    "\n\n"
                } else {
                    ""
                };
                prev.insert(
                    "content".to_string(),
                    Value::String(format!("{ps}{sep}{cs}")),
                );
            }
            if co.get("role").and_then(Value::as_str) == Some("user") {
                let authored = co.get("_authoredUserText").cloned().unwrap_or_else(|| {
                    co.get("content")
                        .cloned()
                        .unwrap_or_else(|| Value::String(String::new()))
                });
                prev.insert("_authoredUserText".to_string(), authored);
            }
        }
        i -= 1;
    }
    messages
}

/// Canonical assistant tool-call message builder (fixed wire key order!).
pub fn build_assistant_tool_call_message(
    tool_calls: Value,
    content: Option<&str>,
    reasoning_content: Option<&str>,
    thinking_signature: Option<&str>,
    responses_items: Option<&[Value]>,
    anthropic_content_blocks: Option<&[Value]>,
) -> Value {
    let clean_content = content.map(str::trim).unwrap_or("");
    let mut reasoning = reasoning_content.unwrap_or("").to_string();
    let mut sig = thinking_signature.unwrap_or("").to_string();

    let native_thinking: Vec<Value> = anthropic_content_blocks
        .unwrap_or(&[])
        .iter()
        .filter(|b| {
            b.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| t == "thinking" || t == "redacted_thinking")
        })
        .cloned()
        .collect();

    if !native_thinking.is_empty() {
        reasoning = native_thinking
            .iter()
            .filter_map(|b| b.get("thinking").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("");
        sig = if native_thinking.len() == 1 {
            native_thinking[0]
                .get("signature")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        } else {
            String::new()
        };
    }

    let mut msg = Map::new();
    msg.insert("role".to_string(), Value::String("assistant".to_string()));
    if !clean_content.is_empty() {
        msg.insert(
            "content".to_string(),
            Value::String(clean_content.to_string()),
        );
    }
    if !reasoning.is_empty() {
        msg.insert(
            "reasoning_content".to_string(),
            Value::String(reasoning.clone()),
        );
        if !sig.is_empty() {
            msg.insert("thinking_signature".to_string(), Value::String(sig));
        }
    }
    if !native_thinking.is_empty()
        && (native_thinking.len() != 1
            || reasoning.is_empty()
            || native_thinking[0].get("type").and_then(Value::as_str) != Some("thinking"))
    {
        msg.insert(
            "reasoning_details".to_string(),
            Value::Array(native_thinking),
        );
    }
    if let Some(items) = responses_items {
        if !items.is_empty() {
            let filtered: Vec<Value> = items.iter().filter(|v| v.is_object()).cloned().collect();
            msg.insert("_responses_items".to_string(), Value::Array(filtered));
        }
    }
    if let Some(blocks) = anthropic_content_blocks {
        if !blocks.is_empty() {
            let filtered: Vec<Value> = blocks.iter().filter(|v| v.is_object()).cloned().collect();
            msg.insert(
                "_anthropic_content_blocks".to_string(),
                Value::Array(filtered),
            );
        }
    }
    msg.insert("tool_calls".to_string(), tool_calls);
    Value::Object(msg)
}

/// Expand pre-grouped batches of replayable tool rounds into `assistant(tool_calls) + tool` messages.
pub fn build_tool_call_messages_from_batches(batches: &[Value]) -> Vec<Value> {
    let mut out = Vec::new();
    for batch_val in batches {
        let Some(batch) = batch_val.as_array() else {
            continue;
        };
        let mut tool_calls = Vec::with_capacity(batch.len());
        let mut tool_results = Vec::with_capacity(batch.len());
        let mut assistant_text = String::new();
        let mut assistant_thinking = String::new();
        let mut assistant_thinking_sig = String::new();
        let mut assistant_responses_items: Option<Vec<Value>> = None;
        let mut assistant_anthropic_blocks: Option<Vec<Value>> = None;

        for r in batch {
            let Some(ro) = r.as_object() else {
                continue;
            };
            let tc_id = ro
                .get("toolCallId")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let args_val = ro
                .get("toolArgs")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let name_val = ro
                .get("toolName")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));

            let mut tc_entry = Map::new();
            tc_entry.insert("id".to_string(), tc_id.clone());
            tc_entry.insert("type".to_string(), Value::String("function".to_string()));
            let mut func = Map::new();
            func.insert("name".to_string(), name_val);
            func.insert("arguments".to_string(), args_val);
            tc_entry.insert("function".to_string(), Value::Object(func));
            if let Some(ec) = ro.get("extraContent").and_then(Value::as_object) {
                if !ec.is_empty() {
                    tc_entry.insert("extra_content".to_string(), Value::Object(ec.clone()));
                }
            }
            if let Some(caller) = ro.get("caller").and_then(Value::as_object) {
                tc_entry.insert("caller".to_string(), Value::Object(caller.clone()));
            }
            tool_calls.push(Value::Object(tc_entry));

            let content = ro
                .get("_resolvedModelToolContent")
                .or_else(|| ro.get("toolModelContent").filter(|v| !v.is_null()))
                .or_else(|| ro.get("toolContent"))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            let mut tr = Map::new();
            tr.insert("role".to_string(), Value::String("tool".to_string()));
            tr.insert("tool_call_id".to_string(), tc_id);
            tr.insert("content".to_string(), content);
            if let Some(caller) = ro.get("caller").and_then(Value::as_object) {
                tr.insert("caller".to_string(), Value::Object(caller.clone()));
            }
            tool_results.push(Value::Object(tr));

            if assistant_text.is_empty() {
                if let Some(s) = ro.get("assistantModelContent").and_then(Value::as_str) {
                    if !s.is_empty() {
                        assistant_text = s.to_string();
                    }
                }
            }
            if assistant_text.is_empty() {
                if let Some(s) = ro.get("assistantContent").and_then(Value::as_str) {
                    if !s.is_empty() {
                        assistant_text = s.to_string();
                    }
                }
            }
            if assistant_thinking.is_empty() {
                if let Some(s) = ro.get("thinking").and_then(Value::as_str) {
                    if !s.is_empty() {
                        assistant_thinking = s.to_string();
                    }
                }
            }
            if assistant_thinking_sig.is_empty() {
                if let Some(s) = ro.get("thinkingSignature").and_then(Value::as_str) {
                    if !s.is_empty() {
                        assistant_thinking_sig = s.to_string();
                    }
                }
            }
            if assistant_responses_items.is_none() {
                if let Some(arr) = ro.get("_responsesItems").and_then(Value::as_array) {
                    if !arr.is_empty() {
                        assistant_responses_items = Some(arr.clone());
                    }
                }
            }
            if assistant_anthropic_blocks.is_none() {
                if let Some(arr) = ro.get("_anthropicContentBlocks").and_then(Value::as_array) {
                    if !arr.is_empty() {
                        assistant_anthropic_blocks = Some(arr.clone());
                    }
                }
            }
        }

        let asst_msg = build_assistant_tool_call_message(
            Value::Array(tool_calls),
            if assistant_text.is_empty() {
                None
            } else {
                Some(&assistant_text)
            },
            if assistant_thinking.is_empty() {
                None
            } else {
                Some(&assistant_thinking)
            },
            if assistant_thinking_sig.is_empty() {
                None
            } else {
                Some(&assistant_thinking_sig)
            },
            assistant_responses_items.as_deref(),
            assistant_anthropic_blocks.as_deref(),
        );
        out.push(asst_msg);
        out.extend(tool_results);
    }
    out
}

pub fn count_image_blocks(msg: &Value) -> usize {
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

pub fn canonical_image_ref(url: &str) -> String {
    if let Some(pos) = url.find("/api/images/") {
        let tail = &url[pos..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '?' | '#' | '\'' | '"' | ']'))
            .unwrap_or(tail.len());
        let candidate = &tail[..end];
        if candidate.len() > "/api/images/".len() && !candidate.contains("..") {
            return candidate.to_string();
        }
    }
    String::new()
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

/// Build user text content with `<notranslate>` stripping, reply quotes, conv refs, and PDF/archive blocks.
pub fn format_user_text_content(msg: &Value, pdf_refs: &[String]) -> (String, usize) {
    let Some(mo) = msg.as_object() else {
        return (String::new(), 0);
    };
    let mut text_content = mo
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    if text_content.contains("<notranslate>") || text_content.contains("<nt>") {
        text_content = nt_regex().replace_all(&text_content, "").into_owned();
    }

    text_content = format_reply_quotes(mo, &text_content);

    // Conversation references
    if let Some(refs) = mo.get("convRefTexts").and_then(Value::as_array) {
        if !refs.is_empty() {
            let refs_block = if refs.len() == 1 {
                let cr = &refs[0];
                let title = cr.get("title").map(value_to_py_str).unwrap_or_default();
                let id = cr.get("id").map(value_to_py_str).unwrap_or_default();
                let text = cr.get("text").map(value_to_py_str).unwrap_or_default();
                format!(
                    "[REFERENCED_CONVERSATION title=\"{title}\" id=\"{id}\"]\n{text}\n[/REFERENCED_CONVERSATION]"
                )
            } else {
                refs.iter()
                    .enumerate()
                    .map(|(i, cr)| {
                        let title = cr.get("title").map(value_to_py_str).unwrap_or_default();
                        let id = cr.get("id").map(value_to_py_str).unwrap_or_default();
                        let text = cr.get("text").map(value_to_py_str).unwrap_or_default();
                        format!(
                            "[REFERENCED_CONVERSATION #{} title=\"{title}\" id=\"{id}\"]\n{text}\n[/REFERENCED_CONVERSATION]",
                            i + 1
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n")
            };
            text_content = format!(
                "The user has attached the following conversation(s) for reference:\n\n{refs_block}\n\n---\n\n{text_content}"
            );
        }
    }

    // PDF / archive blocks
    let before_chars = text_content.chars().count();
    let bar = "═".repeat(50);
    if let Some(pdfs) = mo.get("pdfTexts").and_then(Value::as_array) {
        for (idx, pdf) in pdfs.iter().enumerate() {
            let Some(po) = pdf.as_object() else {
                continue;
            };
            if po.get("kind").and_then(Value::as_str) == Some("archive") {
                let size_kb = po.get("sizeBytes").and_then(Value::as_f64).unwrap_or(0.0) / 1024.0;
                let name = po
                    .get("name")
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "archive".to_string());
                let archive_path = po
                    .get("archivePath")
                    .map(value_to_py_str)
                    .unwrap_or_default();
                let workspace_path = po
                    .get("workspacePath")
                    .map(value_to_py_str)
                    .unwrap_or_default();
                text_content.push_str(&format!(
                    "\n\n[Attached archive: {name} ({size_kb:.1}KB), stored unextracted at {archive_path} inside project root {workspace_path}. Extract or list it with workspace tools when the task needs its contents.]"
                ));
                continue;
            }
            let name = po
                .get("name")
                .map(value_to_py_str)
                .unwrap_or_else(|| "document.pdf".to_string());
            let pages = po
                .get("pages")
                .map(value_to_py_str)
                .unwrap_or_else(|| "?".to_string());
            let text = po.get("text").and_then(Value::as_str).unwrap_or("");
            let text_len = po
                .get("textLength")
                .and_then(Value::as_f64)
                .unwrap_or_else(|| text.chars().count() as f64);
            let ref_str = pdf_refs.get(idx).map(String::as_str).unwrap_or("");
            let ref_line = if ref_str.is_empty() {
                String::new()
            } else {
                format!(" [attachment ref: {ref_str}]")
            };
            text_content.push_str(&format!(
                "\n\n{bar}\nPDF Document: {name} ({pages} pages, {:.1}KB){ref_line}\n{bar}\n{text}",
                text_len / 1024.0
            ));
        }
    }
    let pdf_added_chars = text_content.chars().count().saturating_sub(before_chars);
    (text_content, pdf_added_chars)
}

/// Build `image_content_blocks` for user messages & human steers.
/// Returns `(content_blocks, corrected_warnings)` where warnings are `(stored_mime, sniffed_mime)`.
pub fn build_image_content_blocks(
    images: &[Value],
    canonical_refs: Option<&[String]>,
) -> (Vec<Value>, Vec<(String, String)>) {
    let mut blocks = Vec::new();
    let mut warnings = Vec::new();
    for (idx, img) in images.iter().enumerate() {
        let Some(io) = img.as_object() else {
            continue;
        };
        let mut img_url = String::new();
        if let Some(b64) = io.get("base64").and_then(Value::as_str) {
            if !b64.is_empty() {
                let mut media_type = io
                    .get("mediaType")
                    .and_then(Value::as_str)
                    .unwrap_or("image/png")
                    .to_string();
                let prefix: String = b64.chars().take(1364).collect();
                if let Ok(decoded) =
                    base64::engine::general_purpose::STANDARD.decode(prefix.as_bytes())
                {
                    if let Some(sniffed) = sniff_image_mime_from_bytes(&decoded) {
                        if sniffed != media_type {
                            warnings.push((media_type.clone(), sniffed.to_string()));
                            media_type = sniffed.to_string();
                        }
                    }
                }
                img_url = format!("data:{media_type};base64,{b64}");
            }
        } else if let Some(url) = io.get("url").and_then(Value::as_str) {
            if !url.is_empty() {
                img_url = url.to_string();
            }
        }

        if !img_url.is_empty() {
            blocks.push(json!({
                "type": "image_url",
                "image_url": {"url": img_url},
            }));
            let img_ref = match canonical_refs.and_then(|r| r.get(idx)) {
                Some(r) => r.clone(),
                None => canonical_image_ref(io.get("url").and_then(Value::as_str).unwrap_or("")),
            };
            if !img_ref.is_empty() {
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[image ref: {img_ref} — call inspect_image with path=\"{img_ref}\" to zoom/crop the original]"),
                }));
            }
            if is_truthy(io.get("caption")) {
                let page = io
                    .get("pdfPage")
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "?".to_string());
                let caption = io.get("caption").map(value_to_py_str).unwrap_or_default();
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[PDF p{page}: {caption}]"),
                }));
            } else if is_truthy(io.get("pdfPage")) {
                let page = io.get("pdfPage").map(value_to_py_str).unwrap_or_default();
                let total = io
                    .get("pdfTotal")
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "?".to_string());
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[PDF page {page}/{total}]"),
                }));
            }
        }
    }
    (blocks, warnings)
}

pub fn fmt_video_ts(seconds: f64) -> String {
    let s = seconds.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

pub fn thin_frames(frames: &[Value], budget: usize) -> Vec<Value> {
    if budget == 0 || frames.is_empty() {
        return Vec::new();
    }
    if frames.len() <= budget {
        return frames.to_vec();
    }
    if budget == 1 {
        return vec![frames[0].clone()];
    }
    let last = frames.len() - 1;
    let denom = budget - 1;
    (0..budget)
        .map(|i| frames[(i * last) / denom].clone())
        .collect()
}

/// Build video blocks given precomputed per-video budgets (parallel to `videos`).
/// Returns `(blocks, added_image_count)`.
pub fn build_video_blocks(
    videos: &[Value],
    per_video_budgets: &[usize],
    image_budget: Option<usize>,
) -> (Vec<Value>, usize) {
    let mut blocks = Vec::new();
    let mut added = 0usize;
    for (idx, vid) in videos.iter().enumerate() {
        let Some(vo) = vid.as_object() else {
            continue;
        };
        let vi = idx + 1;
        let frames: Vec<Value> = vo
            .get("frames")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|f| f.is_object() && is_truthy(f.get("url")))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let name = vo
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("video");
        let duration = vo.get("duration_s").and_then(Value::as_f64).unwrap_or(0.0);
        let transcript = vo
            .get("transcript")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let storyboard = vo
            .get("storyboard")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        let base_budget = per_video_budgets.get(idx).copied().unwrap_or(0);
        let budget = match image_budget {
            Some(cap) => base_budget.min(cap.saturating_sub(added)),
            None => base_budget,
        };
        let kept = thin_frames(&frames, budget);
        let tr_status = vo
            .get("transcript_status")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(if !transcript.is_empty() { "ok" } else { "none" });

        let mut header = format!("[Video {vi}: \"{name}\" — {duration:.0}s");
        if !frames.is_empty() && !kept.is_empty() {
            header.push_str(&format!(", {} frames sampled", kept.len()));
            if kept.len() < frames.len() {
                header.push_str(&format!(" (of {} extracted)", frames.len()));
            }
        } else if !frames.is_empty() && budget == 0 && !storyboard.is_empty() {
            let sb_model = vo
                .get("storyboard_model")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("a vision model");
            header.push_str(&format!(
                ", frames narrated as a visual storyboard by {sb_model} (chat model has no vision)"
            ));
        } else if !frames.is_empty() {
            if budget == 0 {
                header.push_str(", frames omitted (model has no vision capability)");
            } else {
                header.push_str(", frames omitted (per-request image budget exhausted)");
            }
        } else {
            header.push_str(", frames unavailable");
        }
        header.push_str(&format!(", audio transcript: {tr_status}]"));
        blocks.push(json!({"type": "text", "text": header}));

        for fr in &kept {
            if let Some(url) = fr.get("url") {
                blocks.push(json!({
                    "type": "image_url",
                    "image_url": {"url": url},
                }));
                let t = fr.get("t").and_then(Value::as_f64).unwrap_or(0.0);
                blocks.push(json!({
                    "type": "text",
                    "text": format!("[Video {vi} frame at {}]", fmt_video_ts(t)),
                }));
                added += 1;
            }
        }
        if !storyboard.is_empty() && !frames.is_empty() && kept.len() < frames.len() {
            blocks.push(json!({
                "type": "text",
                "text": format!("[Video {vi} visual storyboard]\n{storyboard}"),
            }));
        }
        if !transcript.is_empty() {
            blocks.push(json!({
                "type": "text",
                "text": format!("[Video {vi} audio transcript]\n{transcript}"),
            }));
        }
    }
    (blocks, added)
}

pub fn reviewed_silence_note(segments: &[Value]) -> Option<Value> {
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

pub fn build_legacy_tool_summary_json(rounds: &[Value]) -> String {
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

pub fn should_drop_trailing_empty_assistant(last: &Value) -> bool {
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

pub fn should_skip_raw_message(msg: &Value) -> bool {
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

pub fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_dedup_and_flow_collapse() {
        let msgs = vec![
            json!({"role": "user", "timestamp": 100, "content": "orig"}),
            json!({"role": "user", "timestamp": 100, "content": "translated"}),
            json!({"role": "assistant", "_isFlowPlanner": true, "content": "plan"}),
            json!({"role": "assistant", "_flowIteration": 1, "content": "w1"}),
            json!({"role": "assistant", "_flowIteration": 2, "content": "w2"}),
            json!({"role": "user", "timestamp": 200, "content": "follow up"}),
        ];
        let (deduped, dropped) = dedup_duplicate_user_messages(&msgs);
        assert_eq!(dropped, 1);
        assert_eq!(deduped[0]["content"], "translated");
        let collapsed = collapse_historical_flow_sessions(&deduped);
        assert_eq!(collapsed.len(), 3);
        assert_eq!(collapsed[1]["content"], "w2");
        assert!(collapsed[1].get("_flowIteration").is_none());
    }

    #[test]
    fn test_build_assistant_tool_call_message_key_order() {
        let msg = build_assistant_tool_call_message(
            json!([{"id": "1", "type": "function", "function": {"name": "a", "arguments": "{}"}}]),
            Some("  hello  "),
            Some("think"),
            Some("sig"),
            None,
            None,
        );
        let keys: Vec<&String> = msg.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            vec![
                "role",
                "content",
                "reasoning_content",
                "thinking_signature",
                "tool_calls"
            ]
        );
        assert_eq!(msg["content"], "hello");
    }

    #[test]
    fn test_format_user_text_content() {
        let msg = json!({
            "content": "<notranslate>Hello</notranslate> world",
            "replyQuotes": ["quoted"],
            "pdfTexts": [{"name": "a.pdf", "pages": 2, "textLength": 2048, "text": "body"}]
        });
        let (txt, pdf_chars) = format_user_text_content(&msg, &["att:123".to_string()]);
        assert!(txt.starts_with("[引用]\nquoted\n[/引用]\n\nHello world"));
        assert!(txt.contains("PDF Document: a.pdf (2 pages, 2.0KB) [attachment ref: att:123]"));
        assert!(pdf_chars > 20);
    }
}
