//! Gateway keyword sanitization (`lib/llm_sanitize/_gateway.py`).

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::lineage::{replace_spans_in_place, SPAN_FIELD};

pub const ZWSP: char = '\u{200b}';

pub const DEFAULT_BLOCKED_TERMS: &[&str] = &["习主席", "江主席", "赵总理", "FLG", "QNS"];

/// Insert a zero-width space after the first character of `term`.
pub fn invisible_break(term: &str) -> String {
    let mut chars = term.chars();
    let Some(first) = chars.next() else {
        return String::new();
    };
    let rest = chars.as_str();
    if rest.is_empty() {
        return term.to_owned();
    }
    let mut out = String::with_capacity(term.len() + ZWSP.len_utf8());
    out.push(first);
    out.push(ZWSP);
    out.push_str(rest);
    out
}

/// Default `blocked -> ZWSP-broken` map matching `_GATEWAY_BLOCKED_TERMS`.
pub fn default_gateway_terms_pairs() -> Vec<(String, String)> {
    DEFAULT_BLOCKED_TERMS
        .iter()
        .map(|&t| (t.to_owned(), invisible_break(t)))
        .collect()
}

pub fn default_gateway_terms_map() -> Map<String, Value> {
    let mut map = Map::new();
    for (k, v) in default_gateway_terms_pairs() {
        map.insert(k, Value::String(v));
    }
    map
}

fn extract_terms(payload: &Value) -> Vec<(String, String)> {
    if let Some(obj) = payload.get("terms").and_then(Value::as_object) {
        return obj
            .iter()
            .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_owned())))
            .collect();
    }
    default_gateway_terms_pairs()
}

/// Apply gateway blocked-term replacements and update optional lineage spans.
pub fn replace_gateway_terms(
    text: &str,
    terms: &[(String, String)],
    mut spans: Option<&mut Vec<Value>>,
    part: usize,
) -> (String, Vec<String>) {
    let mut current = text.to_owned();
    let mut replaced: Vec<String> = Vec::new();
    for (blocked, safe) in terms {
        if blocked == safe || blocked.is_empty() {
            continue;
        }
        if current.contains(blocked.as_str()) {
            if let Some(span_list) = spans.as_mut() {
                replace_spans_in_place(span_list.as_mut_slice(), part, &current, blocked, safe);
            }
            current = current.replace(blocked.as_str(), safe.as_str());
            replaced.push(format!("{blocked}→{safe}"));
        }
    }
    (current, replaced)
}

/// Apply gateway keyword sanitization across a message list.
pub fn sanitize_messages(
    messages: &[Value],
    terms: &[(String, String)],
) -> (Vec<Value>, Vec<Vec<String>>) {
    let mut out = Vec::with_capacity(messages.len());
    let mut all_replaced: Vec<Vec<String>> = Vec::new();
    for msg in messages {
        let Some(obj) = msg.as_object() else {
            out.push(msg.clone());
            continue;
        };
        let mut updated = obj.clone();
        let mut spans: Option<Vec<Value>> = updated
            .get(SPAN_FIELD)
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .cloned();
        if let Some(Value::String(content)) = obj.get("content") {
            if !content.is_empty() {
                let (new_text, replaced) = replace_gateway_terms(content, terms, spans.as_mut(), 0);
                if !replaced.is_empty() {
                    all_replaced.push(replaced);
                }
                updated.insert("content".to_owned(), Value::String(new_text));
            }
        } else if let Some(Value::Array(blocks)) = obj.get("content") {
            let mut new_blocks = Vec::with_capacity(blocks.len());
            for (part, block) in blocks.iter().enumerate() {
                if let Some(bobj) = block
                    .as_object()
                    .filter(|o| o.get("type").and_then(Value::as_str) == Some("text"))
                {
                    let mut nb = bobj.clone();
                    let text = bobj.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.is_empty() {
                        let (new_text, replaced) =
                            replace_gateway_terms(text, terms, spans.as_mut(), part);
                        if !replaced.is_empty() {
                            all_replaced.push(replaced);
                        }
                        nb.insert("text".to_owned(), Value::String(new_text));
                    } else if bobj.contains_key("text") {
                        nb.insert("text".to_owned(), bobj["text"].clone());
                    } else {
                        nb.insert("text".to_owned(), Value::String(String::new()));
                    }
                    new_blocks.push(Value::Object(nb));
                    continue;
                }
                new_blocks.push(block.clone());
            }
            updated.insert("content".to_owned(), Value::Array(new_blocks));
        }
        if let Some(updated_spans) = spans {
            updated.insert(SPAN_FIELD.to_owned(), Value::Array(updated_spans));
        }
        out.push(Value::Object(updated));
    }
    (out, all_replaced)
}

pub fn op_invisible_break(payload: &Value) -> CoreUtilsResult<Value> {
    let term = payload
        .get("term")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("term must be a str"))?;
    Ok(Value::String(invisible_break(term)))
}

pub fn op_gateway_blocked_terms(_payload: &Value) -> CoreUtilsResult<Value> {
    Ok(Value::Object(default_gateway_terms_map()))
}

pub fn op_replace_gateway_terms(payload: &Value) -> CoreUtilsResult<Value> {
    let text = payload
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::type_error("text must be a str"))?;
    let terms = extract_terms(payload);
    let part = payload.get("part").and_then(Value::as_u64).unwrap_or(0) as usize;
    let mut spans = payload
        .get("spans")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .cloned();
    let (sanitized, replaced) = replace_gateway_terms(text, &terms, spans.as_mut(), part);
    Ok(json!({
        "text": sanitized,
        "replaced": replaced,
        "spans": spans,
    }))
}

pub fn op_sanitize_messages(payload: &Value) -> CoreUtilsResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::type_error("messages must be a list"))?;
    let terms = extract_terms(payload);
    let (sanitized, replaced_batches) = sanitize_messages(messages, &terms);
    Ok(json!({
        "messages": sanitized,
        "replaced_batches": replaced_batches,
    }))
}
