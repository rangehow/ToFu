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

// ── Unified stateful RouteFactStore (omissions & headers) ────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RouteFactKind {
    Omissions,
    Headers,
}

pub struct RouteFactStore {
    pub kind: RouteFactKind,
    loaded: bool,
    facts: Map<String, Value>,
}

impl RouteFactStore {
    pub fn new(kind: RouteFactKind) -> Self {
        Self {
            kind,
            loaded: false,
            facts: Map::new(),
        }
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded
    }

    fn ttl_s(&self) -> f64 {
        match self.kind {
            RouteFactKind::Omissions => OMISSION_TTL_S,
            RouteFactKind::Headers => HEADER_TTL_S,
        }
    }

    fn max_routes(&self) -> usize {
        match self.kind {
            RouteFactKind::Omissions => MAX_OMISSION_ROUTES,
            RouteFactKind::Headers => MAX_HEADER_ROUTES,
        }
    }

    fn field_name(&self) -> &'static str {
        match self.kind {
            RouteFactKind::Omissions => "param",
            RouteFactKind::Headers => "header",
        }
    }

    fn valid_item(&self, item: &str) -> bool {
        match self.kind {
            RouteFactKind::Omissions => is_repairable_request_parameter(item),
            RouteFactKind::Headers => !item.is_empty() && safe_generated_header_name(item) == item,
        }
    }

    fn sanitize(&self, raw: Option<&Value>, now: f64) -> (Map<String, Value>, bool) {
        match self.kind {
            RouteFactKind::Omissions => sanitize_route_omissions(raw, now, self.max_routes()),
            RouteFactKind::Headers => sanitize_route_headers(raw, now, self.max_routes()),
        }
    }

    pub fn load_raw(&mut self, raw: Option<&Value>, now: f64) -> (usize, bool, Map<String, Value>) {
        let (cleaned, changed) = self.sanitize(raw, now);
        self.facts = cleaned.clone();
        self.loaded = true;
        (self.facts.len(), changed, cleaned)
    }

    pub fn reset(&mut self) {
        self.loaded = false;
        self.facts.clear();
    }

    pub fn keys_for(&self, route_key: &str, now: f64) -> Vec<String> {
        if route_key.is_empty() {
            return Vec::new();
        }
        let Some(route_facts) = self.facts.get(route_key).and_then(Value::as_object) else {
            return Vec::new();
        };
        let ttl = self.ttl_s();
        let mut keys: Vec<String> = route_facts
            .iter()
            .filter(|(_, fact)| {
                fact.get("last_seen")
                    .and_then(Value::as_f64)
                    .is_some_and(|ls| now - ls <= ttl)
            })
            .map(|(k, _)| k.clone())
            .collect();
        keys.sort();
        keys
    }

    pub fn facts_for(&self, route_key: &str, now: f64) -> Map<String, Value> {
        let mut out = Map::new();
        let Some(route_facts) = self.facts.get(route_key).and_then(Value::as_object) else {
            return out;
        };
        let ttl = self.ttl_s();
        for (k, fact) in route_facts {
            if fact
                .get("last_seen")
                .and_then(Value::as_f64)
                .is_some_and(|ls| now - ls <= ttl)
            {
                out.insert(k.clone(), fact.clone());
            }
        }
        out
    }

    pub fn learn(
        &mut self,
        route_key: &str,
        item: &str,
        error_code: Option<&Value>,
        now: f64,
    ) -> Value {
        if !valid_route_key(route_key) || !self.valid_item(item) {
            return json!({"learned": false, "is_new": false, "code": ""});
        }
        let code = valid_error_code(error_code);
        let ttl = self.ttl_s();
        let mut route_facts = self
            .facts
            .shift_remove(route_key)
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let previous = route_facts.get(item).cloned();
        let is_new = match previous
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|p| p.get("last_seen"))
            .and_then(Value::as_f64)
        {
            None => true,
            Some(prev_ls) => now - prev_ls > ttl,
        };
        let updated = next_fact(previous.as_ref(), self.field_name(), item, &code, now, ttl);
        route_facts.insert(item.to_owned(), updated);
        if self.kind == RouteFactKind::Headers && route_facts.len() > MAX_HEADERS_PER_ROUTE {
            let skip = route_facts.len() - MAX_HEADERS_PER_ROUTE;
            let trimmed: Map<String, Value> = route_facts.into_iter().skip(skip).collect();
            route_facts = trimmed;
        }
        self.facts
            .insert(route_key.to_owned(), Value::Object(route_facts));
        while self.facts.len() > self.max_routes() {
            if let Some(first_key) = self.facts.keys().next().cloned() {
                self.facts.shift_remove(&first_key);
            } else {
                break;
            }
        }
        self.loaded = true;
        json!({
            "learned": true,
            "is_new": is_new,
            "code": code,
        })
    }

    pub fn mutate_persisted(
        &self,
        existing_section: Option<&Value>,
        route_key: &str,
        item: &str,
        error_code: &str,
        now: f64,
    ) -> Map<String, Value> {
        let (mut persisted, _) = self.sanitize(existing_section, now);
        let mut route_facts = persisted
            .shift_remove(route_key)
            .and_then(|v| match v {
                Value::Object(m) => Some(m),
                _ => None,
            })
            .unwrap_or_default();
        let previous = route_facts.get(item).cloned();
        let updated = next_fact(
            previous.as_ref(),
            self.field_name(),
            item,
            error_code,
            now,
            self.ttl_s(),
        );
        route_facts.insert(item.to_owned(), updated);
        if self.kind == RouteFactKind::Headers && route_facts.len() > MAX_HEADERS_PER_ROUTE {
            let skip = route_facts.len() - MAX_HEADERS_PER_ROUTE;
            let trimmed: Map<String, Value> = route_facts.into_iter().skip(skip).collect();
            route_facts = trimmed;
        }
        persisted.insert(route_key.to_owned(), Value::Object(route_facts));
        self.sanitize(Some(&Value::Object(persisted)), now).0
    }

    pub fn merge_stored(&mut self, stored_raw: Option<&Value>, now: f64) {
        let (stored, _) = self.sanitize(stored_raw, now);
        self.facts = merge_newest_facts(&self.facts, &stored, self.max_routes());
        self.loaded = true;
    }
}

pub fn repair_assign_required_headers(
    existing_body_headers: Option<&Map<String, Value>>,
    learned_headers: &[String],
    state_headers: Option<&Map<String, Value>>,
    generated_values: &Map<String, Value>,
) -> Value {
    let mut values = existing_body_headers.cloned().unwrap_or_default();
    let mut state_updates = Map::new();
    let mut requested: Vec<String> = learned_headers.to_vec();
    if let Some(sh) = state_headers {
        for k in sh.keys() {
            if !requested.contains(k) {
                requested.push(k.clone());
            }
        }
    }
    requested.sort();
    requested.dedup();

    let mut needs_uuid: Vec<String> = Vec::new();
    for raw_header in requested {
        let header = safe_generated_header_name(&raw_header);
        if header.is_empty() {
            continue;
        }
        let from_state = state_headers
            .and_then(|s| s.get(&header))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let from_existing = values
            .get(&header)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        let from_gen = generated_values
            .get(&header)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(val) = from_state.or(from_existing).or(from_gen) {
            let owned = val.to_owned();
            values.insert(header.clone(), Value::String(owned.clone()));
            if from_state.is_none() {
                state_updates.insert(header, Value::String(owned));
            }
        } else {
            needs_uuid.push(header);
        }
    }

    json!({
        "values": Value::Object(values),
        "state_updates": Value::Object(state_updates),
        "needs_uuid": needs_uuid,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn repair_apply_facts_plan(
    body_subset: &Map<String, Value>,
    provider_id: &str,
    learned_omissions: &[String],
    state_omitted: &[String],
    learned_headers: &[String],
    state_headers: Option<&Map<String, Value>>,
    state_thinking_withdrawn: bool,
    withdrawn_digests: &[String],
    generated_values: &Map<String, Value>,
) -> Value {
    let route_key = request_fact_route_key(body_subset, provider_id);
    let conv_key = conversation_key(body_subset);

    let mut omitted: Vec<String> = learned_omissions.to_vec();
    for p in state_omitted {
        if !omitted.contains(p) {
            omitted.push(p.clone());
        }
    }
    omitted.sort();
    omitted.dedup();

    let mut working = body_subset.clone();
    let mut removed: Vec<String> = Vec::new();
    for param in &omitted {
        if omit_request_parameter(&mut working, param) {
            removed.push(param.clone());
        }
    }

    let existing_hdrs = body_subset
        .get("_required_request_headers")
        .and_then(Value::as_object);
    let header_res = repair_assign_required_headers(
        existing_hdrs,
        learned_headers,
        state_headers,
        generated_values,
    );

    let withdraw_mode = if state_thinking_withdrawn {
        "all"
    } else if !withdrawn_digests.is_empty() {
        "digests"
    } else {
        "none"
    };

    json!({
        "route_key": route_key,
        "conversation_key": conv_key,
        "body": Value::Object(working),
        "removed": removed,
        "headers": header_res,
        "withdraw_mode": withdraw_mode,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn repair_rejected_plan(
    error_kind: &str,
    param: &str,
    header: &str,
    error_code: &str,
    body_subset: &Map<String, Value>,
    state_omitted: &HashSet<String>,
    state_headers: &Map<String, Value>,
    state_thinking_withdrawn: bool,
    state_route_key: &str,
    state_conversation_key: &str,
    provider_id: &str,
    generated_uuid: &str,
) -> Value {
    match error_kind {
        "UnsupportedRequestParameterError" => {
            if !is_repairable_request_parameter(param) || state_omitted.contains(param) {
                return json!({"repaired": false, "reason": ""});
            }
            let mut working = body_subset.clone();
            if !omit_request_parameter(&mut working, param) {
                return json!({"repaired": false, "reason": ""});
            }
            let rk = if !state_route_key.is_empty() {
                state_route_key.to_owned()
            } else {
                request_fact_route_key(body_subset, provider_id)
            };
            json!({
                "repaired": true,
                "reason": format!("request repair: omit unsupported parameter {param}"),
                "body": Value::Object(working),
                "param": param,
                "route_key": rk,
                "error_code": error_code,
            })
        }
        "MissingRequestHeaderError" => {
            let safe = safe_generated_header_name(header);
            if safe.is_empty() || state_headers.contains_key(&safe) {
                return json!({"repaired": false, "reason": ""});
            }
            let mut headers = body_subset
                .get("_required_request_headers")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            let val = headers
                .get(&safe)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(generated_uuid)
                .to_owned();
            headers.insert(safe.clone(), Value::String(val.clone()));
            let rk = if !state_route_key.is_empty() {
                state_route_key.to_owned()
            } else {
                request_fact_route_key(body_subset, provider_id)
            };
            json!({
                "repaired": true,
                "reason": format!("request repair: add required header {safe}"),
                "header": safe,
                "header_value": val,
                "required_headers": Value::Object(headers),
                "route_key": rk,
                "error_code": error_code,
            })
        }
        "ThinkingBlockBindingError" => {
            if state_thinking_withdrawn {
                return json!({"repaired": false, "reason": ""});
            }
            let ck = if !state_conversation_key.is_empty() {
                state_conversation_key.to_owned()
            } else {
                conversation_key(body_subset)
            };
            json!({
                "repaired": true,
                "reason": "request repair: withdraw bound thinking blocks",
                "conversation_key": ck,
            })
        }
        _ => json!({"repaired": false, "reason": ""}),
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
