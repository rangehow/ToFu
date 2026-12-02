//! Pure-Rust base message-text extraction, image counting, opaque-reasoning detection,
//! and entropy-aware CJK heuristic token estimation.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::RpcResult;

pub const IMAGE_TOKENS_DEFAULT: i64 = 800;
pub const STRUCTURAL_OVERHEAD_TOKENS: i64 = 400;
pub const PER_MESSAGE_TOKENS: i64 = 4;
const DENSE_MIN_DISTINCT: usize = 16;

fn dense_run_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9+/=]{40,}").expect("valid regex"))
}

/// Format a `serde_json::Value` identically to Python's `json.dumps(v, ensure_ascii=False)`
/// (default separators `", "` and `": "`, preserving object key order).
pub fn py_json_dumps(value: &Value) -> String {
    let mut out = String::new();
    write_py_json(value, &mut out);
    out
}

fn write_py_json(value: &Value, out: &mut String) {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_string(s) {
                out.push_str(&encoded);
            } else {
                out.push_str("\"\"");
            }
        }
        Value::Array(arr) => {
            out.push('[');
            for (i, item) in arr.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_py_json(item, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                if let Ok(encoded) = serde_json::to_string(k) {
                    out.push_str(&encoded);
                } else {
                    out.push_str("\"\"");
                }
                out.push_str(": ");
                write_py_json(v, out);
            }
            out.push('}');
        }
    }
}

pub fn extract_message_texts(messages: &Value, system: &Value, tools: &Value) -> Vec<String> {
    let mut texts: Vec<String> = Vec::new();

    match system {
        Value::String(s) if !s.is_empty() => texts.push(s.clone()),
        Value::Array(arr) if !arr.is_empty() => {
            for blk in arr {
                if let Some(txt) = blk
                    .as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(Value::as_str)
                {
                    texts.push(txt.to_owned());
                }
            }
        }
        _ => {}
    }

    let tools_truthy = match tools {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
    };
    if tools_truthy {
        texts.push(py_json_dumps(tools));
    }

    if let Some(arr) = messages.as_array() {
        for msg in arr {
            let Some(mobj) = msg.as_object() else {
                continue;
            };
            if let Some(content) = mobj.get("content") {
                match content {
                    Value::String(s) => texts.push(s.clone()),
                    Value::Array(blocks) => {
                        for blk in blocks {
                            let Some(bobj) = blk.as_object() else {
                                continue;
                            };
                            let btype = bobj.get("type").and_then(Value::as_str).unwrap_or("");
                            if matches!(btype, "text" | "input_text" | "output_text") {
                                match bobj.get("text") {
                                    Some(Value::String(s)) => texts.push(s.clone()),
                                    None | Some(Value::Null) => texts.push(String::new()),
                                    Some(Value::Bool(false)) => texts.push(String::new()),
                                    _ => {}
                                }
                            } else if btype == "tool_result" {
                                match bobj.get("content") {
                                    Some(Value::String(s)) => texts.push(s.clone()),
                                    Some(Value::Array(subs)) => {
                                        for sb in subs {
                                            if let Some(t) = sb
                                                .as_object()
                                                .and_then(|o| o.get("text"))
                                                .and_then(Value::as_str)
                                            {
                                                texts.push(t.to_owned());
                                            }
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            if let Some(r) = mobj.get("reasoning_content") {
                match r {
                    Value::String(s) => texts.push(s.clone()),
                    Value::Array(blocks) => {
                        for blk in blocks {
                            if let Some(t) = blk
                                .as_object()
                                .and_then(|o| o.get("text"))
                                .and_then(Value::as_str)
                            {
                                texts.push(t.to_owned());
                            }
                        }
                    }
                    _ => {}
                }
            }

            if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
                for tc in tcs {
                    if let Some(fn_obj) = tc
                        .as_object()
                        .and_then(|o| o.get("function"))
                        .and_then(Value::as_object)
                    {
                        if let Some(args) = fn_obj.get("arguments").and_then(Value::as_str) {
                            texts.push(args.to_owned());
                        }
                        if let Some(name) = fn_obj.get("name").and_then(Value::as_str) {
                            texts.push(name.to_owned());
                        }
                    }
                }
            }
        }
    }

    texts
}

pub fn count_images(messages: &Value) -> i64 {
    let mut count = 0i64;
    if let Some(arr) = messages.as_array() {
        for msg in arr {
            let Some(blocks) = msg
                .as_object()
                .and_then(|o| o.get("content"))
                .and_then(Value::as_array)
            else {
                continue;
            };
            for blk in blocks {
                if blk
                    .as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("image_url")
                {
                    count += 1;
                }
            }
        }
    }
    count
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
    }
}

pub fn replays_opaque_reasoning(message: &Value) -> bool {
    let Some(mobj) = message.as_object() else {
        return false;
    };
    if let Some(items) = mobj.get("_responses_items").and_then(Value::as_array) {
        for item in items {
            if let Some(iobj) = item.as_object() {
                if iobj.get("type").and_then(Value::as_str) == Some("reasoning")
                    && is_truthy(iobj.get("encrypted_content"))
                {
                    return true;
                }
            }
        }
    }
    if let Some(blocks) = mobj
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
    {
        for block in blocks {
            if let Some(bobj) = block.as_object() {
                if bobj.get("type").and_then(Value::as_str) == Some("redacted_thinking")
                    && is_truthy(bobj.get("data"))
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn cheap_estimate_text(text: &str) -> i64 {
    if text.is_empty() {
        return 0;
    }

    let mut dense_chars: usize = 0;
    for m in dense_run_re().find_iter(text) {
        let run = m.as_str();
        let mut distinct: HashSet<u8> = HashSet::with_capacity(64);
        for &b in run.as_bytes() {
            distinct.insert(b);
            if distinct.len() >= DENSE_MIN_DISTINCT {
                dense_chars += run.len();
                break;
            }
        }
    }

    let mut total_chars: usize = 0;
    let mut cjk: usize = 0;
    for ch in text.chars() {
        total_chars += 1;
        if ('\u{3000}'..='\u{ffef}').contains(&ch) {
            cjk += 1;
        }
    }

    let other = total_chars.saturating_sub(cjk + dense_chars);
    let other_tokens = if other > 0 { other / 3 + 1 } else { 0 };
    (cjk + dense_chars + other_tokens) as i64
}

pub fn op_iter_message_texts(payload: &Value) -> RpcResult<Value> {
    let messages = payload.get("messages").unwrap_or(&Value::Null);
    let system = payload.get("system").unwrap_or(&Value::Null);
    let tools = payload.get("tools").unwrap_or(&Value::Null);
    Ok(json!(extract_message_texts(messages, system, tools)))
}

pub fn op_count_images(payload: &Value) -> RpcResult<Value> {
    let messages = payload.get("messages").unwrap_or(&Value::Null);
    Ok(json!(count_images(messages)))
}

pub fn op_replays_opaque_reasoning(payload: &Value) -> RpcResult<Value> {
    let message = payload.get("message").unwrap_or(&Value::Null);
    Ok(Value::Bool(replays_opaque_reasoning(message)))
}

pub fn op_cheap_estimate_text(payload: &Value) -> RpcResult<Value> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    Ok(json!(cheap_estimate_text(text)))
}

pub fn op_cheap_estimate(payload: &Value) -> RpcResult<Value> {
    let messages = payload.get("messages").unwrap_or(&Value::Null);
    let system = payload.get("system").unwrap_or(&Value::Null);
    let tools = payload.get("tools").unwrap_or(&Value::Null);
    let text_tokens: i64 = extract_message_texts(messages, system, tools)
        .iter()
        .map(|t| cheap_estimate_text(t))
        .sum();
    let image_tokens = count_images(messages) * IMAGE_TOKENS_DEFAULT;
    Ok(json!(
        text_tokens + image_tokens + STRUCTURAL_OVERHEAD_TOKENS
    ))
}
