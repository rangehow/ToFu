//! Pure-Rust wire utilities:
//! - Canonical wire key ordering (`body/_canonical_wire.py`)
//! - Model-specific message tweaks (`body/_model_tweaks.py`)
//! - Completion context-window clamp math (`body/_clamp.py`)
//! - Prompt-cache affinity & exchange validation (`cache_affinity.py`, `cache_exchange.py`)
//! - Route feature resolution (`route_features.py`)
//! - Gateway Anthropic system shape (`gateway_shape.py`)
//! - Request prefix comparison (`request_prefix.py`)
//! - Terminal tool text classification (`terminal_tool_text.py`)
//! - Secret-free wire parameter receipts (`request_receipt.py`)

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

// ── Canonical wire key ordering ──────────────────────────────────────────

const MESSAGE_KEY_ORDER: &[&str] = &[
    "role",
    "content",
    "reasoning_content",
    "thinking_signature",
    "reasoning_details",
    "tool_calls",
    "tool_call_id",
    "name",
    "extra_content",
];
const TOOLCALL_KEY_ORDER: &[&str] = &["id", "type", "function", "extra_content"];
const FUNCTION_KEY_ORDER: &[&str] = &["name", "arguments"];
const REASONING_DETAIL_KEY_ORDER: &[&str] = &["type", "thinking", "signature"];

fn reorder_map(map: &Map<String, Value>, order: &[&str]) -> Map<String, Value> {
    let mut out = Map::with_capacity(map.len());
    for &k in order {
        if let Some(v) = map.get(k) {
            out.insert(k.to_owned(), v.clone());
        }
    }
    let mut extra_keys: Vec<&String> = map.keys().filter(|k| !out.contains_key(*k)).collect();
    extra_keys.sort();
    for k in extra_keys {
        if let Some(v) = map.get(k) {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

pub fn canonicalize_message_order(msg: &Value) -> Value {
    let Some(map) = msg.as_object() else {
        return msg.clone();
    };
    let mut working = map.clone();
    if let Some(rd) = working.get("reasoning_details").and_then(Value::as_array) {
        let new_rd: Vec<Value> = rd
            .iter()
            .map(|b| match b.as_object() {
                Some(bm) => Value::Object(reorder_map(bm, REASONING_DETAIL_KEY_ORDER)),
                None => b.clone(),
            })
            .collect();
        working.insert("reasoning_details".into(), Value::Array(new_rd));
    }
    let new_tcs = working
        .get("tool_calls")
        .and_then(Value::as_array)
        .map(|tcs| {
            tcs.iter()
                .map(|tc| match tc.as_object() {
                    Some(tcm) => {
                        let mut tc2 = reorder_map(tcm, TOOLCALL_KEY_ORDER);
                        if let Some(fn_map) = tc2.get("function").and_then(Value::as_object) {
                            let fn2 = reorder_map(fn_map, FUNCTION_KEY_ORDER);
                            tc2.insert("function".into(), Value::Object(fn2));
                        }
                        Value::Object(tc2)
                    }
                    None => tc.clone(),
                })
                .collect::<Vec<Value>>()
        });
    let mut out = reorder_map(&working, MESSAGE_KEY_ORDER);
    if let Some(tcs) = new_tcs {
        out.insert("tool_calls".into(), Value::Array(tcs));
    }
    Value::Object(out)
}

pub fn canonicalize_messages(messages: &[Value]) -> Vec<Value> {
    messages.iter().map(canonicalize_message_order).collect()
}

// ── Model-specific message tweaks ────────────────────────────────────────

pub const CLAUDE_PREFILL_SENTINEL: &str = "[Your previous response for context]:";
pub const GEMINI_SKIP_SIGNATURE: &str = "skip_thought_signature_validator";

fn assistant_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for part in parts {
                if let Some(obj) = part.as_object() {
                    if obj.get("type").and_then(Value::as_str) == Some("text") {
                        if let Some(t) = obj.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                }
            }
            out
        }
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

pub fn strip_trailing_assistant_for_claude(messages: &[Value]) -> Value {
    if messages.is_empty() {
        return json!({
            "changed": false,
            "stripped": 0,
            "messages": [],
            "final_last_role": "empty",
        });
    }
    let mut stripped: usize = 0;
    let mut end = messages.len();
    let mut converted: Option<Value> = None;
    let mut events: Vec<Value> = Vec::new();

    while end > 0 {
        let last = &messages[end - 1];
        let Some(last_obj) = last.as_object() else {
            break;
        };
        if last_obj.get("role").and_then(Value::as_str) != Some("assistant") {
            break;
        }
        let content = assistant_text(last_obj.get("content"));
        let tc_len = last_obj
            .get("tool_calls")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let has_tool_calls = tc_len > 0;
        if has_tool_calls {
            events.push(json!({
                "kind": "orphan_tool_calls",
                "content_chars": content.chars().count(),
                "tool_calls": tc_len,
            }));
            end -= 1;
            stripped += 1;
            continue;
        }
        if content.trim().is_empty() {
            events.push(json!({"kind": "empty"}));
            end -= 1;
            stripped += 1;
            continue;
        }
        events.push(json!({
            "kind": "convert",
            "content_chars": content.chars().count(),
        }));
        converted = Some(json!({
            "role": "user",
            "content": format!("{CLAUDE_PREFILL_SENTINEL}\n{content}"),
        }));
        stripped += 1;
        break;
    }

    if stripped == 0 {
        return json!({
            "changed": false,
            "stripped": 0,
            "events": events,
        });
    }
    let mut result: Vec<Value> = messages[..end].to_vec();
    if let Some(conv) = converted {
        if let Some(slot) = result.last_mut() {
            *slot = conv;
        }
    }
    let final_last_role = result
        .last()
        .and_then(Value::as_object)
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .unwrap_or("empty")
        .to_owned();
    json!({
        "changed": true,
        "stripped": stripped,
        "messages": result,
        "final_last_role": final_last_role,
        "events": events,
    })
}

pub fn inject_claude_reasoning_details(messages: &[Value]) -> Value {
    let mut out = messages.to_vec();
    let mut patched: usize = 0;
    let mut stripped: usize = 0;
    let mut latest_stripped = false;
    let latest_assistant = out
        .iter()
        .enumerate()
        .rev()
        .find(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("assistant")
        })
        .map(|(i, _)| i);

    for (index, msg) in out.iter_mut().enumerate() {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let has_rd = match obj.get("reasoning_details") {
            Some(Value::Array(a)) => !a.is_empty(),
            Some(Value::Object(m)) => !m.is_empty(),
            Some(Value::String(s)) => !s.is_empty(),
            Some(Value::Bool(b)) => *b,
            _ => false,
        };
        if has_rd {
            continue;
        }
        let th_text = obj
            .get("reasoning_content")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if th_text.is_empty() {
            continue;
        }
        let th_sig = obj
            .get("thinking_signature")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if !th_sig.is_empty() {
            obj.insert(
                "reasoning_details".into(),
                json!([{
                    "type": "thinking",
                    "thinking": th_text,
                    "signature": th_sig,
                }]),
            );
            patched += 1;
        } else {
            obj.remove("reasoning_content");
            stripped += 1;
            if Some(index) == latest_assistant {
                latest_stripped = true;
            }
        }
    }

    json!({
        "messages": out,
        "patched": patched,
        "stripped": stripped,
        "latest_stripped": latest_stripped,
    })
}

pub fn inject_gemini_thought_signatures(messages: &[Value]) -> Value {
    let mut out = messages.to_vec();
    let mut patched: usize = 0;

    for msg in &mut out {
        let Some(obj) = msg.as_object_mut() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(tcs) = obj.get_mut("tool_calls").and_then(Value::as_array_mut) else {
            continue;
        };
        if tcs.is_empty() {
            continue;
        }
        let Some(first_tc) = tcs[0].as_object_mut() else {
            continue;
        };
        let has_real_sig = first_tc
            .get("extra_content")
            .and_then(Value::as_object)
            .and_then(|ec| ec.get("google"))
            .and_then(Value::as_object)
            .and_then(|g| g.get("thought_signature"))
            .is_some_and(|v| match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::String(s) => !s.is_empty(),
                _ => true,
            });
        if has_real_sig {
            continue;
        }
        let mut ec = first_tc
            .get("extra_content")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let mut google = ec
            .get("google")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        google.insert(
            "thought_signature".into(),
            Value::String(GEMINI_SKIP_SIGNATURE.to_owned()),
        );
        ec.insert("google".into(), Value::Object(google));
        first_tc.insert("extra_content".into(), Value::Object(ec));
        patched += 1;
    }

    json!({
        "changed": patched > 0,
        "patched": patched,
        "messages": out,
    })
}

// ── Context-window completion clamp math ─────────────────────────────────

pub const COMPLETION_INPUT_MARGIN: f64 = 0.10;
pub const COMPLETION_MIN_FLOOR: i64 = 1024;

pub fn clamp_completion_tokens(window: i64, input_tokens: i64, max_tokens: i64) -> Value {
    if window <= 0 || max_tokens <= 0 {
        return json!({
            "new_max": max_tokens,
            "clamped": false,
            "squeezed": false,
            "reserved_input": 0,
        });
    }
    let reserved_input = ((input_tokens as f64) * (1.0 + COMPLETION_INPUT_MARGIN)) as i64 + 512;
    let room = window - reserved_input;
    if room < max_tokens {
        let new_max = room.max(COMPLETION_MIN_FLOOR);
        let clamped = new_max < max_tokens;
        let squeezed = clamped && new_max <= COMPLETION_MIN_FLOOR * 8;
        json!({
            "new_max": new_max,
            "clamped": clamped,
            "squeezed": squeezed,
            "reserved_input": reserved_input,
        })
    } else {
        json!({
            "new_max": max_tokens,
            "clamped": false,
            "squeezed": false,
            "reserved_input": reserved_input,
        })
    }
}

// ── Cache affinity ───────────────────────────────────────────────────────

pub const CACHE_AFFINITY_HEADER_CARRIERS: &[(&str, &str)] = &[
    ("cache_affinity_mt_session_id", "Mt-Session-Id"),
    ("cache_affinity_opencode_session", "x-opencode-session"),
];
const CACHE_DOMAIN_CARRIERS: &[&str] = &["mt-session-id"];

pub fn cache_affinity_key_from_scope(scope: &str) -> String {
    if scope.is_empty() {
        return String::new();
    }
    let mut hasher = Sha256::new();
    hasher.update(b"tofu-responses-cache:");
    hasher.update(scope.as_bytes());
    let digest = hasher.finalize();
    let mut b = [0u8; 16];
    b.copy_from_slice(&digest[..16]);
    // RFC 4122 UUID version 5 (matches Python uuid.UUID(bytes=digest, version=5))
    b[6] = (b[6] & 0x0f) | 0x50;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]
    )
}

pub fn affinity_lineage_digest(key: &str) -> String {
    if key.is_empty() {
        return String::new();
    }
    let hex_str = hex::encode(Sha256::digest(key.as_bytes()));
    hex_str[..12].to_owned()
}

pub fn affinity_selects_cache_domain(evidence: &str) -> bool {
    if evidence.is_empty() {
        return false;
    }
    let head = evidence.split('@').next().unwrap_or("");
    head.split(',')
        .any(|slot| CACHE_DOMAIN_CARRIERS.contains(&slot.to_lowercase().as_str()))
}

pub fn cache_affinity_evidence(
    key: &str,
    headers: &Map<String, Value>,
    prompt_cache_key: Option<&str>,
) -> String {
    if key.is_empty() {
        return String::new();
    }
    let mut slots: Vec<String> = headers
        .iter()
        .filter(|(_, v)| v.as_str() == Some(key))
        .map(|(k, _)| k.clone())
        .collect();
    slots.sort();
    if prompt_cache_key == Some(key) {
        slots.push("prompt_cache_key".to_owned());
    }
    if slots.is_empty() {
        return String::new();
    }
    format!("{}@{}", slots.join(","), affinity_lineage_digest(key))
}

// ── Cache exchange log sanitization ──────────────────────────────────────

const FULL_REASONS: &[&str] = &[
    "no_checkpoint",
    "request_fields_changed",
    "input_not_list",
    "history_shortened",
    "history_changed",
    "previous_output_changed",
    "empty_delta",
    "non_application_delta",
    "provider_reconnect",
];
const FRAME_TRANSPORTS: &[&str] = &["http", "sse", "websocket", "native"];
const FRAME_KINDS: &[&str] = &["full", "incremental", "reset"];
const FRAME_CONTENT_ENCODINGS: &[&str] = &["", "zstd", "gzip", "deflate"];
const MAX_SAFE_INT: i64 = (1i64 << 53) - 1;

fn opt_safe_int(map: &Map<String, Value>, key: &str) -> Value {
    match map.get(key) {
        Some(Value::Number(n)) => match n.as_i64() {
            Some(v) if (0..=MAX_SAFE_INT).contains(&v) => Value::Number(v.into()),
            _ => Value::Null,
        },
        _ => Value::Null,
    }
}

pub fn loggable_cache_exchange(receipt: &Value) -> Value {
    let Some(map) = receipt.as_object() else {
        return Value::Null;
    };
    let Some(transport) = map.get("transport").and_then(Value::as_str) else {
        return Value::Null;
    };
    let Some(protocol) = map.get("protocol").and_then(Value::as_str) else {
        return Value::Null;
    };
    if !FRAME_TRANSPORTS.contains(&transport)
        || !matches!(protocol, "openai" | "anthropic" | "responses")
    {
        return Value::Null;
    }
    let mut result = Map::new();
    result.insert("transport".into(), Value::String(transport.to_owned()));
    result.insert("protocol".into(), Value::String(protocol.to_owned()));
    for key in [
        "verified",
        "incremental",
        "reused_connection",
        "reused_idle_connection",
    ] {
        result.insert(
            key.into(),
            Value::Bool(map.get(key).and_then(Value::as_bool) == Some(true)),
        );
    }
    for key in [
        "logical_input_items",
        "sent_input_items",
        "provider_input_tokens",
        "provider_cached_tokens",
    ] {
        result.insert(key.into(), opt_safe_int(map, key));
    }
    let full_reason = map
        .get("full_reason")
        .and_then(Value::as_str)
        .filter(|r| FULL_REASONS.contains(r))
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    result.insert("full_reason".into(), full_reason);
    let sha = map
        .get("frame_sha256")
        .and_then(Value::as_str)
        .filter(|s| s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    result.insert("frame_sha256".into(), sha);
    result.insert("frame_bytes".into(), opt_safe_int(map, "frame_bytes"));
    let frame_kind = map
        .get("frame_kind")
        .and_then(Value::as_str)
        .filter(|k| FRAME_KINDS.contains(k))
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    result.insert("frame_kind".into(), frame_kind);
    let frame_reason = map
        .get("frame_reason")
        .and_then(Value::as_str)
        .filter(|r| FULL_REASONS.contains(r))
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    result.insert("frame_reason".into(), frame_reason);
    let frame_enc = map
        .get("frame_content_encoding")
        .and_then(Value::as_str)
        .filter(|e| FRAME_CONTENT_ENCODINGS.contains(e))
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    result.insert("frame_content_encoding".into(), frame_enc);
    Value::Object(result)
}

// ── Route features ───────────────────────────────────────────────────────

fn feature_protocol(feature: &str) -> Option<&'static str> {
    match feature {
        "chat_cache_breakpoints" => Some("openai"),
        "responses_programmatic"
        | "responses_multi_agent"
        | "responses_compaction"
        | "responses_websocket"
        | "responses_custom_tool"
        | "responses_allowed_tools"
        | "responses_prompt_cache"
        | "responses_cache_breakpoints"
        | "responses_safety_identifier"
        | "responses_reasoning_replay"
        | "responses_reasoning_summary"
        | "responses_reasoning_mode"
        | "responses_text_verbosity"
        | "responses_image_detail" => Some("responses"),
        "anthropic_compaction" => Some("anthropic"),
        _ => None,
    }
}

fn is_gateway_feature(feature: &str) -> bool {
    matches!(
        feature,
        "cache_affinity_mt_session_id" | "cache_affinity_opencode_session"
    )
}

fn is_codex_dialect_feature(feature: &str) -> bool {
    matches!(
        feature,
        "responses_reasoning_replay" | "responses_prompt_cache" | "responses_reasoning_summary"
    )
}

pub fn route_feature_with_dialects(
    profile: Option<&Value>,
    feature: &str,
    protocol: &str,
    oauth: &str,
    subscription_dialects: Option<&Map<String, Value>>,
) -> Option<bool> {
    let profile_val = profile?;
    if profile_val.is_null() {
        return None;
    }
    let Some(map) = profile_val.as_object() else {
        return Some(false);
    };
    let wire = if protocol == "openai_responses" {
        "responses"
    } else {
        protocol
    };
    if !is_gateway_feature(feature) && feature_protocol(feature) != Some(wire) {
        return Some(false);
    }
    let any_dialect_supports = match subscription_dialects {
        Some(dialects) => dialects.values().any(|arr| {
            arr.as_array()
                .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(feature)))
        }),
        None => is_codex_dialect_feature(feature),
    };
    if !oauth.is_empty() && !any_dialect_supports {
        return Some(false);
    }
    if let Some(features) = map.get("features").and_then(Value::as_object) {
        if let Some(val) = features.get(feature) {
            return Some(val.as_str() == Some("supported"));
        }
    }
    match subscription_dialects {
        Some(dialects) => Some(
            dialects
                .get(oauth)
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|v| v.as_str() == Some(feature))),
        ),
        None => Some(oauth == "codex" && is_codex_dialect_feature(feature)),
    }
}

pub fn route_feature(
    profile: Option<&Value>,
    feature: &str,
    protocol: &str,
    oauth: &str,
) -> Option<bool> {
    route_feature_with_dialects(profile, feature, protocol, oauth, None)
}

pub fn native_route_tool_profile(profile: Option<&Value>) -> Value {
    let Some(map) = profile.and_then(Value::as_object) else {
        return json!({"features": {"responses_custom_tool": "unsupported"}});
    };
    let mut out = map.clone();
    let mut features = map
        .get("features")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    features.insert(
        "responses_custom_tool".into(),
        Value::String("unsupported".into()),
    );
    out.insert("features".into(), Value::Object(features));
    Value::Object(out)
}

pub fn cache_affinity_headers(
    profile: Option<&Value>,
    protocol: &str,
    oauth: &str,
    key: &str,
) -> Map<String, Value> {
    let mut out = Map::new();
    if key.is_empty() {
        return out;
    }
    for &(feature, header) in CACHE_AFFINITY_HEADER_CARRIERS {
        if route_feature(profile, feature, protocol, oauth) == Some(true) {
            out.insert(header.to_owned(), Value::String(key.to_owned()));
        }
    }
    out
}

// ── Gateway Anthropic shape ──────────────────────────────────────────────

pub fn apply_gateway_anthropic_shape(body: &Value, identity: &str, accepted_prefix: &str) -> Value {
    let Some(map) = body.as_object() else {
        return body.clone();
    };
    let mut out = map.clone();
    let accepted = accepted_prefix.to_lowercase();
    match map.get("system") {
        Some(Value::String(sys)) => {
            if !sys.trim_start().to_lowercase().starts_with(&accepted) {
                let next = if sys.trim().is_empty() {
                    identity.to_owned()
                } else {
                    format!("{identity}\n\n{sys}")
                };
                out.insert("system".into(), Value::String(next));
            }
        }
        Some(Value::Array(items)) if !items.is_empty() => {
            let blocks: Vec<Value> = items.iter().filter(|b| b.is_object()).cloned().collect();
            let first_text = blocks
                .iter()
                .find_map(|b| {
                    let obj = b.as_object()?;
                    if obj.get("type").and_then(Value::as_str) == Some("text") {
                        Some(
                            obj.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        )
                    } else {
                        None
                    }
                })
                .unwrap_or_default();
            if !first_text
                .trim_start()
                .to_lowercase()
                .starts_with(&accepted)
            {
                let mut prefixed = Vec::with_capacity(blocks.len() + 1);
                prefixed.push(json!({"type": "text", "text": identity}));
                prefixed.extend(blocks);
                out.insert("system".into(), Value::Array(prefixed));
            }
        }
        _ => {
            out.insert("system".into(), Value::String(identity.to_owned()));
        }
    }
    Value::Object(out)
}

// ── Request prefix comparison ────────────────────────────────────────────

fn values_equal_unordered_keys(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Null, Value::Null) => true,
        (Value::Bool(x), Value::Bool(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => {
            if x == y {
                return true;
            }
            match (x.as_f64(), y.as_f64()) {
                (Some(fx), Some(fy)) => fx == fy,
                _ => false,
            }
        }
        (Value::String(x), Value::String(y)) => x == y,
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len()
                && x.iter()
                    .zip(y.iter())
                    .all(|(i, j)| values_equal_unordered_keys(i, j))
        }
        (Value::Object(x), Value::Object(y)) => {
            if x.len() != y.len() {
                return false;
            }
            x.iter().all(|(k, vx)| {
                y.get(k)
                    .is_some_and(|vy| values_equal_unordered_keys(vx, vy))
            })
        }
        _ => false,
    }
}

pub fn compare_request_prefix(
    previous: Option<&Value>,
    current: &Value,
    history_field: &str,
    variable_fields: &HashSet<String>,
) -> Value {
    let Some(prev_map) = previous.and_then(Value::as_object) else {
        return json!({"full_reason": "no_checkpoint", "suffix": []});
    };
    let Some(curr_map) = current.as_object() else {
        return json!({"full_reason": "request_fields_changed", "suffix": []});
    };

    let prev_fixed: BTreeMap<&String, &Value> = prev_map
        .iter()
        .filter(|(k, _)| k.as_str() != history_field && !variable_fields.contains(k.as_str()))
        .collect();
    let curr_fixed: BTreeMap<&String, &Value> = curr_map
        .iter()
        .filter(|(k, _)| k.as_str() != history_field && !variable_fields.contains(k.as_str()))
        .collect();
    if prev_fixed.len() != curr_fixed.len()
        || !prev_fixed
            .iter()
            .zip(curr_fixed.iter())
            .all(|((k1, v1), (k2, v2))| k1 == k2 && values_equal_unordered_keys(v1, v2))
    {
        return json!({"full_reason": "request_fields_changed", "suffix": []});
    }

    let (Some(prior), Some(present)) = (
        prev_map.get(history_field).and_then(Value::as_array),
        curr_map.get(history_field).and_then(Value::as_array),
    ) else {
        return json!({"full_reason": "input_not_list", "suffix": []});
    };
    if present.len() < prior.len() {
        return json!({"full_reason": "history_shortened", "suffix": []});
    }
    if !prior
        .iter()
        .zip(present.iter())
        .all(|(a, b)| values_equal_unordered_keys(a, b))
    {
        return json!({"full_reason": "history_changed", "suffix": []});
    }
    json!({
        "full_reason": "",
        "suffix": present[prior.len()..],
    })
}

// ── Terminal tool text classifier ────────────────────────────────────────

struct TerminalRegexes {
    packet_start: Regex,
    non_alnum: Regex,
    suffix: Regex,
}

fn terminal_regexes() -> &'static TerminalRegexes {
    static RE: OnceLock<TerminalRegexes> = OnceLock::new();
    RE.get_or_init(|| TerminalRegexes {
        packet_start: Regex::new(r"^<longcat_(?:tool_call|arg_key)(?:\s|>|$)").unwrap(),
        non_alnum: Regex::new(r"[^a-z0-9]").unwrap(),
        suffix: Regex::new(
            r"(?s)<longcat_arg_key>[^<>]+</longcat_arg_key>\s*<longcat_arg_value>.+</longcat_arg_value>\s*</longcat_tool_call>\s*$",
        )
        .unwrap(),
    })
}

pub fn classify_longcat_tool_text(
    content: Option<&str>,
    profile: &str,
    model: &str,
    has_native_tool_calls: bool,
) -> &'static str {
    let re = terminal_regexes();
    let lowered_model = model.to_lowercase();
    let model_family = re.non_alnum.replace_all(&lowered_model, "");
    let enabled =
        profile == "longcat_flash" || (profile == "auto" && model_family.contains("longcat"));
    if !enabled || has_native_tool_calls {
        return "";
    }
    let Some(text) = content else {
        return "";
    };
    if re.packet_start.is_match(text.trim_start()) {
        return "invalid_protocol";
    }
    if let Some(m) = re.suffix.find(text) {
        let prefix = &text[..m.start()];
        let line_prefix = prefix.rsplit('\n').next().unwrap_or(prefix);
        let outside_fence =
            prefix.matches("```").count() % 2 == 0 && prefix.matches("~~~").count() % 2 == 0;
        let outside_inline = line_prefix.matches('`').count() % 2 == 0;
        let trimmed_line = line_prefix.trim_start();
        if outside_fence
            && outside_inline
            && !trimmed_line.starts_with('>')
            && !trimmed_line.starts_with('"')
            && !trimmed_line.starts_with('\'')
        {
            return "invalid_protocol";
        }
    }
    ""
}

// ── Wire parameter receipt ───────────────────────────────────────────────

pub fn request_parameter_receipt(request: &Map<String, Value>) -> Value {
    let mut receipt = Map::new();
    for name in [
        "max_tokens",
        "max_completion_tokens",
        "temperature",
        "top_p",
    ] {
        let val = match request.get(name) {
            Some(Value::Number(n)) => {
                if n.as_i64().is_some()
                    || n.as_u64().is_some()
                    || n.as_f64().is_some_and(f64::is_finite)
                {
                    Value::Number(n.clone())
                } else {
                    Value::Null
                }
            }
            _ => Value::Null,
        };
        receipt.insert(name.to_owned(), val);
    }

    // Native reasoning effort (matching lib.llm.reasoning.native_reasoning_effort)
    let mut efforts: Vec<Value> = Vec::new();
    for key in ["effort", "reasoning_effort"] {
        if let Some(v) = request.get(key) {
            if !v.is_null() {
                efforts.push(v.clone());
            }
        }
    }
    for key in ["reasoning", "output_config"] {
        if let Some(sec) = request.get(key).and_then(Value::as_object) {
            if let Some(v) = sec.get("effort") {
                if !v.is_null() {
                    efforts.push(v.clone());
                }
            }
        }
    }
    let valid_effort = if efforts.is_empty()
        || efforts.iter().any(|v| {
            v.as_str()
                .is_none_or(|s| s.is_empty() || s.chars().count() > 64)
        }) {
        None
    } else {
        let first = efforts[0].as_str().unwrap();
        if efforts.iter().skip(1).any(|v| v.as_str() != Some(first)) {
            None
        } else {
            let allowed: BTreeSet<&str> =
                ["none", "minimal", "low", "medium", "high", "xhigh", "max"]
                    .into_iter()
                    .collect();
            if allowed.contains(first) {
                Some(first.to_owned())
            } else {
                None
            }
        }
    };
    receipt.insert(
        "reasoning_effort".into(),
        valid_effort.map(Value::String).unwrap_or(Value::Null),
    );

    let thinking_type = request
        .get("thinking")
        .and_then(Value::as_object)
        .and_then(|t| t.get("type"))
        .and_then(Value::as_str)
        .filter(|s| matches!(*s, "enabled" | "disabled" | "adaptive"))
        .map(|s| Value::String(s.to_owned()))
        .unwrap_or(Value::Null);
    receipt.insert("thinking_type".into(), thinking_type);
    Value::Object(receipt)
}

// ── Attempt headers builder ──────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
pub fn wire_build_attempt_headers(
    api_protocol: &str,
    api_key: &str,
    default_api_key: &str,
    extra_headers: Option<&Map<String, Value>>,
    oauth: &str,
    gateway_anthropic_headers: Option<&Map<String, Value>>,
    inference_profile: Option<&Value>,
    cache_affinity_key: &str,
    required_headers: Option<&Map<String, Value>>,
    trace_id: &str,
    content_encoding: &str,
    multi_agent_enabled: bool,
    include_trace_id_for_codex: bool,
) -> Map<String, Value> {
    let mut hdrs = if api_protocol == "anthropic" {
        let mut h = crate::anthropic_inbound::anthropic_headers(api_key, extra_headers);
        if oauth == "claude" {
            h.remove("Authorization");
        } else if let Some(gw) = gateway_anthropic_headers {
            for (k, v) in gw {
                h.insert(k.clone(), v.clone());
            }
        }
        h
    } else {
        let mut h = Map::new();
        h.insert(
            "Content-Type".to_owned(),
            Value::String("application/json".to_owned()),
        );
        let effective_key = if !api_key.is_empty() {
            api_key
        } else {
            default_api_key
        };
        h.insert(
            "Authorization".to_owned(),
            Value::String(format!("Bearer {effective_key}")),
        );
        if let Some(extra) = extra_headers {
            for (k, v) in extra {
                h.insert(k.clone(), v.clone());
            }
        }
        h
    };

    // Merge cache affinity headers (without overriding existing keys)
    if !cache_affinity_key.is_empty() {
        let affinity =
            cache_affinity_headers(inference_profile, api_protocol, oauth, cache_affinity_key);
        let present: HashSet<String> = hdrs.keys().map(|k| k.to_ascii_lowercase()).collect();
        for (name, val) in affinity {
            if !present.contains(&name.to_ascii_lowercase()) {
                hdrs.insert(name, val);
            }
        }
    }

    if let Some(req) = required_headers {
        if !req.is_empty() {
            hdrs = crate::request_repair::merge_required_request_headers(&hdrs, req);
        }
    }

    if !trace_id.is_empty() && (include_trace_id_for_codex || oauth != "codex") {
        hdrs.insert("M-TraceId".to_owned(), Value::String(trace_id.to_owned()));
    }

    if !content_encoding.is_empty() {
        hdrs.insert(
            "Content-Encoding".to_owned(),
            Value::String(content_encoding.to_owned()),
        );
    }

    if api_protocol == "responses" && multi_agent_enabled {
        let beta_key = hdrs
            .keys()
            .find(|k| k.eq_ignore_ascii_case("openai-beta"))
            .cloned()
            .unwrap_or_else(|| "OpenAI-Beta".to_owned());
        let beta = hdrs
            .get(&beta_key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let marker = "responses_multi_agent=v1";
        if !beta.contains(marker) {
            let next = if beta.is_empty() {
                marker.to_owned()
            } else {
                format!("{beta},{marker}")
            };
            hdrs.insert(beta_key, Value::String(next));
        }
    }

    hdrs
}

// ── Callable wire tool names ─────────────────────────────────────────────

fn collect_wire_tool_names(tools: &[Value], out: &mut BTreeSet<String>) {
    for tool in tools {
        let Some(obj) = tool.as_object() else {
            continue;
        };
        let ttype = obj.get("type").and_then(Value::as_str);
        if ttype == Some("namespace") {
            if let Some(nested) = obj.get("tools").and_then(Value::as_array) {
                collect_wire_tool_names(nested, out);
            }
            continue;
        }
        if let Some(func) = obj.get("function").and_then(Value::as_object) {
            if let Some(name) = func.get("name").and_then(Value::as_str) {
                if !name.is_empty() {
                    out.insert(name.to_owned());
                    continue;
                }
            }
        }
        if ttype == Some("function") {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                if !name.is_empty() {
                    out.insert(name.to_owned());
                    continue;
                }
            }
        }
        if !matches!(ttype, Some("tool_search" | "programmatic_tool_calling")) {
            if let Some(name) = obj.get("name").and_then(Value::as_str) {
                if !name.is_empty() {
                    out.insert(name.to_owned());
                }
            }
        }
    }
}

pub fn wire_tool_names(tools: &[Value]) -> Vec<String> {
    let mut set = BTreeSet::new();
    collect_wire_tool_names(tools, &mut set);
    set.into_iter().collect()
}

// ── SentFrame validation & evidence ──────────────────────────────────────

pub const MAX_REASON_CHARS: usize = 64;
const SENT_FRAME_MAX_COUNT: i64 = 1i64 << 53;

pub fn wire_validate_sent_frame(params: &Value) -> Result<Value, crate::rpc::RpcError> {
    use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
    use base64::Engine;

    let transport = params
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !FRAME_TRANSPORTS.contains(&transport) {
        return Err(crate::rpc::RpcError::value_error(format!(
            "unsupported sent-frame transport: {transport:?}"
        )));
    }
    let kind = params.get("kind").and_then(Value::as_str).unwrap_or("");
    if !FRAME_KINDS.contains(&kind) {
        return Err(crate::rpc::RpcError::value_error(format!(
            "unsupported sent-frame kind: {kind:?}"
        )));
    }
    let content_encoding = params
        .get("content_encoding")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !FRAME_CONTENT_ENCODINGS.contains(&content_encoding) {
        return Err(crate::rpc::RpcError::value_error(format!(
            "unsupported sent-frame content encoding: {content_encoding:?}"
        )));
    }

    let (sha256, byte_length): (String, i64) =
        if let Some(payload_b64) = params.get("payload_b64").and_then(Value::as_str) {
            let bytes = BASE64_STANDARD.decode(payload_b64).map_err(|e| {
                crate::rpc::RpcError::value_error(format!("invalid payload_b64: {e}"))
            })?;
            (hex::encode(Sha256::digest(&bytes)), bytes.len() as i64)
        } else if let Some(payload_text) = params.get("payload_text").and_then(Value::as_str) {
            let bytes = payload_text.as_bytes();
            (hex::encode(Sha256::digest(bytes)), bytes.len() as i64)
        } else {
            let sha = params.get("sha256").and_then(Value::as_str).unwrap_or("");
            if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
                return Err(crate::rpc::RpcError::value_error(
                    "sent-frame sha256 must be 64 lowercase hex characters",
                ));
            }
            let bl = params.get("byte_length").ok_or_else(|| {
                crate::rpc::RpcError::value_error(
                    "sent-frame byte_length must be a non-negative integer below 2**53",
                )
            })?;
            if bl.is_boolean() {
                return Err(crate::rpc::RpcError::value_error(
                    "sent-frame byte_length must be a non-negative integer below 2**53",
                ));
            }
            let bl_i = bl.as_i64().ok_or_else(|| {
                crate::rpc::RpcError::value_error(
                    "sent-frame byte_length must be a non-negative integer below 2**53",
                )
            })?;
            if !(0..SENT_FRAME_MAX_COUNT).contains(&bl_i) {
                return Err(crate::rpc::RpcError::value_error(
                    "sent-frame byte_length must be a non-negative integer below 2**53",
                ));
            }
            (sha.to_owned(), bl_i)
        };

    let check_opt_count = |key: &str| -> Result<Option<i64>, crate::rpc::RpcError> {
        match params.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(v) if v.is_boolean() => Err(crate::rpc::RpcError::value_error(format!(
                "sent-frame {key} must be a non-negative integer below 2**53"
            ))),
            Some(v) => match v.as_i64() {
                Some(n) if (0..SENT_FRAME_MAX_COUNT).contains(&n) => Ok(Some(n)),
                _ => Err(crate::rpc::RpcError::value_error(format!(
                    "sent-frame {key} must be a non-negative integer below 2**53"
                ))),
            },
        }
    };
    let logical_items = check_opt_count("logical_items")?;
    let sent_items = match check_opt_count("sent_items")? {
        Some(v) => Some(v),
        None => logical_items,
    };

    let reason = match params.get("reason") {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.chars().take(MAX_REASON_CHARS).collect(),
        Some(_) => {
            return Err(crate::rpc::RpcError::coded(
                "TypeError",
                "TypeError",
                "sent-frame reason must be a string",
            ));
        }
    };

    let request_prefix_id = params
        .get("request_prefix_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let semantic_id = params
        .get("semantic_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let protocol = params.get("protocol").and_then(Value::as_str).unwrap_or("");

    let evidence = json!({
        "semantic_request_id": semantic_id,
        "provider_prefix_id": request_prefix_id,
        "protocol": protocol,
        "frame_sha256": sha256,
        "frame_bytes": byte_length,
        "frame_kind": kind,
        "frame_reason": if reason.is_empty() { Value::Null } else { Value::String(reason.clone()) },
        "frame_content_encoding": content_encoding,
    });

    Ok(json!({
        "request_prefix_id": request_prefix_id,
        "semantic_id": semantic_id,
        "protocol": protocol,
        "transport": transport,
        "kind": kind,
        "sha256": sha256,
        "byte_length": byte_length,
        "logical_items": logical_items,
        "sent_items": sent_items,
        "reason": reason,
        "content_encoding": content_encoding,
        "evidence": evidence,
    }))
}

// ── Cache exchange receipt ───────────────────────────────────────────────

pub fn wire_cache_exchange_receipt(params: &Value) -> Value {
    let protocol = params.get("protocol").and_then(Value::as_str).unwrap_or("");
    let transport = params
        .get("transport")
        .and_then(Value::as_str)
        .unwrap_or("");
    let verified = params
        .get("verified")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let semantic_id = params
        .get("semantic_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let request_prefix_id = params
        .get("request_prefix_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let reused_connection = params
        .get("reused_connection")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reused_idle_connection = params
        .get("reused_idle_connection")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut logical_items = params.get("logical_items").and_then(Value::as_i64);
    let mut sent_items = params.get("sent_items").and_then(Value::as_i64);
    let mut incremental = params
        .get("incremental")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut full_reason = params
        .get("full_reason")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let matched_frame = params.get("frame").and_then(Value::as_object).filter(|f| {
        f.get("transport").and_then(Value::as_str) == Some(transport)
            && f.get("protocol").and_then(Value::as_str) == Some(protocol)
            && f.get("semantic_id").and_then(Value::as_str) == Some(semantic_id)
            && f.get("request_prefix_id").and_then(Value::as_str) == Some(request_prefix_id)
    });

    if let Some(f) = matched_frame {
        logical_items = f.get("logical_items").and_then(Value::as_i64);
        sent_items = f
            .get("sent_items")
            .and_then(Value::as_i64)
            .or(logical_items);
        incremental = f.get("kind").and_then(Value::as_str) == Some("incremental");
        full_reason = f
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
    }

    let provider_input = params
        .get("provider_input_tokens")
        .cloned()
        .unwrap_or(Value::Null);
    let provider_cached = params
        .get("provider_cached_tokens")
        .cloned()
        .unwrap_or(Value::Null);

    let mut receipt = Map::new();
    receipt.insert("protocol".to_owned(), Value::String(protocol.to_owned()));
    receipt.insert("transport".to_owned(), Value::String(transport.to_owned()));
    receipt.insert("verified".to_owned(), Value::Bool(verified));
    receipt.insert("logical_input_items".to_owned(), json!(logical_items));
    receipt.insert(
        "sent_input_items".to_owned(),
        json!(sent_items.or(logical_items)),
    );
    receipt.insert("incremental".to_owned(), Value::Bool(incremental));
    receipt.insert(
        "reused_connection".to_owned(),
        Value::Bool(reused_connection),
    );
    receipt.insert(
        "reused_idle_connection".to_owned(),
        Value::Bool(reused_idle_connection),
    );
    receipt.insert(
        "full_reason".to_owned(),
        if full_reason.is_empty() {
            Value::Null
        } else {
            Value::String(full_reason)
        },
    );
    receipt.insert("provider_input_tokens".to_owned(), provider_input);
    receipt.insert("provider_cached_tokens".to_owned(), provider_cached);

    if let Some(f) = matched_frame {
        receipt.insert(
            "frame_sha256".to_owned(),
            f.get("sha256").cloned().unwrap_or(Value::Null),
        );
        receipt.insert(
            "frame_bytes".to_owned(),
            f.get("byte_length").cloned().unwrap_or(Value::Null),
        );
        receipt.insert(
            "frame_kind".to_owned(),
            f.get("kind").cloned().unwrap_or(Value::Null),
        );
        let fr = f.get("reason").and_then(Value::as_str).unwrap_or("");
        receipt.insert(
            "frame_reason".to_owned(),
            if fr.is_empty() {
                Value::Null
            } else {
                Value::String(fr.to_owned())
            },
        );
        receipt.insert(
            "frame_content_encoding".to_owned(),
            f.get("content_encoding")
                .cloned()
                .unwrap_or_else(|| Value::String(String::new())),
        );
    }

    Value::Object(receipt)
}

// ── Request checkpoint key ───────────────────────────────────────────────

pub fn wire_request_checkpoint_key(
    endpoint: &str,
    headers: &Map<String, Value>,
    scope: &str,
    owner: &str,
    transient_headers: &HashSet<String>,
) -> String {
    let mut stable: Vec<(String, String)> = headers
        .iter()
        .filter_map(|(k, v)| {
            let lower = k.to_ascii_lowercase();
            if transient_headers.contains(&lower) {
                return None;
            }
            let val_s = match v {
                Value::String(s) => s.clone(),
                Value::Null => "None".to_owned(),
                Value::Bool(true) => "True".to_owned(),
                Value::Bool(false) => "False".to_owned(),
                other => other.to_string(),
            };
            Some((lower, val_s))
        })
        .collect();
    stable.sort();
    let stable_json: Vec<Value> = stable.into_iter().map(|(k, v)| json!([k, v])).collect();
    let material_val = json!([endpoint, stable_json, scope, owner]);
    let material = crate::diagnostics::dumps_py_default(&material_val);
    hex::encode(Sha256::digest(material.as_bytes()))
}

// ── OpenAI body to Chat Completions projection ───────────────────────────

fn strip_internal_keys_map(map: &Map<String, Value>) -> Map<String, Value> {
    let mut out = Map::new();
    for (k, v) in map {
        if !k.starts_with('_') {
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

pub fn wire_openai_body_to_chat(
    body: &Map<String, Value>,
    preserve_text_parts: bool,
    id_contract: &crate::tool_call_ids::ToolCallIdContractSpec,
) -> Result<Value, crate::rpc::RpcError> {
    let pce = |code: &str| {
        crate::rpc::RpcError::coded(
            "ProtocolConversionError",
            code,
            format!("protocol_conversion:{code}"),
        )
    };
    let mut projected = strip_internal_keys_map(body);

    if let Some(tools) = projected.get("tools").and_then(Value::as_array) {
        let mut cleaned = Vec::with_capacity(tools.len());
        let mut changed = false;
        for tool in tools {
            if let Some(tobj) = tool.as_object() {
                if let Some(fobj) = tobj.get("function").and_then(Value::as_object) {
                    if fobj.contains_key("x-tofu-freeform") {
                        let mut nf = fobj.clone();
                        nf.remove("x-tofu-freeform");
                        let mut nt = tobj.clone();
                        nt.insert("function".to_owned(), Value::Object(nf));
                        cleaned.push(Value::Object(nt));
                        changed = true;
                        continue;
                    }
                }
            }
            cleaned.push(tool.clone());
        }
        if changed {
            projected.insert("tools".to_owned(), Value::Array(cleaned));
        }
    }

    let raw_messages: &[Value] = match body.get("messages") {
        None => &[],
        Some(Value::Array(arr)) => arr.as_slice(),
        Some(_) => return Err(pce("request_list_required")),
    };

    let wire_ids_map = crate::tool_call_ids::wire_tool_call_ids(raw_messages, id_contract)
        .map_err(crate::rpc::RpcError::value_error)?;
    let wire_ids: std::collections::HashMap<String, String> = wire_ids_map
        .into_iter()
        .filter_map(|(k, v)| v.as_str().map(|s| (k, s.to_owned())))
        .collect();

    let mut out_messages = Vec::with_capacity(raw_messages.len());
    let mut lineage_pairs: Vec<Value> = Vec::new();
    for (index, message) in raw_messages.iter().enumerate() {
        let Some(msg_obj) = message.as_object() else {
            return Err(pce("message_object_required"));
        };
        let mut clean = if msg_obj.keys().any(|k| k.starts_with('_')) {
            strip_internal_keys_map(msg_obj)
        } else {
            msg_obj.clone()
        };
        if !preserve_text_parts {
            if let Some(parts) = clean.get("content").and_then(Value::as_array) {
                let all_plain_text = !parts.is_empty()
                    && parts.iter().all(|part| {
                        part.as_object().is_some_and(|pobj| {
                            pobj.get("type").and_then(Value::as_str) == Some("text")
                                && pobj.get("text").is_some_and(Value::is_string)
                                && pobj.keys().all(|k| k == "type" || k == "text")
                        })
                    });
                if all_plain_text {
                    let mut joined = String::new();
                    for part in parts {
                        if let Some(t) = part.get("text").and_then(Value::as_str) {
                            joined.push_str(t);
                        }
                    }
                    clean.insert("content".to_owned(), Value::String(joined));
                }
            }
        }
        if !wire_ids.is_empty() {
            let (changed, respelled) =
                crate::tool_call_ids::respell_chat_message(&clean, &wire_ids);
            if changed {
                clean = respelled;
            }
        }
        lineage_pairs.push(json!({
            "index": index,
            "clean_content": clean.get("content").cloned().unwrap_or(Value::Null),
        }));
        out_messages.push(Value::Object(clean));
    }
    projected.insert("messages".to_owned(), Value::Array(out_messages));

    let report = crate::conversion::conversion_report(
        raw_messages,
        "openai",
        false,
        &HashSet::new(),
        false,
    )?;
    if !report.is_empty() {
        projected.insert("_conversion_report".to_owned(), Value::Object(report));
    }

    Ok(json!({
        "projected": Value::Object(projected),
        "lineage_pairs": lineage_pairs,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_canonical_order_and_affinity() {
        let msg = json!({"content": "hi", "role": "user", "zeta": 1, "alpha": 2});
        let canon = canonicalize_message_order(&msg);
        let keys: Vec<&String> = canon.as_object().unwrap().keys().collect();
        assert_eq!(keys, vec!["role", "content", "alpha", "zeta"]);

        let key = cache_affinity_key_from_scope("conv-123");
        assert_eq!(key.len(), 36);
        assert_eq!(&key[14..15], "5");
        assert!(affinity_selects_cache_domain("Mt-Session-Id@abcdef123456"));
    }

    #[test]
    fn test_wire_tool_names_shapes() {
        let tools = vec![
            json!("not-an-object"),
            json!({"type": "function", "name": "anthropic_fn"}),
            json!({"type": "function", "function": {"name": "openai_fn"}}),
            json!({"type": "namespace", "name": "ns", "tools": [
                {"type": "function", "name": "deferred_fn"},
                {"type": "namespace", "name": "inner", "tools": [
                    {"function": {"name": "deep_fn"}}
                ]}
            ]}),
            json!({"type": "custom", "name": "custom_fn"}),
            json!({"type": "tool_search", "name": "search"}),
            json!({"type": "programmatic_tool_calling", "name": "ptc"}),
            json!({"type": "function", "function": {"name": ""}}),
        ];
        assert_eq!(
            wire_tool_names(&tools),
            vec![
                "anthropic_fn",
                "custom_fn",
                "deep_fn",
                "deferred_fn",
                "openai_fn"
            ]
        );
    }

    #[test]
    fn test_longcat_classifier() {
        assert_eq!(
            classify_longcat_tool_text(
                Some("<longcat_tool_call>x"),
                "auto",
                "longcat-flash",
                false
            ),
            "invalid_protocol"
        );
        assert_eq!(
            classify_longcat_tool_text(Some("<longcat_tool_call>x"), "auto", "claude-4", false),
            ""
        );
    }
}
