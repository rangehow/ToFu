//! Shared pure-Rust primitives matching Python compaction semantics bit-for-bit.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};

use serde_json::{Map, Value};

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

/// Percentage reduction from `before` to `after`, rounded to one decimal
/// (ties-to-even). Undefined without a positive baseline — reported as
/// 0.0 rather than amplifying growth against a clamped denominator of 1.
/// Growth stays visible as a negative reduction; saving caps at 100%.
pub fn reduction_pct(before: i64, after: i64) -> f64 {
    if before <= 0 {
        return 0.0;
    }
    let pct = (1.0 - (after.max(0) as f64) / (before as f64)) * 100.0;
    py_round(pct.min(100.0), 1)
}

/// SHA-256 hex digest (lowercase; shared implementation).
pub use tofu_bytes_util::sha256_hex;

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

/// Exact port of `lib.token_counter.heuristic.cheap_estimate_text`.
///
/// One pass over the characters: the previous implementation ran the
/// `[A-Za-z0-9+/=]{40,}` regex over the whole text and then decoded every
/// character a second time to count totals. The regex character class is
/// plain ASCII, so a hand-written run tracker reproduces it exactly: a run
/// of class characters with length >= 40 and >= 16 distinct characters
/// contributes its full length to `dense_chars`.
pub fn cheap_estimate_text(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut dense_chars: usize = 0;
    let mut total_chars: usize = 0;
    let mut cjk: usize = 0;
    // Current dense-run state. `seen` is reset by clearing only the bytes
    // the run actually touched. The touched set is a fixed stack buffer
    // (the class has at most 65 distinct bytes), so estimating a message
    // allocates nothing — this runs per message on hot admission paths.
    let mut run_len: usize = 0;
    let mut seen = [false; 128];
    let mut touched = [0u8; 128];
    let mut touched_len: usize = 0;
    for ch in text.chars() {
        total_chars += 1;
        if ('\u{3000}'..='\u{ffef}').contains(&ch) {
            cjk += 1;
        }
        if ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=' {
            let byte = ch as u8;
            if !seen[byte as usize] {
                seen[byte as usize] = true;
                touched[touched_len] = byte;
                touched_len += 1;
            }
            run_len += 1;
        } else if run_len > 0 {
            if run_len >= 40 && touched_len >= 16 {
                dense_chars += run_len;
            }
            for &byte in &touched[..touched_len] {
                seen[byte as usize] = false;
            }
            touched_len = 0;
            run_len = 0;
        }
    }
    if run_len >= 40 && touched_len >= 16 {
        dense_chars += run_len;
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
/// Retained as the executable specification for [`StreamingWavProbe`]: the
/// streaming parser must reach the same byte-rate/data-size decision.
#[cfg(test)]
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

/// Streaming equivalent of the slice-based WAV header probe: consumes
/// decoded bytes in order, retaining only chunk headers and the `fmt `
/// body's byte-rate field and skipping chunk bodies by count. Mirrors the
/// slice probe exactly, including the `fmt ` minimum size, the odd-size
/// padding byte, ignoring a truncated `fmt ` body, and stopping once both
/// the byte rate and the `data` size are known.
struct StreamingWavProbe {
    state: WavProbeState,
    byte_rate: Option<u32>,
    data_size: Option<u32>,
    dead: bool,
}

enum WavProbeState {
    Riff {
        pos: u8,
    },
    ChunkHeader {
        buf: [u8; 8],
        filled: u8,
    },
    FmtBody {
        captured: u8,
        rate: [u8; 4],
        skip_after: u64,
    },
    Skip {
        remaining: u64,
    },
    Done,
}

impl StreamingWavProbe {
    fn new() -> Self {
        Self {
            state: WavProbeState::Riff { pos: 0 },
            byte_rate: None,
            data_size: None,
            dead: false,
        }
    }

    fn complete(&self) -> bool {
        self.byte_rate.is_some() && self.data_size.is_some()
    }

    fn feed(&mut self, mut bytes: &[u8]) {
        while !bytes.is_empty() && !self.dead {
            match &mut self.state {
                WavProbeState::Done => return,
                WavProbeState::Riff { pos } => {
                    let p = *pos;
                    let expected = match p {
                        0..=3 => b"RIFF"[p as usize],
                        4..=7 => bytes[0],
                        _ => b"WAVE"[(p - 8) as usize],
                    };
                    if bytes[0] != expected {
                        self.dead = true;
                        return;
                    }
                    *pos += 1;
                    bytes = &bytes[1..];
                    if *pos == 12 {
                        self.state = WavProbeState::ChunkHeader {
                            buf: [0; 8],
                            filled: 0,
                        };
                    }
                }
                WavProbeState::ChunkHeader { buf, filled } => {
                    let take = (8 - *filled as usize).min(bytes.len());
                    buf[*filled as usize..*filled as usize + take].copy_from_slice(&bytes[..take]);
                    *filled += take as u8;
                    bytes = &bytes[take..];
                    if *filled == 8 {
                        let chunk_id = [buf[0], buf[1], buf[2], buf[3]];
                        let chunk_size = u32::from_le_bytes([buf[4], buf[5], buf[6], buf[7]]);
                        let skip_total = u64::from(chunk_size) + u64::from(chunk_size % 2 == 1);
                        if &chunk_id == b"fmt " && chunk_size >= 16 {
                            self.state = WavProbeState::FmtBody {
                                captured: 0,
                                rate: [0; 4],
                                skip_after: skip_total - 16,
                            };
                        } else {
                            if &chunk_id == b"data" {
                                self.data_size = Some(chunk_size);
                            }
                            self.state = if self.complete() {
                                WavProbeState::Done
                            } else if skip_total == 0 {
                                WavProbeState::ChunkHeader {
                                    buf: [0; 8],
                                    filled: 0,
                                }
                            } else {
                                WavProbeState::Skip {
                                    remaining: skip_total,
                                }
                            };
                        }
                    }
                }
                WavProbeState::FmtBody {
                    captured,
                    rate,
                    skip_after,
                } => {
                    let take = (16 - *captured as usize).min(bytes.len());
                    let start_pos = *captured as usize;
                    for (i, &b) in bytes[..take].iter().enumerate() {
                        let body_pos = start_pos + i;
                        if (8..12).contains(&body_pos) {
                            rate[body_pos - 8] = b;
                        }
                    }
                    *captured += take as u8;
                    bytes = &bytes[take..];
                    if *captured == 16 {
                        let br = u32::from_le_bytes(*rate);
                        if br > 0 {
                            self.byte_rate = Some(br);
                        }
                        let rest = *skip_after;
                        self.state = if self.complete() {
                            WavProbeState::Done
                        } else if rest == 0 {
                            WavProbeState::ChunkHeader {
                                buf: [0; 8],
                                filled: 0,
                            }
                        } else {
                            WavProbeState::Skip { remaining: rest }
                        };
                    }
                }
                WavProbeState::Skip { remaining } => {
                    let take = (*remaining as usize).min(bytes.len());
                    *remaining -= take as u64;
                    bytes = &bytes[take..];
                    if *remaining == 0 {
                        self.state = WavProbeState::ChunkHeader {
                            buf: [0; 8],
                            filled: 0,
                        };
                    }
                }
            }
        }
    }
}

fn base64_value(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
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
            if url
                .as_bytes()
                .get(..5)
                .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
            {
                if let Some((meta, data)) = url.split_once(',') {
                    let fmt = meta
                        .get(5..)
                        .unwrap_or("")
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
    // Streaming equivalent of the previous whole-payload decode: clean the
    // base64 text on the fly (ASCII whitespace skipped, exactly as the
    // retired `chars().filter().collect()` + `STANDARD.decode` pair saw it),
    // decode quanta straight into the WAV header probe, and keep only
    // validating the tail once the probe is complete. Canonical STANDARD
    // rules are reproduced exactly: total cleaned length a multiple of 4,
    // `=` only as one or two trailing pads with no alphabet after them, and
    // zero discarded trailing bits in the last alphabet character before
    // the pads. Any violation falls back to the same `char_len(payload)/4`
    // estimate the decode-error path produced; the decoded-length >= 44
    // gate reproduces the slice probe's upfront length check.
    let mut probe = StreamingWavProbe::new();
    let mut quantum = [0u8; 4];
    let mut slots = 0usize;
    let mut cleaned_total = 0usize;
    let mut pad_count = 0usize;
    let mut last_alpha_value = 0u8;
    let mut pre_pad_value: Option<u8> = None;
    let mut invalid = false;
    let mut decoding = true;
    for &byte in payload.as_bytes() {
        if byte.is_ascii_whitespace() {
            continue;
        }
        cleaned_total += 1;
        if byte == b'=' {
            if pad_count == 0 {
                pre_pad_value = Some(last_alpha_value);
            }
            pad_count += 1;
            if pad_count > 2 {
                invalid = true;
                break;
            }
            slots += 1;
            if slots == 4 {
                if decoding {
                    let decoded = [
                        (quantum[0] << 2) | (quantum[1] >> 4),
                        ((quantum[1] & 0x0f) << 4) | (quantum[2] >> 2),
                        ((quantum[2] & 0x03) << 6) | quantum[3],
                    ];
                    let keep = 3 - pad_count;
                    probe.feed(&decoded[..keep]);
                    if probe.complete() {
                        decoding = false;
                    }
                }
                slots = 0;
            }
            continue;
        }
        let Some(value) = base64_value(byte) else {
            invalid = true;
            break;
        };
        if pad_count > 0 {
            invalid = true;
            break;
        }
        last_alpha_value = value;
        quantum[slots] = value;
        slots += 1;
        if slots == 4 {
            if decoding {
                let decoded = [
                    (quantum[0] << 2) | (quantum[1] >> 4),
                    ((quantum[1] & 0x0f) << 4) | (quantum[2] >> 2),
                    ((quantum[2] & 0x03) << 6) | quantum[3],
                ];
                probe.feed(&decoded);
                if probe.complete() {
                    decoding = false;
                }
            }
            slots = 0;
        }
    }
    if !invalid && cleaned_total % 4 != 0 {
        invalid = true;
    }
    if !invalid && pad_count > 0 {
        let trailing_bits_ok = match pad_count {
            1 => pre_pad_value.is_some_and(|v| v & 0x03 == 0),
            2 => pre_pad_value.is_some_and(|v| v & 0x0f == 0),
            _ => false,
        };
        if !trailing_bits_ok {
            invalid = true;
        }
    }
    if !invalid {
        if let (Some(byte_rate), Some(data_size)) = (probe.byte_rate, probe.data_size) {
            let decoded_len = (cleaned_total / 4) * 3 - pad_count;
            if decoded_len >= 44 && byte_rate > 0 && data_size > 0 {
                let dur = f64::from(data_size) / f64::from(byte_rate);
                if dur > 0.0 {
                    return ((dur * 10.0).ceil() as usize).max(1);
                }
            }
        }
    }
    (char_len(payload) / 4).max(1)
}

/// Token estimate of one content field value (string, or block array with
/// text/image/audio blocks). Shared by [`estimate_msg_tokens`] and by
/// callers that price a bare content value without synthesizing a message.
pub(crate) fn estimate_field_tokens(val: &Value) -> usize {
    if !py_is_truthy(val) {
        return 0;
    }
    match val {
        Value::String(s) => cheap_estimate_text(s),
        Value::Array(blocks) => {
            let mut tokens = 0usize;
            for block in blocks {
                let Some(bobj) = block.as_object() else {
                    continue;
                };
                match bobj.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        if let Some(t) = bobj.get("text").and_then(Value::as_str) {
                            tokens += cheap_estimate_text(t);
                        }
                    }
                    Some("image_url") => {
                        tokens += image_block_tokens(block);
                    }
                    Some("input_audio") => {
                        tokens += estimate_audio_tokens(block);
                    }
                    _ => {}
                }
            }
            tokens
        }
        _ => 0,
    }
}

/// Exact port of `_tokens._estimate_message_tokens(msg)`.
pub fn estimate_msg_tokens(msg: &Value) -> usize {
    let Some(obj) = msg.as_object() else {
        return 0;
    };
    let mut text_tokens = 0usize;
    for field in ["content", "reasoning_content"] {
        let Some(val) = obj.get(field) else {
            continue;
        };
        text_tokens += estimate_field_tokens(val);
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
    text_tokens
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

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    /// The retired whole-payload implementation, kept as the oracle the
    /// streaming decoder must match token-for-token.
    fn reference_estimate(payload: &str) -> usize {
        if payload.is_empty() {
            return 0;
        }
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

    fn estimate(payload: &str) -> usize {
        estimate_audio_tokens(&serde_json::json!({
            "input_audio": {"data": payload, "format": "wav"}
        }))
    }

    fn assert_matches_reference(payload: &str) {
        assert_eq!(
            estimate(payload),
            reference_estimate(payload),
            "payload prefix: {:?}",
            &payload[..payload.len().min(48)]
        );
    }

    fn chunk(id: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(id);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(0);
        }
        out
    }

    fn fmt_body(byte_rate: u32, extra: &[u8]) -> Vec<u8> {
        let mut body = vec![0u8; 16];
        body[8..12].copy_from_slice(&byte_rate.to_le_bytes());
        body.extend_from_slice(extra);
        body
    }

    fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
        let mut body = Vec::new();
        for c in chunks {
            body.extend_from_slice(c);
        }
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&((body.len() + 4) as u32).to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(&body);
        out
    }

    fn encode(raw: &[u8]) -> String {
        base64::engine::general_purpose::STANDARD.encode(raw)
    }

    #[test]
    fn streaming_audio_estimate_matches_whole_decode_on_wav_shapes() {
        // Standard fmt -> data (body present, duration from headers).
        let standard = wav(&[
            chunk(b"fmt ", &fmt_body(8000, &[])),
            chunk(b"data", &vec![0u8; 16_000]),
        ]);
        assert_matches_reference(&encode(&standard));
        assert_eq!(estimate(&encode(&standard)), 20);

        // Data header before fmt; odd-sized data chunk (padding byte).
        let data_first = wav(&[
            chunk(b"data", &[1, 2, 3, 4, 5]),
            chunk(b"fmt ", &fmt_body(8000, &[])),
        ]);
        // Declared data size (5) drives duration even though fmt follows.
        assert_matches_reference(&encode(&data_first));

        // LIST chunk with odd size before fmt.
        let listy = wav(&[
            chunk(b"LIST", &[9u8; 5]),
            chunk(b"fmt ", &fmt_body(4000, &[])),
            chunk(b"data", &vec![0u8; 4000]),
        ]);
        assert_matches_reference(&encode(&listy));
        assert_eq!(estimate(&encode(&listy)), 10);

        // fmt with extension bytes (size 18).
        let fmt18 = wav(&[
            chunk(b"fmt ", &fmt_body(8000, &[7, 7])),
            chunk(b"data", &vec![0u8; 8000]),
        ]);
        assert_matches_reference(&encode(&fmt18));

        // Headers only: declared data size, no body bytes. Encoded length
        // exercises both padding shapes (46 bytes -> "==", 44 -> "=").
        let mut headers_46 = wav(&[
            chunk(b"fmt ", &fmt_body(8000, &[7, 7])),
            chunk(b"data", &[]),
        ]);
        out_data_size(&mut headers_46, 8000);
        assert_matches_reference(&encode(&headers_46));
        let headers_44 = wav(&[chunk(b"fmt ", &fmt_body(8000, &[])), chunk(b"data", &[])]);
        assert_matches_reference(&encode(&headers_44));

        // fmt too small (< 16), zero byte rate, zero data size: fallbacks.
        let fmt14 = wav(&[chunk(b"fmt ", &[0u8; 14]), chunk(b"data", &vec![0u8; 8000])]);
        assert_matches_reference(&encode(&fmt14));
        let rate0 = wav(&[
            chunk(b"fmt ", &fmt_body(0, &[])),
            chunk(b"data", &vec![0u8; 8000]),
        ]);
        assert_matches_reference(&encode(&rate0));
        let data0 = wav(&[chunk(b"fmt ", &fmt_body(8000, &[])), chunk(b"data", &[])]);
        assert_matches_reference(&encode(&data0));

        // Truncated fmt body and truncated file.
        let full = wav(&[
            chunk(b"fmt ", &fmt_body(8000, &[])),
            chunk(b"data", &vec![0u8; 8000]),
        ]);
        assert_matches_reference(&encode(&full[..30]));
        assert_matches_reference(&encode(&full[..43]));

        // Non-WAV and invalid inputs.
        assert_matches_reference(&encode(b"hello world hello world"));
        assert_matches_reference(&encode(&[0xff, 0xfb, 0x90, 0x00, 0x01, 0x02]));
        assert_matches_reference("not base64 * at all");
        assert_matches_reference(" \n\t ");
        assert_matches_reference("");
    }

    fn out_data_size(raw: &mut [u8], size: u32) {
        // fmt(18) chunk ends at 12 + 8 + 18 = 38; data size field at 42.
        raw[42..46].copy_from_slice(&size.to_le_bytes());
    }

    #[test]
    fn streaming_audio_estimate_matches_on_whitespace_and_padding_mutations() {
        let raw = wav(&[
            chunk(b"fmt ", &fmt_body(8000, &[])),
            chunk(b"data", &vec![0u8; 8000]),
        ]);
        let encoded = encode(&raw);
        // ASCII whitespace interspersed (mirrors the retired filter).
        let mut spaced = String::new();
        for (i, c) in encoded.chars().enumerate() {
            if i % 7 == 0 {
                spaced.push('\n');
            }
            spaced.push(c);
        }
        assert_matches_reference(&spaced);
        assert_eq!(estimate(&spaced), estimate(&encoded));

        // Trailing-bit corruption of the final padded quantum, padding
        // stripped, valid quantum appended after padding, '=' moved early:
        // every mutation must fall back exactly as the reference decode does.
        let mut cases: Vec<String> = Vec::new();
        if let Some(stripped) = encoded.strip_suffix('=') {
            cases.push(stripped.to_string());
        }
        cases.push(format!("{encoded}QUJD"));
        cases.push(format!("{}*{}", &encoded[..10], &encoded[10..]));
        cases.push(format!("QUJD={}", &encoded[5..]));
        // Non-zero discarded bits when the payload ends in "==".
        let mut padded = encode(&raw[..raw.len() - 1]);
        if padded.ends_with("==") {
            let idx = padded.len() - 3;
            let b = padded.as_bytes()[idx];
            let replacement = if b == b'A' { b'B' } else { b'A' };
            padded.replace_range(idx..idx + 1, &(replacement as char).to_string());
            cases.push(padded);
        }
        for case in &cases {
            assert_matches_reference(case);
        }
    }

    #[test]
    fn streaming_audio_estimate_matches_reference_on_deterministic_fuzz() {
        // LCG-driven byte strings, encodings, and single-char mutations:
        // a broad equivalence sweep over parser and validation branches.
        let mut state = 0x5eed_u64;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        };
        for trial in 0..240 {
            let len = (next() as usize * 7) % 300;
            let mut raw: Vec<u8> = (0..len).map(|_| next()).collect();
            if trial % 3 == 0 && len >= 36 {
                // Splice a plausible RIFF header so probe branches engage.
                raw[0..4].copy_from_slice(b"RIFF");
                raw[8..12].copy_from_slice(b"WAVE");
                raw[12..16].copy_from_slice(b"fmt ");
                raw[16..20].copy_from_slice(&16u32.to_le_bytes());
                raw[28..32].copy_from_slice(&8000u32.to_le_bytes());
                raw[36..40].copy_from_slice(b"data");
                if len >= 44 {
                    raw[40..44].copy_from_slice(&16000u32.to_le_bytes());
                }
            }
            let mut payload = encode(&raw);
            match trial % 5 {
                1 if !payload.is_empty() => {
                    let at = (next() as usize) % payload.len();
                    payload.replace_range(at..at + 1, "*");
                }
                2 if !payload.is_empty() => {
                    let at = (next() as usize) % payload.len();
                    payload.replace_range(at..at + 1, "=");
                }
                3 => payload = payload[..payload.len() / 2].to_string(),
                4 => {
                    for i in (0..payload.len()).step_by(11) {
                        payload.insert(i, ' ');
                    }
                }
                _ => {}
            }
            assert_matches_reference(&payload);
        }
    }

    /// Straightforward reference for `cheap_estimate_text`: regex dense
    /// runs + explicit CJK count, written independently of the scanner.
    fn cheap_reference(text: &str) -> usize {
        use std::collections::HashSet;
        if text.is_empty() {
            return 0;
        }
        let dense_re = regex::Regex::new(r"[A-Za-z0-9+/=]{40,}").unwrap();
        let mut dense_chars = 0usize;
        for m in dense_re.find_iter(text) {
            let distinct: HashSet<char> = m.as_str().chars().collect();
            if distinct.len() >= 16 {
                dense_chars += m.as_str().chars().count();
            }
        }
        let cjk = text
            .chars()
            .filter(|&c| ('\u{3000}'..='\u{ffef}').contains(&c))
            .count();
        let total = text.chars().count();
        let other = total.saturating_sub(cjk + dense_chars);
        cjk + dense_chars + if other > 0 { other / 3 + 1 } else { 0 }
    }

    #[test]
    fn cheap_estimate_matches_reference_on_deterministic_fuzz() {
        // LCG-driven alphabets mixing dense runs, CJK, separators, symbols.
        let alphabets: Vec<Vec<char>> = vec![
            vec![
                'a', 'B', '1', '+', '/', '=', ' ', '\n', '界', '。', '!', 'z',
            ],
            vec!['x'],
            "abcdefghijklmnopＡ ".chars().collect(),
        ];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = move || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as usize
        };
        for trial in 0..600 {
            let alphabet = &alphabets[trial % alphabets.len()];
            let len = next() % 400;
            let mut text = String::new();
            for _ in 0..len {
                text.push(alphabet[next() % alphabet.len()]);
            }
            assert_eq!(
                super::cheap_estimate_text(&text),
                cheap_reference(&text),
                "trial {trial} text={text:?}"
            );
        }
        // Boundary lengths around the dense-run threshold.
        for distinct in [15usize, 16, 17] {
            for run in [38usize, 39, 40, 41, 80] {
                let seed: String = (0..distinct)
                    .map(|i| char::from(b'a' + (i % 26) as u8))
                    .collect();
                let text = seed.repeat(run / distinct.max(1) + 1)[..run].to_string();
                assert_eq!(
                    super::cheap_estimate_text(&text),
                    cheap_reference(&text),
                    "distinct={distinct} run={run}"
                );
            }
        }
    }
}
