//! Pure-Rust evidence-driven request repair: route/conversation keys, durable
//! fact sanitization & merging, omission/header application, and thinking-block
//! signature hashing & withdrawal (`lib/llm/request_repair.py`).

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::errors::{repairable_parameter_canonical, safe_generated_header_name};

pub const THINKING_DISPLAY: &str = "thinking.display";
pub const OMISSION_TTL_S: f64 = 7.0 * 24.0 * 3600.0;
pub const MAX_OMISSION_ROUTES: usize = 2_048;
pub const HEADER_TTL_S: f64 = 7.0 * 24.0 * 3600.0;
pub const MAX_HEADER_ROUTES: usize = 2_048;
pub const MAX_HEADERS_PER_ROUTE: usize = 8;
const MAX_ROUTE_KEY_CHARS: usize = 80;
const MAX_FACT_COUNT: i64 = 1_000_000;
const MAX_ERROR_CODE_CHARS: usize = 64;
const CLOCK_SKEW_S: f64 = 300.0;

pub const WITHDRAWN_THINKING_TTL_S: f64 = 7.0 * 24.0 * 3600.0;
pub const MAX_WITHDRAWN_CONVERSATIONS: usize = 1_024;
pub const MAX_WITHDRAWN_DIGESTS_PER_CONVERSATION: usize = 512;
const MAX_CONVERSATION_ID_CHARS: usize = 256;

pub fn parameter_body_keys(param: &str) -> &'static [&'static str] {
    match param {
        "temperature" => &["temperature"],
        "top_p" => &["top_p"],
        "top_k" => &["top_k"],
        "presence_penalty" => &["presence_penalty"],
        "frequency_penalty" => &["frequency_penalty"],
        "stop" => &["stop", "stop_sequences"],
        "seed" => &["seed"],
        "parallel_tool_calls" => &["parallel_tool_calls"],
        "logprobs" => &["logprobs", "top_logprobs"],
        "reasoning_effort" => &["reasoning_effort", "effort"],
        _ => &[],
    }
}

pub fn is_repairable_request_parameter(param: &str) -> bool {
    repairable_parameter_canonical(param) == Some(param)
}

pub fn valid_route_key(route_key: &str) -> bool {
    !route_key.is_empty()
        && route_key == route_key.trim()
        && route_key.chars().count() <= MAX_ROUTE_KEY_CHARS
}

pub fn request_fact_route_key(body: &Map<String, Value>, provider_id: &str) -> String {
    if let Some(rk) = body.get("_route_output_limit_key").and_then(Value::as_str) {
        if !rk.is_empty() {
            return if valid_route_key(rk) {
                rk.to_owned()
            } else {
                String::new()
            };
        }
    }
    let Some(model) = body.get("model").and_then(Value::as_str) else {
        return String::new();
    };
    if model.is_empty() {
        return String::new();
    }
    let provider = body
        .get("_admission_provider_id")
        .and_then(|v| match v {
            Value::Null => None,
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::String(_) => None,
            other => Some(other.to_string()),
        })
        .unwrap_or_else(|| provider_id.to_owned());
    let identity = serde_json::to_string(&json!([provider, model])).unwrap_or_default();
    format!(
        "wire:v1:{}",
        hex::encode(Sha256::digest(identity.as_bytes()))
    )
}

pub fn conversation_key(body: &Map<String, Value>) -> String {
    for (field, prefix) in [("_conv_id", "conv:"), ("_task_id", "task:")] {
        if let Some(val) = body.get(field).and_then(Value::as_str) {
            if !val.is_empty() && val.chars().count() <= MAX_CONVERSATION_ID_CHARS {
                return format!("{prefix}{val}");
            }
        }
    }
    String::new()
}

fn is_timestamp(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    if val.is_boolean() {
        return None;
    }
    let num = val.as_f64()?;
    if num.is_finite() && num > 0.0 {
        Some(num)
    } else {
        None
    }
}

pub fn valid_error_code(code: Option<&Value>) -> String {
    let Some(s) = code.and_then(Value::as_str) else {
        return String::new();
    };
    if !s.is_empty()
        && s.len() <= MAX_ERROR_CODE_CHARS
        && s.is_ascii()
        && s.chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | ':' | '-'))
    {
        s.to_owned()
    } else {
        String::new()
    }
}

fn sanitize_omission_fact(param: &str, fact: &Value, now: f64) -> Option<Value> {
    if !is_repairable_request_parameter(param) {
        return None;
    }
    let obj = fact.as_object()?;
    if obj.get("param").and_then(Value::as_str) != Some(param) {
        return None;
    }
    let first_seen = is_timestamp(obj.get("first_seen"))?;
    let last_seen = is_timestamp(obj.get("last_seen"))?;
    if first_seen > last_seen || last_seen > now + CLOCK_SKEW_S {
        return None;
    }
    if now - last_seen > OMISSION_TTL_S {
        return None;
    }
    let count_val = obj.get("count")?;
    if count_val.is_boolean() {
        return None;
    }
    let count = count_val.as_i64()?;
    if !(1..=MAX_FACT_COUNT).contains(&count) {
        return None;
    }
    Some(json!({
        "param": param,
        "first_seen": first_seen,
        "last_seen": last_seen,
        "count": count,
        "error_code": valid_error_code(obj.get("error_code")),
    }))
}

fn sanitize_header_fact(header: &str, fact: &Value, now: f64) -> Option<Value> {
    if safe_generated_header_name(header) != header || header.is_empty() {
        return None;
    }
    let obj = fact.as_object()?;
    if obj.get("header").and_then(Value::as_str) != Some(header) {
        return None;
    }
    let first_seen = is_timestamp(obj.get("first_seen"))?;
    let last_seen = is_timestamp(obj.get("last_seen"))?;
    if first_seen > last_seen || last_seen > now + CLOCK_SKEW_S {
        return None;
    }
    if now - last_seen > HEADER_TTL_S {
        return None;
    }
    let count_val = obj.get("count")?;
    if count_val.is_boolean() {
        return None;
    }
    let count = count_val.as_i64()?;
    if !(1..=MAX_FACT_COUNT).contains(&count) {
        return None;
    }
    Some(json!({
        "header": header,
        "first_seen": first_seen,
        "last_seen": last_seen,
        "count": count,
        "error_code": valid_error_code(obj.get("error_code")),
    }))
}

pub fn keep_newest_routes(facts: Map<String, Value>, max_routes: usize) -> Map<String, Value> {
    if facts.len() <= max_routes {
        return facts;
    }
    let mut entries: Vec<(f64, String, Value)> = facts
        .into_iter()
        .map(|(rk, rf)| {
            let max_ls = rf
                .as_object()
                .map(|m| {
                    m.values()
                        .filter_map(|f| f.get("last_seen").and_then(Value::as_f64))
                        .fold(f64::NEG_INFINITY, f64::max)
                })
                .unwrap_or(f64::NEG_INFINITY);
            (max_ls, rk, rf)
        })
        .collect();
    entries.sort_by(|a, b| a.0.total_cmp(&b.0));
    let skip = entries.len().saturating_sub(max_routes);
    let mut out = Map::new();
    for (_, rk, rf) in entries.into_iter().skip(skip) {
        out.insert(rk, rf);
    }
    out
}

fn json_semantically_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            x == y || (x.as_f64().is_some() && x.as_f64() == y.as_f64())
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(i, j)| json_semantically_equal(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, vx)| y.get(k).is_some_and(|vy| json_semantically_equal(vx, vy)))
        }
        _ => false,
    }
}

pub fn sanitize_route_omissions(
    raw: Option<&Value>,
    now: f64,
    max_routes: usize,
) -> (Map<String, Value>, bool) {
    let mut cleaned = Map::new();
    if let Some(source) = raw.and_then(Value::as_object) {
        for (rk, facts) in source {
            if !valid_route_key(rk) {
                continue;
            }
            let Some(facts_map) = facts.as_object() else {
                continue;
            };
            let mut kept = Map::new();
            for (param, fact) in facts_map {
                if let Some(valid) = sanitize_omission_fact(param, fact, now) {
                    kept.insert(param.clone(), valid);
                }
            }
            if !kept.is_empty() {
                cleaned.insert(rk.clone(), Value::Object(kept));
            }
        }
    }
    let cleaned = keep_newest_routes(cleaned, max_routes);
    let changed = match raw {
        None | Some(Value::Null) => false,
        Some(other) if !other.is_object() => true,
        Some(other) => !json_semantically_equal(&Value::Object(cleaned.clone()), other),
    };
    (cleaned, changed)
}

pub fn sanitize_route_headers(
    raw: Option<&Value>,
    now: f64,
    max_routes: usize,
) -> (Map<String, Value>, bool) {
    let mut cleaned = Map::new();
    if let Some(source) = raw.and_then(Value::as_object) {
        for (rk, facts) in source {
            if !valid_route_key(rk) {
                continue;
            }
            let Some(facts_map) = facts.as_object() else {
                continue;
            };
            let mut kept = Map::new();
            for (header, fact) in facts_map {
                if kept.len() >= MAX_HEADERS_PER_ROUTE {
                    break;
                }
                if let Some(valid) = sanitize_header_fact(header, fact, now) {
                    kept.insert(header.clone(), valid);
                }
            }
            if !kept.is_empty() {
                cleaned.insert(rk.clone(), Value::Object(kept));
            }
        }
    }
    let cleaned = keep_newest_routes(cleaned, max_routes);
    let changed = match raw {
        None | Some(Value::Null) => false,
        Some(other) if !other.is_object() => true,
        Some(other) => !json_semantically_equal(&Value::Object(cleaned.clone()), other),
    };
    (cleaned, changed)
}

pub fn merge_newest_facts(
    live: &Map<String, Value>,
    stored: &Map<String, Value>,
    max_routes: usize,
) -> Map<String, Value> {
    let mut merged = Map::new();
    for (rk, rf) in live {
        if let Some(m) = rf.as_object() {
            merged.insert(rk.clone(), Value::Object(m.clone()));
        }
    }
    for (rk, rf) in stored {
        let Some(stored_facts) = rf.as_object() else {
            continue;
        };
        let entry = merged
            .entry(rk.clone())
            .or_insert_with(|| Value::Object(Map::new()));
        let Some(route_facts) = entry.as_object_mut() else {
            continue;
        };
        for (key, fact) in stored_facts {
            let new_ls = fact.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0);
            let new_cnt = fact.get("count").and_then(Value::as_i64).unwrap_or(0);
            let replace = match route_facts.get(key) {
                None => true,
                Some(cur) => {
                    let cur_ls = cur.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0);
                    let cur_cnt = cur.get("count").and_then(Value::as_i64).unwrap_or(0);
                    (new_ls > cur_ls) || (new_ls == cur_ls && new_cnt > cur_cnt)
                }
            };
            if replace {
                route_facts.insert(key.clone(), fact.clone());
            }
        }
    }
    keep_newest_routes(merged, max_routes)
}

pub fn next_fact(
    previous: Option<&Value>,
    field_name: &str,
    field_val: &str,
    error_code: &str,
    now: f64,
    ttl_s: f64,
) -> Value {
    if let Some(prev) = previous.and_then(Value::as_object) {
        let prev_ls = prev.get("last_seen").and_then(Value::as_f64).unwrap_or(0.0);
        if now - prev_ls <= ttl_s {
            let prev_fs = prev
                .get("first_seen")
                .and_then(Value::as_f64)
                .unwrap_or(now);
            let prev_cnt = prev.get("count").and_then(Value::as_i64).unwrap_or(0);
            let prev_code = prev.get("error_code").and_then(Value::as_str).unwrap_or("");
            let code = if error_code.is_empty() {
                prev_code
            } else {
                error_code
            };
            let mut out = Map::new();
            out.insert(field_name.to_owned(), Value::String(field_val.to_owned()));
            out.insert("first_seen".into(), json!(prev_fs));
            out.insert("last_seen".into(), json!(now.max(prev_ls)));
            out.insert("count".into(), json!((prev_cnt + 1).min(MAX_FACT_COUNT)));
            out.insert("error_code".into(), Value::String(code.to_owned()));
            return Value::Object(out);
        }
    }
    let mut out = Map::new();
    out.insert(field_name.to_owned(), Value::String(field_val.to_owned()));
    out.insert("first_seen".into(), json!(now));
    out.insert("last_seen".into(), json!(now));
    out.insert("count".into(), json!(1));
    out.insert("error_code".into(), Value::String(error_code.to_owned()));
    Value::Object(out)
}

// ── Thinking-block signature hashing & withdrawal ────────────────────────

fn sha256_hex_opt(v: Option<&Value>) -> Option<String> {
    let s = v.and_then(Value::as_str)?;
    if s.is_empty() {
        return None;
    }
    Some(hex::encode(Sha256::digest(s.as_bytes())))
}

fn block_digest_hex(block: &Map<String, Value>) -> Option<String> {
    if block.get("type").and_then(Value::as_str) == Some("redacted_thinking") {
        sha256_hex_opt(block.get("data"))
    } else {
        sha256_hex_opt(block.get("signature"))
    }
}

fn is_thinking_block_type(t: Option<&str>) -> bool {
    matches!(t, Some("thinking" | "redacted_thinking"))
}

const THINKING_MESSAGE_FIELDS: &[&str] = &[
    "thinking_signature",
    "reasoning_content",
    "reasoning_details",
];

fn withdraw_signed_thinking(
    message: &Map<String, Value>,
    withdrawn: &HashSet<String>,
    preserve_plain_reasoning: bool,
) -> (Option<Map<String, Value>>, Vec<String>) {
    let mut removed: Vec<String> = Vec::new();
    let mut replacement = message.clone();
    if let Some(blocks) = message
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
    {
        let mut kept_blocks: Vec<Value> = Vec::with_capacity(blocks.len());
        for block in blocks {
            if let Some(bobj) = block.as_object() {
                if is_thinking_block_type(bobj.get("type").and_then(Value::as_str)) {
                    if let Some(d) = block_digest_hex(bobj) {
                        if withdrawn.contains(&d) {
                            removed.push(d);
                            continue;
                        }
                    }
                }
            }
            kept_blocks.push(block.clone());
        }
        if kept_blocks.len() != blocks.len() {
            if kept_blocks.is_empty() {
                replacement.remove("_anthropic_content_blocks");
            } else {
                replacement.insert(
                    "_anthropic_content_blocks".into(),
                    Value::Array(kept_blocks),
                );
            }
        }
    }

    let mut bound = withdrawn.clone();
    if let Some(sig_d) = sha256_hex_opt(message.get("thinking_signature")) {
        if !removed.is_empty() || bound.contains(&sig_d) {
            replacement.remove("thinking_signature");
            removed.push(sig_d.clone());
            bound.insert(sig_d);
        }
    }

    if let Some(details) = message.get("reasoning_details").and_then(Value::as_array) {
        let kept_details: Vec<Value> = details
            .iter()
            .filter(|detail| {
                !detail
                    .as_object()
                    .and_then(block_digest_hex)
                    .is_some_and(|d| bound.contains(&d))
            })
            .cloned()
            .collect();
        if kept_details.len() != details.len() {
            if kept_details.is_empty() {
                replacement.remove("reasoning_details");
            } else {
                replacement.insert("reasoning_details".into(), Value::Array(kept_details));
            }
            if !preserve_plain_reasoning {
                replacement.remove("reasoning_content");
            }
        }
    }

    if Value::Object(replacement.clone()) == Value::Object(message.clone()) {
        (None, Vec::new())
    } else {
        (Some(replacement), removed)
    }
}

pub fn withdraw_message_thinking(
    message: &Value,
    withdrawn: Option<&HashSet<String>>,
    preserve_plain_reasoning: bool,
) -> (Option<Value>, Vec<String>) {
    let Some(msg) = message.as_object() else {
        return (None, Vec::new());
    };
    if msg.get("role").and_then(Value::as_str) != Some("assistant") {
        return (None, Vec::new());
    }
    if let Some(set) = withdrawn {
        let (rep, rem) = withdraw_signed_thinking(msg, set, preserve_plain_reasoning);
        return (rep.map(Value::Object), rem);
    }

    let mut removed: Vec<String> = Vec::new();
    let mut blocks_changed = false;
    let mut kept_blocks: Vec<Value> = Vec::new();
    if let Some(blocks) = msg
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
    {
        for block in blocks {
            if let Some(bobj) = block.as_object() {
                if is_thinking_block_type(bobj.get("type").and_then(Value::as_str)) {
                    if let Some(d) = block_digest_hex(bobj) {
                        removed.push(d);
                    }
                    blocks_changed = true;
                    continue;
                }
            }
            kept_blocks.push(block.clone());
        }
    }

    let sig_digest = sha256_hex_opt(msg.get("thinking_signature"));
    let withdraw_fields = THINKING_MESSAGE_FIELDS.iter().any(|f| msg.contains_key(*f));
    if !(withdraw_fields || blocks_changed) {
        return (None, Vec::new());
    }

    let mut replacement = msg.clone();
    if withdraw_fields {
        for f in THINKING_MESSAGE_FIELDS {
            replacement.remove(*f);
        }
        if let Some(sd) = sig_digest {
            removed.push(sd);
        }
        if let Some(details) = msg.get("reasoning_details").and_then(Value::as_array) {
            for detail in details {
                if let Some(dobj) = detail.as_object() {
                    if let Some(d) = block_digest_hex(dobj) {
                        removed.push(d);
                    }
                }
            }
        }
    }
    if blocks_changed {
        if kept_blocks.is_empty() {
            replacement.remove("_anthropic_content_blocks");
        } else {
            replacement.insert(
                "_anthropic_content_blocks".into(),
                Value::Array(kept_blocks),
            );
        }
    }
    (Some(Value::Object(replacement)), removed)
}

pub fn withdraw_thinking_messages(
    messages: &[Value],
    withdrawn: Option<&HashSet<String>>,
    preserve_plain_reasoning: bool,
) -> Value {
    let mut out = messages.to_vec();
    let mut changed: usize = 0;
    let mut digests: Vec<String> = Vec::new();
    for (idx, msg) in messages.iter().enumerate() {
        let (rep, rem) = withdraw_message_thinking(msg, withdrawn, preserve_plain_reasoning);
        if let Some(r) = rep {
            out[idx] = r;
            changed += 1;
            digests.extend(rem);
        }
    }
    json!({
        "changed": changed,
        "messages": out,
        "digests": digests,
    })
}

pub fn omit_request_parameter(body: &mut Map<String, Value>, param: &str) -> bool {
    if param == THINKING_DISPLAY {
        let Some(thinking) = body.get("thinking").and_then(Value::as_object) else {
            return false;
        };
        if !thinking.contains_key("display") {
            return false;
        }
        let mut next = thinking.clone();
        next.remove("display");
        body.insert("thinking".into(), Value::Object(next));
        return true;
    }
    let keys = parameter_body_keys(param);
    let mut changed = false;
    for &k in keys {
        if body.remove(k).is_some() {
            changed = true;
        }
    }
    changed
}

pub fn merge_required_request_headers(
    headers: &Map<String, Value>,
    required: &Map<String, Value>,
) -> Map<String, Value> {
    let mut out = headers.clone();
    let mut present: HashSet<String> = headers.keys().map(|k| k.to_lowercase()).collect();
    for (name, val) in required {
        let Some(v) = val.as_str() else {
            continue;
        };
        if v.is_empty() {
            continue;
        }
        let lower = name.to_lowercase();
        if present.contains(&lower) {
            continue;
        }
        out.insert(name.clone(), Value::String(v.to_owned()));
        present.insert(lower);
    }
    out
}

/// Process-local LRU+TTL store of withdrawn thinking digests per conversation.
#[derive(Default)]
pub struct WithdrawnThinkingStore {
    order: Vec<String>,
    entries: HashMap<String, (f64, Vec<String>)>,
}

impl WithdrawnThinkingStore {
    pub fn clear(&mut self) {
        self.order.clear();
        self.entries.clear();
    }

    pub fn remember(&mut self, conversation: &str, digests: &[String], now: f64) {
        if conversation.is_empty() || digests.is_empty() {
            return;
        }
        self.order.retain(|k| k != conversation);
        let mut known = match self.entries.remove(conversation) {
            Some((ts, prev)) if now - ts <= WITHDRAWN_THINKING_TTL_S => prev,
            _ => Vec::new(),
        };
        for d in digests {
            known.retain(|x| x != d);
            known.push(d.clone());
        }
        if known.len() > MAX_WITHDRAWN_DIGESTS_PER_CONVERSATION {
            let drop_n = known.len() - MAX_WITHDRAWN_DIGESTS_PER_CONVERSATION;
            known.drain(..drop_n);
        }
        self.order.push(conversation.to_owned());
        self.entries.insert(conversation.to_owned(), (now, known));
        while self.order.len() > MAX_WITHDRAWN_CONVERSATIONS {
            let oldest = self.order.remove(0);
            self.entries.remove(&oldest);
        }
    }

    pub fn digests(&mut self, conversation: &str, now: f64) -> Vec<String> {
        if conversation.is_empty() || self.entries.is_empty() {
            return Vec::new();
        }
        let Some((ts, list)) = self.entries.get(conversation).cloned() else {
            return Vec::new();
        };
        if now - ts > WITHDRAWN_THINKING_TTL_S {
            self.entries.remove(conversation);
            self.order.retain(|k| k != conversation);
            return Vec::new();
        }
        self.entries
            .insert(conversation.to_owned(), (now, list.clone()));
        self.order.retain(|k| k != conversation);
        self.order.push(conversation.to_owned());
        list
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_route_key_and_withdrawal() {
        let body = json!({"model": "gpt-5", "_admission_provider_id": "p1"});
        let rk = request_fact_route_key(body.as_object().unwrap(), "");
        assert!(rk.starts_with("wire:v1:"));

        let mut store = WithdrawnThinkingStore::default();
        let msgs = vec![json!({
            "role": "assistant",
            "content": "hi",
            "reasoning_content": "thought",
            "thinking_signature": "sig1",
            "_anthropic_content_blocks": [
                {"type": "thinking", "thinking": "thought", "signature": "sig1"},
                {"type": "text", "text": "hi"}
            ]
        })];
        let res = withdraw_thinking_messages(&msgs, None, false);
        assert_eq!(res["changed"], 1);
        let digests: Vec<String> = res["digests"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_owned())
            .collect();
        store.remember("conv:1", &digests, 1000.0);
        assert!(!store.digests("conv:1", 1010.0).is_empty());
        assert!(store
            .digests("conv:1", 1010.0 + WITHDRAWN_THINKING_TTL_S + 1.0)
            .is_empty());
    }
}
