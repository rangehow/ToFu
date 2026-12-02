//! Shared pure-Rust primitives matching Python compaction semantics bit-for-bit.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub const IMAGE_TOKENS_LOW: usize = 85;
pub const IMAGE_TOKENS_HIGH: usize = 800;
pub const IMAGE_TOKENS_DEFAULT: usize = IMAGE_TOKENS_HIGH;
pub const COMPACT_TOOL_NAME: &str = "context_compact";

pub const JS_MAX_SAFE_INT: i64 = (1_i64 << 53) - 1;

/// Exact Python `len(s)` (number of Unicode scalar values).
#[inline]
pub fn char_len(s: &str) -> usize {
    s.chars().count()
}

/// Safe Python `s[:n]` by Unicode scalar values.
pub fn char_prefix(s: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    match s.char_indices().nth(n) {
        Some((idx, _)) => &s[..idx],
        None => s,
    }
}

/// Safe Python `s[-n:]` (when `n > 0`; returns `""` when `n == 0`).
pub fn char_suffix(s: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    let total = char_len(s);
    if n >= total {
        return s;
    }
    let skip = total - n;
    match s.char_indices().nth(skip) {
        Some((idx, _)) => &s[idx..],
        None => "",
    }
}

/// Safe Python `s[start:end]` by Unicode scalar values.
pub fn char_slice(s: &str, start: usize, end: usize) -> &str {
    if start >= end {
        return "";
    }
    let byte_start = match s.char_indices().nth(start) {
        Some((idx, _)) => idx,
        None => return "",
    };
    let byte_end = match s.char_indices().nth(end) {
        Some((idx, _)) => idx,
        None => s.len(),
    };
    &s[byte_start..byte_end]
}

/// Exact Python truthiness for JSON values.
pub fn py_is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub fn obj_truthy(obj: &Map<String, Value>, key: &str) -> bool {
    obj.get(key).is_some_and(py_is_truthy)
}

/// Strict Python `type(x) is int` check (rejects booleans and floats).
pub fn strict_int(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64(),
        _ => None,
    }
}

/// Strict Python `not isinstance(x, bool) and isinstance(x, (int, float))` + finite + >= 0.
pub fn nonneg_finite(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.is_finite() && f >= 0.0 {
                Some(f)
            } else {
                None
            }
        }
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            let f: f64 = trimmed.parse().ok()?;
            if f.is_finite() && f >= 0.0 {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Strict numeric-only nonneg finite (matches `_summary_routing._number`: rejects strings & bools).
pub fn strict_nonneg_finite(v: Option<&Value>) -> Option<f64> {
    let val = v?;
    match val {
        Value::Number(n) => {
            let f = n.as_f64()?;
            if f.is_finite() && f >= 0.0 {
                Some(f)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Matches Python `_count(value)`: `max(0, int(value or 0))`.
pub fn coerce_count(v: Option<&Value>) -> i64 {
    let Some(val) = v else {
        return 0;
    };
    let parsed = match val {
        Value::Null => 0,
        Value::Bool(b) => i64::from(*b),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(i64::MAX)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Value::String(s) => {
            let t = s.trim();
            if t.is_empty() {
                0
            } else {
                t.parse::<i64>().unwrap_or_default()
            }
        }
        _ => 0,
    };
    parsed.max(0)
}

/// Matches Python `str(value or "").strip()[:maximum]`.
pub fn short_text(v: Option<&Value>, maximum: usize) -> String {
    let raw = match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(other) => {
            if !py_is_truthy(other) {
                String::new()
            } else {
                other.to_string()
            }
        }
    };
    let trimmed = raw.trim();
    char_prefix(trimmed, maximum).to_owned()
}

/// Matches Python `f'{n:,}'`.
pub fn format_commas(n: i64) -> String {
    let negative = n < 0;
    let digits = if negative {
        n.unsigned_abs().to_string()
    } else {
        (n as u64).to_string()
    };
    let bytes = digits.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len + len / 3 + usize::from(negative));
    if negative {
        out.push('-');
    }
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

/// Exact match to Python `_human_size(byte_count)`.
pub fn human_size(byte_count: i64) -> String {
    if byte_count < 1024 {
        format!("{byte_count}B")
    } else if byte_count < 1024 * 1024 {
        format!("{:.1}KB", byte_count as f64 / 1024.0)
    } else {
        format!("{:.1}MB", byte_count as f64 / (1024.0 * 1024.0))
    }
}

/// Round-half-to-even matching Python's `round(x, ndigits)`.
pub fn py_round(val: f64, ndigits: i32) -> f64 {
    if !val.is_finite() {
        return val;
    }
    let scale = 10_f64.powi(ndigits);
    let scaled = val * scale;
    let rounded = scaled.round_ties_even();
    let result = rounded / scale;
    if result == 0.0 {
        0.0
    } else {
        result
    }
}

/// SHA-256 hex digest (lowercase).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hex::encode(hasher.finalize())
}

fn write_json_str(s: &str, out: &mut String) {
    // serde_json::to_string uses ensure_ascii=False and standard JSON escapes
    // identical to Python json.dumps(..., ensure_ascii=False).
    if let Ok(encoded) = serde_json::to_string(s) {
        out.push_str(&encoded);
    } else {
        out.push('"');
        out.push('"');
    }
}

fn write_json_value(v: &Value, sort_keys: bool, item_sep: &str, key_sep: &str, out: &mut String) {
    match v {
        Value::Null => out.push_str("null"),
        Value::Bool(true) => out.push_str("true"),
        Value::Bool(false) => out.push_str("false"),
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                out.push_str(&i.to_string());
            } else if let Some(u) = n.as_u64() {
                out.push_str(&u.to_string());
            } else if let Some(f) = n.as_f64() {
                // Match serde_json float_roundtrip formatting
                out.push_str(&serde_json::to_string(n).unwrap_or_else(|_| f.to_string()));
            } else {
                out.push_str(&n.to_string());
            }
        }
        Value::String(s) => write_json_str(s, out),
        Value::Array(arr) => {
            out.push('[');
            for (idx, item) in arr.iter().enumerate() {
                if idx > 0 {
                    out.push_str(item_sep);
                }
                write_json_value(item, sort_keys, item_sep, key_sep, out);
            }
            out.push(']');
        }
        Value::Object(map) => {
            out.push('{');
            if sort_keys {
                let ordered: BTreeMap<&str, &Value> =
                    map.iter().map(|(k, val)| (k.as_str(), val)).collect();
                for (idx, (k, val)) in ordered.into_iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write_json_str(k, out);
                    out.push_str(key_sep);
                    write_json_value(val, sort_keys, item_sep, key_sep, out);
                }
            } else {
                for (idx, (k, val)) in map.iter().enumerate() {
                    if idx > 0 {
                        out.push_str(item_sep);
                    }
                    write_json_str(k, out);
                    out.push_str(key_sep);
                    write_json_value(val, sort_keys, item_sep, key_sep, out);
                }
            }
            out.push('}');
        }
    }
}

/// Exact match to Python `json.dumps(v, ensure_ascii=False, sort_keys=True, separators=(',', ':'))`.
pub fn canonical_json_compact(v: &Value) -> String {
    let mut out = String::new();
    write_json_value(v, true, ",", ":", &mut out);
    out
}

/// Exact match to Python `json.dumps(v, ensure_ascii=False, sort_keys=True)` (default `(', ', ': ')`).
pub fn canonical_json_spaced(v: &Value) -> String {
    let mut out = String::new();
    write_json_value(v, true, ", ", ": ", &mut out);
    out
}

/// Exact match to Python `json.dumps(v, ensure_ascii=False)` (insertion order, `(', ', ': ')`).
pub fn json_dumps_spaced(v: &Value) -> String {
    let mut out = String::new();
    write_json_value(v, false, ", ", ": ", &mut out);
    out
}

/// Exact match to Python `json.dumps(v, ensure_ascii=False, separators=(',', ':'))` (insertion order).
pub fn json_dumps_compact(v: &Value) -> String {
    let mut out = String::new();
    write_json_value(v, false, ",", ":", &mut out);
    out
}

/// Exact match to `lib.turn_initiation.resolve_initiator`.
pub fn resolve_initiator(msg: &Value) -> &'static str {
    let Some(obj) = msg.as_object() else {
        return "human";
    };
    const VALID: &[&str] = &[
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
    match obj.get("_initiator") {
        None | Some(Value::Null) => {
            let Some(origin_val) = obj.get("origin") else {
                return "human";
            };
            if origin_val.is_null() {
                return "human";
            }
            let init = origin_val
                .as_object()
                .and_then(|o| o.get("initiator"))
                .and_then(Value::as_str);
            match init {
                Some(s) => VALID.iter().copied().find(|&v| v == s).unwrap_or("unknown"),
                None => "unknown",
            }
        }
        Some(Value::String(s)) => {
            if s == "unknown" {
                return "unknown";
            }
            VALID
                .iter()
                .copied()
                .find(|&v| v == s.as_str())
                .unwrap_or("unknown")
        }
        Some(_) => "unknown",
    }
}

/// Exact match to `lib.tasks_pkg.message_semantics.is_request_message`.
pub fn is_request_message(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if obj.get("role").and_then(Value::as_str) != Some("user") {
        return false;
    }
    for key in [
        "_isMeta",
        "_contextComposer",
        "_isVuDirective",
        "_isVirtualUser",
    ] {
        if obj_truthy(obj, key) {
            return false;
        }
    }
    if obj_truthy(obj, "_containsHumanSteer") {
        return true;
    }
    if obj_truthy(obj, "_isInboxInject") {
        return false;
    }
    match obj.get("_sourceActor") {
        None => {}
        Some(Value::String(s)) if s == "human" || s == "operator" => {}
        Some(_) => return false,
    }
    if obj_truthy(obj, "_turnId") {
        return true;
    }
    matches!(resolve_initiator(msg), "human" | "operator")
}

/// Exact match to `_history.user_text(message)`.
pub fn user_text(msg: &Value) -> String {
    let Some(obj) = msg.as_object() else {
        return String::new();
    };
    match obj.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|b| {
                    let bobj = b.as_object()?;
                    if bobj.get("type").and_then(Value::as_str) == Some("text") {
                        Some(bobj.get("text").and_then(Value::as_str).unwrap_or(""))
                    } else {
                        None
                    }
                })
                .collect();
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Exact match to `_layer2._prompt._message_plain_text(msg)`.
pub fn message_plain_text(msg: &Value) -> String {
    user_text(msg)
}

/// Exact match to `_layer2._prompt._has_tool_calls(msg)`.
pub fn has_tool_calls(msg: &Value) -> bool {
    msg.as_object()
        .and_then(|o| o.get("tool_calls"))
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
}

/// Exact match to `lib.tool_results.tool_history_pairing.adjacent_tool_call_result_pairs`.
///
/// Returns `(assistant_msg_idx, call_idx_in_tool_calls, tool_result_msg_idx)` in transcript order.
pub fn adjacent_tool_call_result_pairs(messages: &[Value]) -> Vec<(usize, usize, usize)> {
    let mut pairs = Vec::new();
    let mut pos = 0;
    let n = messages.len();
    while pos < n {
        let Some(obj) = messages[pos].as_object() else {
            pos += 1;
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("assistant") {
            pos += 1;
            continue;
        }
        let calls = obj
            .get("tool_calls")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);

        let mut results_by_id: HashMap<String, VecDeque<usize>> = HashMap::new();
        let mut rpos = pos + 1;
        while rpos < n {
            let Some(robj) = messages[rpos].as_object() else {
                break;
            };
            if robj.get("role").and_then(Value::as_str) != Some("tool") {
                break;
            }
            let call_id = val_to_py_str_or_empty(robj.get("tool_call_id"));
            let trimmed = call_id.trim();
            if !trimmed.is_empty() {
                results_by_id
                    .entry(trimmed.to_owned())
                    .or_default()
                    .push_back(rpos);
            }
            rpos += 1;
        }

        for (cidx, call) in calls.iter().enumerate() {
            let Some(cobj) = call.as_object() else {
                continue;
            };
            let call_id = val_to_py_str_or_empty(cobj.get("id"));
            let trimmed = call_id.trim();
            if !trimmed.is_empty() {
                if let Some(q) = results_by_id.get_mut(trimmed) {
                    if let Some(result_idx) = q.pop_front() {
                        pairs.push((pos, cidx, result_idx));
                    }
                }
            }
        }

        pos = rpos.max(pos + 1);
    }
    pairs
}

/// Convert a JSON value to string matching Python `str(val or "")`.
pub fn val_to_py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(other) => {
            if !py_is_truthy(other) {
                String::new()
            } else {
                other.to_string()
            }
        }
    }
}

fn dense_run_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[A-Za-z0-9+/=]{40,}").expect("valid regex"))
}

/// Exact port of `lib.token_counter.heuristic.cheap_estimate_text`.
pub fn cheap_estimate_text(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut dense_chars: usize = 0;
    for m in dense_run_re().find_iter(text) {
        let run = m.as_str();
        // Pure ASCII, so byte length == char length.
        let mut seen = [false; 128];
        let mut distinct = 0usize;
        for &b in run.as_bytes() {
            if (b as usize) < 128 && !seen[b as usize] {
                seen[b as usize] = true;
                distinct += 1;
            }
        }
        if distinct >= 16 {
            dense_chars += run.len();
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
    cjk + dense_chars + if other > 0 { other / 3 + 1 } else { 0 }
}

/// Exact port of `_tokens._image_block_tokens`.
pub fn image_block_tokens(block: &Value) -> usize {
    let detail = block
        .as_object()
        .and_then(|b| b.get("image_url"))
        .and_then(Value::as_object)
        .and_then(|u| u.get("detail"))
        .and_then(Value::as_str);
    if let Some(d) = detail {
        if d.eq_ignore_ascii_case("low") {
            return IMAGE_TOKENS_LOW;
        }
    }
    IMAGE_TOKENS_DEFAULT
}

/// Probe WAV duration in seconds (pure Rust RIFF/WAVE header parser, zero I/O).
fn probe_wav_duration_s(raw: &[u8]) -> Option<f64> {
    if raw.len() < 44 || &raw[0..4] != b"RIFF" || &raw[8..12] != b"WAVE" {
        return None;
    }
    let mut offset = 12usize;
    let mut byte_rate: Option<u32> = None;
    let mut data_size: Option<u32> = None;
    while offset + 8 <= raw.len() {
        let chunk_id = &raw[offset..offset + 4];
        let chunk_size = u32::from_le_bytes([
            raw[offset + 4],
            raw[offset + 5],
            raw[offset + 6],
            raw[offset + 7],
        ]);
        let body_start = offset + 8;
        if chunk_id == b"fmt " && chunk_size >= 16 && body_start + 16 <= raw.len() {
            let br = u32::from_le_bytes([
                raw[body_start + 8],
                raw[body_start + 9],
                raw[body_start + 10],
                raw[body_start + 11],
            ]);
            if br > 0 {
                byte_rate = Some(br);
            }
        } else if chunk_id == b"data" {
            data_size = Some(chunk_size);
        }
        let step = (chunk_size as usize) + usize::from(chunk_size % 2 == 1);
        offset = body_start.saturating_add(step);
        if byte_rate.is_some() && data_size.is_some() {
            break;
        }
    }
    match (byte_rate, data_size) {
        (Some(br), Some(ds)) if br > 0 && ds > 0 => Some(ds as f64 / br as f64),
        _ => None,
    }
}

/// Pure-Rust port of `_tokens._estimate_audio_tokens` (WAV duration probe + len/4 fallback).
pub fn estimate_audio_tokens(block: &Value) -> usize {
    let Some(obj) = block.as_object() else {
        return 0;
    };
    let (payload, _fmt): (&str, &str) =
        if let Some(inner) = obj.get("input_audio").and_then(Value::as_object) {
            (
                inner.get("data").and_then(Value::as_str).unwrap_or(""),
                inner.get("format").and_then(Value::as_str).unwrap_or(""),
            )
        } else if let Some(url) = obj.get("audio_url").and_then(Value::as_str) {
            if url.len() >= 5 && url[..5].eq_ignore_ascii_case("data:") {
                if let Some((meta, data)) = url.split_once(',') {
                    let fmt = meta[5..]
                        .split(';')
                        .next()
                        .unwrap_or("")
                        .rsplit('/')
                        .next()
                        .unwrap_or("");
                    (data, fmt)
                } else {
                    ("", "")
                }
            } else {
                ("", "")
            }
        } else {
            ("", "")
        };
    if payload.is_empty() {
        return 0;
    }
    use base64::Engine as _;
    let cleaned: String = payload
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&cleaned) {
        if let Some(dur) = probe_wav_duration_s(&raw) {
            if dur > 0.0 {
                return ((dur * 10.0).ceil() as usize).max(1);
            }
        }
    }
    (char_len(payload) / 4).max(1)
}

/// Exact port of `_tokens._estimate_message_tokens(msg)`.
pub fn estimate_msg_tokens(msg: &Value) -> usize {
    let Some(obj) = msg.as_object() else {
        return 0;
    };
    let mut text_tokens = 0usize;
    let mut media_tokens = 0usize;
    for field in ["content", "reasoning_content"] {
        let Some(val) = obj.get(field) else {
            continue;
        };
        if !py_is_truthy(val) {
            continue;
        }
        match val {
            Value::String(s) => {
                text_tokens += cheap_estimate_text(s);
            }
            Value::Array(blocks) => {
                for block in blocks {
                    let Some(bobj) = block.as_object() else {
                        continue;
                    };
                    match bobj.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            if let Some(t) = bobj.get("text").and_then(Value::as_str) {
                                text_tokens += cheap_estimate_text(t);
                            }
                        }
                        Some("image_url") => {
                            media_tokens += image_block_tokens(block);
                        }
                        Some("input_audio") => {
                            media_tokens += estimate_audio_tokens(block);
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(tcs) = obj.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            if let Some(args) = tc
                .as_object()
                .and_then(|c| c.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
            {
                text_tokens += cheap_estimate_text(args);
            }
        }
    }
    text_tokens + media_tokens
}

/// Exact port of `_tokens._estimate_total_tokens(messages)`.
pub fn estimate_total_tokens(messages: &[Value]) -> usize {
    messages.iter().map(estimate_msg_tokens).sum()
}

/// Extract the owner key matching `_ownership.compaction_owner_key` when `is_child` is supplied.
pub fn extract_distinct_strings(
    values: &[Value],
    max_items: usize,
    max_chars: usize,
) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    for v in values {
        let s = short_text(Some(v), max_chars);
        if s.is_empty() || !seen.insert(s.clone()) {
            continue;
        }
        result.push(s);
        if result.len() >= max_items {
            break;
        }
    }
    result
}
