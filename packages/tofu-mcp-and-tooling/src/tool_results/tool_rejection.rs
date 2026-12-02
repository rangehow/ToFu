//! Canonical metadata helpers for tool calls refused before execution.

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};

const REJECTION_FIELD: &str = "rejection";
const LEGACY_REJECTION_FIELD: &str = "_rejected";
const LEGACY_RESULT_REJECTION_FIELD: &str = "rejected";
const UNAVAILABLE_TOOL_REJECTION_KIND: &str = "hallucinated";
const KIND_MAX_CHARS: usize = 128;
const TOOL_NAME_MAX_CHARS: usize = 256;
const REASON_MAX_CHARS: usize = 4096;
const SUGGESTION_MAX_ITEMS: usize = 16;

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_owned(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

pub fn rejection_descriptor(source: &Value) -> Option<Map<String, Value>> {
    let obj = source.as_object()?;
    for field in [
        REJECTION_FIELD,
        LEGACY_REJECTION_FIELD,
        LEGACY_RESULT_REJECTION_FIELD,
    ] {
        if let Some(desc) = obj.get(field).and_then(Value::as_object) {
            if desc.get("kind").map(is_truthy).unwrap_or(false) {
                return Some(desc.clone());
            }
        }
    }
    if let Some(res) = obj.get("result") {
        if let Some(desc) = rejection_descriptor(res) {
            return Some(desc);
        }
    }
    if let Some(results) = obj.get("results").and_then(Value::as_array) {
        for item in results {
            if let Some(desc) = rejection_descriptor(item) {
                return Some(desc);
            }
        }
    }
    None
}

pub fn op_rejection_descriptor(payload: &Value) -> RpcResult<Value> {
    let source = payload.get("source").unwrap_or(&Value::Null);
    Ok(rejection_descriptor(source)
        .map(Value::Object)
        .unwrap_or(Value::Null))
}

pub fn op_stamp_rejection(payload: &Value) -> RpcResult<Value> {
    let desc = payload
        .get("descriptor")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::type_error("descriptor must be an object"))?;
    let mut normalized = desc.clone();
    let kind_raw = normalized
        .get("kind")
        .filter(|v| is_truthy(v))
        .map(value_to_py_str)
        .unwrap_or_default();
    let kind = kind_raw.trim().to_owned();
    if kind.is_empty() {
        return Err(RpcError::value_error(
            "tool rejection descriptor requires a non-empty kind",
        ));
    }
    if kind.chars().count() > KIND_MAX_CHARS {
        return Err(RpcError::value_error(
            "tool rejection kind exceeds the wire contract",
        ));
    }
    normalized.insert("kind".to_owned(), Value::String(kind));

    let tool_name = payload
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let has_tool = normalized.get("tool").map(is_truthy).unwrap_or(false)
        || normalized.get("attempted").map(is_truthy).unwrap_or(false);
    if !tool_name.is_empty() && !has_tool {
        normalized.insert("tool".to_owned(), Value::String(tool_name.to_owned()));
    }

    let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
    let has_reason = normalized.get("reason").map(is_truthy).unwrap_or(false);
    if !reason.is_empty() && !has_reason {
        normalized.insert("reason".to_owned(), Value::String(reason.to_owned()));
    }

    for field in ["tool", "attempted"] {
        if let Some(v) = normalized.get(field) {
            if !v.is_null() {
                let s = truncate_chars(&value_to_py_str(v), TOOL_NAME_MAX_CHARS);
                normalized.insert(field.to_owned(), Value::String(s));
            }
        }
    }
    if let Some(v) = normalized.get("reason") {
        if !v.is_null() {
            let s = truncate_chars(&value_to_py_str(v), REASON_MAX_CHARS);
            normalized.insert("reason".to_owned(), Value::String(s));
        }
    }
    if let Some(arr) = normalized.get("suggestions").and_then(Value::as_array) {
        let mut out = Vec::new();
        for item in arr.iter().take(SUGGESTION_MAX_ITEMS) {
            if !item.is_null() {
                out.push(Value::String(truncate_chars(
                    &value_to_py_str(item),
                    TOOL_NAME_MAX_CHARS,
                )));
            }
        }
        normalized.insert("suggestions".to_owned(), Value::Array(out));
    }
    if let Some(r) = payload.get("retryable") {
        if !r.is_null() {
            normalized.insert("retryable".to_owned(), Value::Bool(is_truthy(r)));
        }
    }
    Ok(Value::Object(normalized))
}

pub fn op_rejection_tool_name(payload: &Value) -> RpcResult<Value> {
    let round_entry = payload.get("round_entry").and_then(Value::as_object);
    let descriptor = payload.get("descriptor").and_then(Value::as_object);
    let candidates = [
        descriptor.and_then(|d| d.get("attempted")),
        descriptor.and_then(|d| d.get("tool")),
        round_entry.and_then(|r| r.get("toolName")),
        round_entry.and_then(|r| r.get("tool")),
    ];
    for c in candidates.into_iter().flatten() {
        if is_truthy(c) {
            return Ok(Value::String(value_to_py_str(c)));
        }
    }
    Ok(Value::String(String::new()))
}

pub fn op_rejection_reason(payload: &Value) -> RpcResult<Value> {
    let round_entry = payload.get("round_entry").and_then(Value::as_object);
    let descriptor = payload.get("descriptor").and_then(Value::as_object);
    let candidates = [
        descriptor.and_then(|d| d.get("reason")),
        round_entry.and_then(|r| r.get("toolContent")),
        round_entry.and_then(|r| r.get("content")),
        round_entry.and_then(|r| r.get("detail")),
    ];
    for c in candidates.into_iter().flatten() {
        if let Some(s) = c.as_str() {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return Ok(Value::String(trimmed.to_owned()));
            }
        }
    }
    Ok(Value::String(String::new()))
}

pub fn op_is_unavailable_rejection(payload: &Value) -> RpcResult<Value> {
    let source = payload.get("source").unwrap_or(&Value::Null);
    let is_unavail = rejection_descriptor(source)
        .and_then(|d| {
            d.get("kind")
                .and_then(Value::as_str)
                .map(|k| k == UNAVAILABLE_TOOL_REJECTION_KIND)
        })
        .unwrap_or(false);
    Ok(Value::Bool(is_unavail))
}

pub fn op_terminal_rejection(payload: &Value) -> RpcResult<Value> {
    let rounds = payload
        .get("tool_rounds")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for (idx, candidate) in rounds.iter().enumerate().rev() {
        let Some(obj) = candidate.as_object() else {
            continue;
        };
        let status = obj
            .get("status")
            .filter(|v| is_truthy(v))
            .map(value_to_py_str)
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase();
        let is_terminal = matches!(
            status.as_str(),
            "done"
                | "error"
                | "rejected"
                | "aborted"
                | "unanswerable"
                | "failed"
                | "interrupted"
                | "skipped"
        );
        if !is_terminal {
            continue;
        }
        if status == "rejected" {
            if let Some(desc) = rejection_descriptor(candidate) {
                return Ok(json!({
                    "index": idx,
                    "descriptor": Value::Object(desc),
                }));
            }
        }
        break;
    }
    Ok(json!({"index": Value::Null, "descriptor": Value::Null}))
}
