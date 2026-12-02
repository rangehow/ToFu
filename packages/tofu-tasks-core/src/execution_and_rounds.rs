//! Pure-Rust execution, round accounting, write breakdown, streaming progress
//! coalescing/snapshotting, input translation rewriting, committed steer
//! merging, provider wait formatting, tool/search outcome auditing, failure
//! attribution, programmatic escalation, round-prep timing, liveness judging,
//! floor/turn retry policy, round evidence checks, continuation counters,
//! invocation validation, and workspace isolation refusal helpers.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::error::{RpcError, RpcResult};
use crate::policy_and_modes::genuine_user_message_count;

const ENVELOPE_MAX_TOKENS: i64 = 800;
const READ_DROP_WASTE_TOKENS: i64 = 2000;
const MAX_REPAIR_PATTERNS: usize = 8;
const MAX_RETRY_CHAIN: usize = 8;
const MAX_ESCALATION_EVENTS: usize = 8;
const FLOOR_READ_HI: i64 = 90_000;
const FLOOR_WRITE_LO: i64 = 20_000;
const AUTO_TURN_RETRY_MAX: i64 = 3;
const AUTO_TURN_BACKOFF_BASE_S: f64 = 3.0;
const AUTO_TURN_BACKOFF_MAX_S: f64 = 30.0;
const INJECTION_PREVIEW_CHARS: usize = 1200;
const STEER_BLOCK_PREFIX: &str = "injection:user-steer:";
const PARTIAL_STEER_NOTE: &str = "\n[Steered from another server process: only the stored preview of this nonhuman text reached you, so it may be cut off.]";
const TOOL_PROGRESS_CONTRACT_VERSION: &str = "tofu.tool-progress/v1";
const TOOL_PROGRESS_VERSION: i64 = 1;
const ROUND_PREP_LOG_THRESHOLD_SECONDS: f64 = 1.0;

const ROUND_PREP_STEPS: &[&str] = &[
    "round_open",
    "hygiene",
    "compaction",
    "inputs",
    "admission",
    "build_body",
    "accumulator",
    "barrier",
    "dispatch",
    "receipts",
    "request",
];

const AUTO_RETRY_KINDS: &[&str] = &[
    "ratelimit",
    "no_slot",
    "timeout",
    "network",
    "endpoint_unreachable",
    "premature_close",
    "abnormal_stop",
    "server_offline",
    "upstream_error",
    "tool_timeout",
    "context_compaction",
];

const RESERVED_PROGRESS_FIELDS: &[&str] = &[
    "type",
    "contractVersion",
    "version",
    "taskId",
    "roundNum",
    "toolCallId",
    "toolName",
    "seq",
    "stream",
    "chunk",
    "bytes",
    "chars",
    "spooling",
    "truncated",
    "terminalReason",
    "emittedAt",
];

const USAGE_TOKEN_KEYS: &[&str] = &[
    "prompt_tokens",
    "input_tokens",
    "completion_tokens",
    "output_tokens",
    "cache_read_input_tokens",
    "cache_read_tokens",
    "cache_creation_input_tokens",
    "cache_write_tokens",
];

fn is_truthy(val: Option<&Value>) -> bool {
    match val {
        None | Some(Value::Null) | Some(Value::Bool(false)) => false,
        Some(Value::Bool(true)) => true,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_u64().map(|u| u != 0))
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn value_to_py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

fn val_str_or_empty(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) | Some(Value::Bool(false)) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => value_to_py_str(other),
    }
}

fn as_int_like(val: Option<&Value>) -> Option<i64> {
    match val {
        None | Some(Value::Null) => None,
        Some(Value::Bool(b)) => Some(i64::from(*b)),
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok()))
            .or_else(|| {
                n.as_f64()
                    .filter(|f| f.is_finite())
                    .map(|f| f.trunc() as i64)
            }),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn as_strict_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_u64().and_then(|u| i64::try_from(u).ok())),
        _ => None,
    }
}

fn as_finite_f64(val: Option<&Value>) -> Option<f64> {
    match val {
        Some(Value::Number(n)) => n.as_f64().filter(|f| f.is_finite()),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok().filter(|f| f.is_finite()),
        _ => None,
    }
}

fn take_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn tail_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    s.chars().skip(count - max_chars).collect()
}

fn py_round_i64(v: f64) -> i64 {
    v.round_ties_even() as i64
}

fn py_round_digits(v: f64, digits: i32) -> f64 {
    let scale = 10_f64.powi(digits);
    let r = (v * scale).round_ties_even() / scale;
    if r == 0.0 {
        0.0
    } else {
        r
    }
}

fn format_commas(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        #[allow(clippy::manual_is_multiple_of)]
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn string_set_from(val: Option<&Value>) -> HashSet<String> {
    val.and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

// ═══════════════════════════════════════════════════════════════════════════════
//  1. write_breakdown.py
// ═══════════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn compute_write_breakdown(
    write: i64,
    cur_read: i64,
    prev_read: i64,
    prev_output_in: i64,
    tool_rounds: &[Value],
    round_num: i64,
    cache_break: &Value,
) -> Value {
    if write <= 0 {
        return Value::Null;
    }
    let prev_llm_round = round_num - 1;
    let mut tool_results: i64 = 0;
    for r in tool_rounds {
        let Some(obj) = r.as_object() else {
            continue;
        };
        if as_strict_int(obj.get("llmRound")) == Some(prev_llm_round) {
            if let Some(tt) = obj.get("toolTokens").and_then(Value::as_f64) {
                if tt > 0.0 && !obj.get("toolTokens").is_some_and(Value::is_boolean) {
                    tool_results += tt.trunc() as i64;
                }
            }
        }
    }
    let mut prev_output = prev_output_in;
    let read_drop = (prev_read - cur_read).max(0);
    let measured = tool_results + prev_output;
    let capped = measured > write;
    let residual = if capped {
        tool_results = if measured != 0 {
            py_round_i64((write as f64) * (tool_results as f64) / (measured as f64))
        } else {
            0
        };
        prev_output = write - tool_results;
        0
    } else {
        write - tool_results - prev_output
    };

    let mut recache_body = 0i64;
    let mut context_write = 0i64;
    let mut envelope = residual;
    if residual > ENVELOPE_MAX_TOKENS {
        envelope = ENVELOPE_MAX_TOKENS;
        let excess = residual - envelope;
        if is_truthy(Some(cache_break)) {
            recache_body = excess;
        } else if read_drop >= READ_DROP_WASTE_TOKENS {
            recache_body = excess.min(read_drop);
            context_write = excess - recache_body;
        } else {
            context_write = excess;
        }
    }

    let recache_cause = if cache_break.is_object() {
        cache_break.clone()
    } else if recache_body > 0 {
        json!({
            "no_cache_reuse": format!("cache_read 较上一轮下降 {read_drop} tok（重写分配为估算，原因未确认）")
        })
    } else {
        json!({})
    };

    json!({
        "write": write,
        "allocation": "estimated",
        "totalsSource": "provider_usage",
        "envelopeMaxTokens": ENVELOPE_MAX_TOKENS,
        "prevRead": prev_read,
        "read": cur_read,
        "toolResults": tool_results,
        "prevOutput": prev_output,
        "contextWrite": context_write,
        "recacheBody": recache_body,
        "envelope": envelope,
        "readDrop": read_drop,
        "recacheCause": recache_cause,
        "capped": capped,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  2. tool_runtime/progress.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn merge_progress_buffer(buffer: &[Value]) -> Vec<Value> {
    let mut merged: Vec<Value> = Vec::new();
    let mut cur_stream: Option<String> = None;
    let mut cur_text = String::new();
    let mut cur_count: i64 = 0;
    let mut cur_fields: Map<String, Value> = Map::new();

    for entry in buffer {
        let Some(arr) = entry.as_array() else {
            continue;
        };
        if arr.len() < 3 {
            continue;
        }
        let stream = arr[0].as_str().unwrap_or("").to_string();
        let text = arr[1].as_str().unwrap_or("");
        let fields = arr[2].as_object();
        if cur_stream.as_deref() == Some(stream.as_str()) {
            cur_text.push_str(text);
            cur_count += 1;
            if let Some(f) = fields {
                for (k, v) in f {
                    cur_fields.insert(k.clone(), v.clone());
                }
            }
        } else {
            if let Some(prev_stream) = cur_stream.take() {
                merged.push(json!([
                    prev_stream,
                    cur_text,
                    cur_count,
                    Value::Object(cur_fields)
                ]));
                cur_text = String::new();
                cur_fields = Map::new();
            }
            cur_stream = Some(stream);
            cur_text.push_str(text);
            cur_count = 1;
            if let Some(f) = fields {
                cur_fields = f.clone();
            }
        }
    }
    if let Some(prev_stream) = cur_stream {
        merged.push(json!([
            prev_stream,
            cur_text,
            cur_count,
            Value::Object(cur_fields)
        ]));
    }
    merged
}

pub fn update_bounded_snapshot(
    mut prefix: String,
    mut suffix: String,
    mut total_chars: usize,
    prefix_limit: usize,
    suffix_limit: usize,
    snapshot_limit: usize,
    texts: &[String],
) -> Value {
    for text in texts {
        if text.is_empty() {
            continue;
        }
        let text_len = text.chars().count();
        total_chars += text_len;
        let prefix_len = prefix.chars().count();
        let rem_str: String = if prefix_limit > prefix_len {
            let room = prefix_limit - prefix_len;
            prefix.extend(text.chars().take(room));
            text.chars().skip(room).collect()
        } else {
            text.clone()
        };
        if !rem_str.is_empty() {
            let mut combined = suffix;
            combined.push_str(&rem_str);
            suffix = tail_chars(&combined, suffix_limit);
        }
    }
    let truncated = total_chars > snapshot_limit;
    let rendered = render_bounded_snapshot(&prefix, &suffix, total_chars, snapshot_limit);
    json!({
        "prefix": prefix,
        "suffix": suffix,
        "total_chars": total_chars as i64,
        "truncated": truncated,
        "rendered": rendered,
    })
}

pub fn render_bounded_snapshot(
    prefix: &str,
    suffix: &str,
    total_chars: usize,
    snapshot_limit: usize,
) -> String {
    if total_chars <= snapshot_limit {
        return format!("{prefix}{suffix}");
    }
    let marker = format!(
        "\n\n… [live output truncated: {} chars total] …\n\n",
        format_commas(total_chars)
    );
    let marker_len = marker.chars().count();
    if marker_len >= snapshot_limit {
        return take_chars(&marker, snapshot_limit);
    }
    let available = snapshot_limit - marker_len;
    let prefix_size = prefix.chars().count().min((available * 3) / 4);
    let suffix_size = available - prefix_size;
    let tail = if suffix_size > 0 {
        tail_chars(suffix, suffix_size)
    } else {
        String::new()
    };
    format!("{}{marker}{tail}", take_chars(prefix, prefix_size))
}

#[allow(clippy::too_many_arguments)]
pub fn build_progress_event_fields(
    task_id: &str,
    round_num: i64,
    tool_call_id: &str,
    tool_name: &str,
    seq: i64,
    stream: &str,
    text: &str,
    raw_count: i64,
    truncated: bool,
    caller_fields: &Map<String, Value>,
    terminal_reason: Option<&str>,
) -> Value {
    let reserved: HashSet<&str> = RESERVED_PROGRESS_FIELDS.iter().copied().collect();
    let mut ev = Map::new();
    for (k, v) in caller_fields {
        if !reserved.contains(k.as_str()) {
            ev.insert(k.clone(), v.clone());
        }
    }
    ev.insert(
        "contractVersion".to_string(),
        Value::String(TOOL_PROGRESS_CONTRACT_VERSION.to_string()),
    );
    ev.insert("version".to_string(), Value::from(TOOL_PROGRESS_VERSION));
    ev.insert("taskId".to_string(), Value::String(task_id.to_string()));
    ev.insert("roundNum".to_string(), Value::from(round_num));
    ev.insert(
        "toolCallId".to_string(),
        Value::String(tool_call_id.to_string()),
    );
    ev.insert("toolName".to_string(), Value::String(tool_name.to_string()));
    ev.insert("seq".to_string(), Value::from(seq));
    ev.insert("stream".to_string(), Value::String(stream.to_string()));
    ev.insert("chunk".to_string(), Value::String(text.to_string()));
    ev.insert("bytes".to_string(), Value::from(text.len() as i64));
    ev.insert(
        "chars".to_string(),
        Value::from(text.chars().count() as i64),
    );
    ev.insert("spooling".to_string(), Value::Bool(raw_count > 1));
    ev.insert("truncated".to_string(), Value::Bool(truncated));
    if let Some(reason) = terminal_reason {
        ev.insert(
            "terminalReason".to_string(),
            Value::String(reason.to_string()),
        );
    }
    Value::Object(ev)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  3. input_translation.py
// ═══════════════════════════════════════════════════════════════════════════════

fn re_notranslate() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)</?(?:notranslate|nt)>").expect("valid notranslate regex"))
}

fn document_separator() -> &'static str {
    static SEP: OnceLock<String> = OnceLock::new();
    SEP.get_or_init(|| format!("\n\n{}", "═".repeat(50)))
}

pub fn strip_notranslate_tags(text: &str) -> String {
    if text.contains("<notranslate>") || text.contains("<nt>") {
        re_notranslate().replace_all(text, "").into_owned()
    } else {
        text.to_string()
    }
}

fn authored_span(text: &str, authored: &str) -> Option<(usize, usize)> {
    if authored.is_empty() {
        return None;
    }
    let sep = document_separator();
    let end = text.find(sep).unwrap_or(text.len());
    if end < authored.len() {
        return None;
    }
    let start = end - authored.len();
    if !text.is_char_boundary(start) || &text[start..end] != authored {
        return None;
    }
    if start > 0 && !text[..start].ends_with("\n\n") {
        return None;
    }
    Some((start, end))
}

fn rewrite_text(text: &str, original: &str, translated: &str) -> Option<String> {
    if authored_span(text, translated).is_some() {
        return Some(text.to_string());
    }
    let (start, end) = authored_span(text, original)?;
    let mut out = String::with_capacity(text.len() - (end - start) + translated.len());
    out.push_str(&text[..start]);
    out.push_str(translated);
    out.push_str(&text[end..]);
    Some(out)
}

pub fn rewrite_input_messages(
    messages: &[Value],
    input_turn_id: &str,
    original: &str,
    translated: &str,
) -> Value {
    let model_orig = strip_notranslate_tags(original);
    let model_trans = strip_notranslate_tags(translated);
    let found = messages.iter().enumerate().rev().find(|(_, item)| {
        item.as_object().is_some_and(|m| {
            m.get("role").and_then(Value::as_str) == Some("user")
                && m.get("_turnId").and_then(Value::as_str) == Some(input_turn_id)
        })
    });
    let Some((msg_idx, msg)) = found else {
        return Value::Null;
    };
    match msg.get("content") {
        Some(Value::String(s)) => {
            let Some(replaced) = rewrite_text(s, &model_orig, &model_trans) else {
                return Value::Null;
            };
            let query = take_chars(&replaced, 500);
            json!({
                "message_index": msg_idx as i64,
                "block_index": Value::Null,
                "new_text": replaced,
                "query": query,
            })
        }
        Some(Value::Array(blocks)) => {
            for (b_idx, block) in blocks.iter().enumerate().rev() {
                let Some(bo) = block.as_object() else {
                    continue;
                };
                if bo.get("type").and_then(Value::as_str) != Some("text") {
                    continue;
                }
                let raw = val_str_or_empty(bo.get("text"));
                if let Some(replaced) = rewrite_text(&raw, &model_orig, &model_trans) {
                    let parts: Vec<String> = blocks
                        .iter()
                        .enumerate()
                        .filter_map(|(i, item)| {
                            let io = item.as_object()?;
                            if io.get("type").and_then(Value::as_str) != Some("text") {
                                return None;
                            }
                            if i == b_idx {
                                Some(replaced.clone())
                            } else {
                                Some(val_str_or_empty(io.get("text")))
                            }
                        })
                        .collect();
                    let query = take_chars(&parts.join(" "), 500);
                    return json!({
                        "message_index": msg_idx as i64,
                        "block_index": b_idx as i64,
                        "new_text": replaced,
                        "query": query,
                    });
                }
            }
            Value::Null
        }
        _ => Value::Null,
    }
}

pub fn model_view_carries(messages: &[Value], text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let authored = strip_notranslate_tags(text);
    for msg in messages.iter().rev() {
        let Some(obj) = msg.as_object() else {
            continue;
        };
        if obj.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        return match obj.get("content") {
            Some(Value::String(s)) => authored_span(s, &authored).is_some(),
            Some(Value::Array(blocks)) => blocks.iter().any(|b| {
                b.as_object()
                    .filter(|m| m.get("type").and_then(Value::as_str) == Some("text"))
                    .is_some_and(|m| {
                        authored_span(&val_str_or_empty(m.get("text")), &authored).is_some()
                    })
            }),
            _ => false,
        };
    }
    false
}

// ═══════════════════════════════════════════════════════════════════════════════
//  4. committed_steers.py
// ═══════════════════════════════════════════════════════════════════════════════

fn committed_item(record: &Map<String, Value>, now_ts: f64) -> Value {
    let block_id = record.get("blockId").and_then(Value::as_str).unwrap_or("");
    let preview = record
        .get("previews")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object);
    let mut text = preview
        .and_then(|p| p.get("text"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let author = record.get("author").and_then(Value::as_object);
    if text.chars().count() >= INJECTION_PREVIEW_CHARS {
        if let Some(authored) = author
            .and_then(|a| a.get("text"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            text = authored.to_string();
        } else {
            text.push_str(PARTIAL_STEER_NOTE);
        }
    }
    let mut message = Map::new();
    message.insert("role".to_string(), Value::String("user".to_string()));
    message.insert("content".to_string(), Value::String(text.clone()));
    if let Some(images) = preview
        .and_then(|p| p.get("images"))
        .and_then(Value::as_array)
    {
        if !images.is_empty() {
            let copied: Vec<Value> = images
                .iter()
                .filter(|img| img.is_object())
                .cloned()
                .collect();
            message.insert("images".to_string(), Value::Array(copied));
        }
    }
    let suffix = block_id
        .strip_prefix(STEER_BLOCK_PREFIX)
        .unwrap_or(block_id);
    let injection_id = {
        let cmd = val_str_or_empty(record.get("commandId"));
        if cmd.is_empty() {
            suffix.to_string()
        } else {
            cmd
        }
    };
    let mut item = Map::new();
    item.insert("value".to_string(), Value::String(text));
    item.insert("priority".to_string(), Value::String("next".to_string()));
    item.insert("mode".to_string(), Value::String("user-steer".to_string()));
    item.insert("agent_id".to_string(), Value::String(String::new()));
    item.insert("enqueued".to_string(), json!(now_ts));
    item.insert("injectionId".to_string(), Value::String(injection_id));
    item.insert("blockId".to_string(), Value::String(block_id.to_string()));
    item.insert("_user_msg".to_string(), Value::Object(message));
    item.insert("_committedSteer".to_string(), Value::Bool(true));
    if let Some(a) = author {
        item.insert("steerAuthor".to_string(), Value::Object(a.clone()));
    }
    Value::Object(item)
}

pub fn pending_committed_steers(
    records: &[Value],
    taken: &HashSet<String>,
    now_ts: f64,
) -> Vec<Value> {
    let mut out = Vec::new();
    for rec in records {
        let Some(obj) = rec.as_object() else {
            continue;
        };
        if obj.get("deliveryState").and_then(Value::as_str) != Some("pending") {
            continue;
        }
        let Some(bid) = obj.get("blockId").and_then(Value::as_str) else {
            continue;
        };
        if !bid.starts_with(STEER_BLOCK_PREFIX) || taken.contains(bid) {
            continue;
        }
        out.push(committed_item(obj, now_ts));
    }
    out
}

pub fn merge_and_order_steers(
    local_items: &[Value],
    records: &[Value],
    taken_in: &HashSet<String>,
    now_ts: f64,
) -> Value {
    let mut taken = taken_in.clone();
    for rec in records {
        if let Some(obj) = rec.as_object() {
            if matches!(
                obj.get("deliveryState").and_then(Value::as_str),
                Some("delivered" | "queued")
            ) {
                if let Some(bid) = obj.get("blockId").and_then(Value::as_str) {
                    taken.insert(bid.to_string());
                }
            }
        }
    }
    let pending = pending_committed_steers(records, &taken, now_ts);
    let mut chosen: Vec<Value> = Vec::new();
    let mut blocks: HashSet<String> = HashSet::new();
    let mut dropped: Vec<String> = Vec::new();
    for item in local_items.iter().chain(pending.iter()) {
        let bid_opt = item
            .as_object()
            .and_then(|m| m.get("blockId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty());
        if let Some(bid) = bid_opt {
            if taken.contains(bid) || blocks.contains(bid) {
                dropped.push(bid.to_string());
                continue;
            }
            blocks.insert(bid.to_string());
        }
        chosen.push(item.clone());
    }
    let mut order: HashMap<String, usize> = HashMap::new();
    for (idx, rec) in records.iter().enumerate() {
        if let Some(bid) = rec.get("blockId").and_then(Value::as_str) {
            order.insert(bid.to_string(), idx);
        }
    }
    let fallback_order = order.len();
    chosen.sort_by_key(|item| {
        item.get("blockId")
            .and_then(Value::as_str)
            .and_then(|bid| order.get(bid).copied())
            .unwrap_or(fallback_order)
    });
    let adopted: Vec<String> = chosen
        .iter()
        .filter(|i| is_truthy(i.get("_committedSteer")))
        .filter_map(|i| i.get("blockId").and_then(Value::as_str).map(str::to_string))
        .collect();
    json!({"chosen": chosen, "adopted": adopted, "dropped": dropped})
}

// ═══════════════════════════════════════════════════════════════════════════════
//  5. provider_wait.py
// ═══════════════════════════════════════════════════════════════════════════════

fn bounded_str(val: Option<&Value>, limit: usize) -> String {
    take_chars(&val_str_or_empty(val), limit)
}

pub fn provider_wait_detail(marker: &Value, clock: &str, elapsed: f64) -> String {
    let model = {
        let m = bounded_str(marker.get("model"), 200);
        if m.is_empty() {
            "model".to_string()
        } else {
            m
        }
    };
    let provider_named = marker
        .get("providerNamed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !provider_named {
        return format!(
            "{model} reached an upstream limit. The provider did not report a reset time; waiting and retrying automatically."
        );
    }
    let elapsed_int = (elapsed.trunc() as i64).max(0);
    let mut detail = format!(
        "{model} reached its upstream usage/quota limit — waiting for the provider window to reset at {clock} ({elapsed_int}s so far). The task continues automatically; no action is needed."
    );
    if is_truthy(marker.get("action")) {
        let hint = {
            let h = bounded_str(marker.get("action_hint"), 200);
            if h.is_empty() {
                "recharge or upgrade the provider plan".to_string()
            } else {
                h
            }
        };
        detail.push_str(&format!(
            " To resume sooner: {hint}. The task keeps waiting either way and continues at the reset."
        ));
    }
    detail
}

pub fn wait_phase_fields(marker: &Value, clock: &str, elapsed: f64) -> Value {
    let model = {
        let m = bounded_str(marker.get("model"), 200);
        if m.is_empty() {
            "model".to_string()
        } else {
            m
        }
    };
    let provider_named = marker
        .get("providerNamed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !provider_named {
        return json!({
            "detail": provider_wait_detail(marker, clock, 0.0),
            "detailKey": "stream.phase.waitingQuotaRecovery",
            "detailArgs": {"model": model},
        });
    }
    let key = if is_truthy(marker.get("action")) {
        "stream.phase.waitingQuotaResetAction"
    } else {
        "stream.phase.waitingQuotaReset"
    };
    json!({
        "detail": provider_wait_detail(marker, clock, elapsed),
        "detailKey": key,
        "detailArgs": {
            "model": model,
            "elapsed": (elapsed.trunc() as i64).max(0),
            "until": clock,
        },
    })
}

pub fn build_provider_wait_snapshot(marker: &Value, clock: &str, now: f64) -> Value {
    let Some(until) = as_finite_f64(marker.get("until")) else {
        return Value::Null;
    };
    if until <= now {
        return Value::Null;
    }
    let since = as_finite_f64(marker.get("since")).unwrap_or(now);
    let next_check = until;
    let reset = as_finite_f64(marker.get("providerResetAt"))
        .filter(|&v| v != 0.0)
        .unwrap_or(next_check);
    let named = marker
        .get("providerNamed")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut out = Map::new();
    out.insert(
        "reason".to_string(),
        Value::String(val_str_or_empty(marker.get("reason"))),
    );
    out.insert(
        "model".to_string(),
        Value::String(val_str_or_empty(marker.get("model"))),
    );
    out.insert(
        "provider".to_string(),
        Value::String(val_str_or_empty(marker.get("provider"))),
    );
    out.insert("since".to_string(), json!(since));
    if named {
        out.insert("until".to_string(), json!(reset));
        out.insert(
            "secondsRemaining".to_string(),
            json!(py_round_digits(reset - now, 1).max(0.0)),
        );
    }
    if !named || next_check < reset {
        out.insert("nextCheckAt".to_string(), json!(next_check));
    }
    out.insert(
        "requiresUserAction".to_string(),
        Value::Bool(named && is_truthy(marker.get("action"))),
    );
    out.insert(
        "action".to_string(),
        Value::String(val_str_or_empty(marker.get("action"))),
    );
    out.insert(
        "detail".to_string(),
        Value::String(provider_wait_detail(marker, clock, (now - since).max(0.0))),
    );
    Value::Object(out)
}

#[allow(clippy::too_many_arguments)]
pub fn build_provider_wait_marker(
    seconds: f64,
    now: f64,
    reason: &str,
    model: &str,
    provider: &str,
    action: &str,
    action_hint: &str,
    provider_named: bool,
    provider_reset_at: Option<f64>,
) -> Value {
    let r = take_chars(reason, 32);
    let mut marker = Map::new();
    marker.insert(
        "reason".to_string(),
        Value::String(if r.is_empty() {
            "provider_window".to_string()
        } else {
            r
        }),
    );
    marker.insert("model".to_string(), Value::String(take_chars(model, 200)));
    marker.insert(
        "provider".to_string(),
        Value::String(take_chars(provider, 200)),
    );
    marker.insert("since".to_string(), json!(now));
    let mut until = now + seconds;
    if provider_named {
        if let Some(pra) = provider_reset_at {
            until = until.min(pra);
            marker.insert("providerResetAt".to_string(), json!(pra));
        }
    }
    marker.insert("until".to_string(), json!(until));
    marker.insert("providerNamed".to_string(), Value::Bool(provider_named));
    marker.insert("action".to_string(), Value::String(take_chars(action, 32)));
    marker.insert(
        "action_hint".to_string(),
        Value::String(take_chars(action_hint, 200)),
    );
    Value::Object(marker)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  6. tool_call_outcome.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn build_round_outcome_detail(
    base: &Map<String, Value>,
    round_entry: &Map<String, Value>,
    status: &str,
    rejection: Option<&Map<String, Value>>,
    typed_error_fields: &Map<String, Value>,
    outcome_statuses: &HashSet<String>,
) -> Value {
    let mut detail = base.clone();
    detail.insert(
        "tool".to_string(),
        Value::String(val_str_or_empty(round_entry.get("toolName"))),
    );
    detail.insert("status".to_string(), Value::String(status.to_string()));
    let source = val_str_or_empty(round_entry.get("source"));
    if !source.is_empty() {
        detail.insert("source".to_string(), Value::String(source));
    }
    if is_truthy(round_entry.get("_programCallId")) {
        detail.insert("program_child".to_string(), Value::Bool(true));
    }
    if status == "rejected" {
        detail.insert("outcome".to_string(), Value::String("rejected".to_string()));
        if let Some(rej) = rejection {
            let kind = val_str_or_empty(rej.get("kind"));
            if !kind.is_empty() {
                detail.insert("rejection_kind".to_string(), Value::String(kind));
            }
            let attempted = val_str_or_empty(rej.get("attempted"));
            if !attempted.is_empty() {
                detail.insert("attempted".to_string(), Value::String(attempted));
            }
        }
    } else if status == "done" {
        let patterns: Vec<Value> = round_entry
            .get("_repaired")
            .and_then(Value::as_object)
            .and_then(|r| r.get("patterns"))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .take(MAX_REPAIR_PATTERNS)
                    .map(|p| Value::String(value_to_py_str(p)))
                    .collect()
            })
            .unwrap_or_default();
        if !patterns.is_empty() {
            detail.insert("outcome".to_string(), Value::String("repaired".to_string()));
            detail.insert("repairs".to_string(), Value::Array(patterns));
        } else {
            detail.insert("outcome".to_string(), Value::String("ok".to_string()));
        }
    } else {
        let outcome = if outcome_statuses.contains(status) {
            status
        } else {
            "error"
        };
        detail.insert("outcome".to_string(), Value::String(outcome.to_string()));
        for (k, v) in typed_error_fields {
            detail.insert(k.clone(), v.clone());
        }
    }
    Value::Object(detail)
}

pub fn build_gateway_rejected_detail(
    base: &Map<String, Value>,
    error: &Map<String, Value>,
    source: &str,
) -> Value {
    let mut detail = base.clone();
    let code = val_str_or_empty(error.get("code"));
    detail.insert(
        "tool".to_string(),
        Value::String(val_str_or_empty(error.get("name"))),
    );
    detail.insert("status".to_string(), Value::String("rejected".to_string()));
    detail.insert("outcome".to_string(), Value::String("rejected".to_string()));
    detail.insert(
        "rejection_kind".to_string(),
        Value::String(if code.is_empty() {
            "gateway".to_string()
        } else {
            format!("gateway_{code}")
        }),
    );
    detail.insert("source".to_string(), Value::String(source.to_string()));
    let attempted = val_str_or_empty(error.get("attempted"));
    if !attempted.is_empty() {
        detail.insert("attempted".to_string(), Value::String(attempted));
    }
    Value::Object(detail)
}

pub fn build_program_outcome_detail(
    base: &Map<String, Value>,
    run: &Map<String, Value>,
    backend: &str,
    status: &str,
) -> Value {
    let children: Vec<&Map<String, Value>> = run
        .get("childCalls")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let rejected_children = children
        .iter()
        .filter(|c| c.get("status").and_then(Value::as_str) == Some("rejected"))
        .count() as i64;
    let syntax_repairs = run
        .get("syntaxRepairs")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0) as i64;
    let t_end = as_int_like(run.get("tEnd")).unwrap_or(0);
    let t_start = as_int_like(run.get("tStart")).unwrap_or(0);
    let mut detail = base.clone();
    detail.insert("backend".to_string(), Value::String(backend.to_string()));
    detail.insert("status".to_string(), Value::String(status.to_string()));
    detail.insert("children".to_string(), Value::from(children.len() as i64));
    detail.insert(
        "rejected_children".to_string(),
        Value::from(rejected_children),
    );
    detail.insert("syntax_repairs".to_string(), Value::from(syntax_repairs));
    detail.insert(
        "duration_ms".to_string(),
        Value::from((t_end - t_start).max(0)),
    );
    if let Some(err) = run.get("error").and_then(Value::as_object) {
        let ec = {
            let c = val_str_or_empty(err.get("code"));
            if c.is_empty() {
                val_str_or_empty(err.get("kind"))
            } else {
                c
            }
        };
        if !ec.is_empty() {
            detail.insert("error_code".to_string(), Value::String(ec));
        }
    }
    Value::Object(detail)
}

// ═══════════════════════════════════════════════════════════════════════════════
//  7. failure_attribution.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn build_failure_attribution(
    active_round_num: Option<i64>,
    phase: &str,
    tool_name: &str,
    tool_call_id: &str,
    calls: &[Value],
    batch_keys: &[Value],
    terminal_statuses: &HashSet<String>,
) -> Value {
    let mut attr = Map::new();
    if let Some(rn) = active_round_num {
        if rn >= 0 {
            attr.insert("roundNum".to_string(), Value::from(rn + 1));
        }
    }
    if !phase.is_empty() {
        attr.insert("phase".to_string(), Value::String(take_chars(phase, 64)));
    }
    if !tool_name.is_empty() {
        attr.insert(
            "toolName".to_string(),
            Value::String(take_chars(tool_name, 128)),
        );
    }
    if !tool_call_id.is_empty() {
        attr.insert(
            "toolCallId".to_string(),
            Value::String(take_chars(tool_call_id, 128)),
        );
    }
    if !attr.contains_key("toolName")
        && !attr.contains_key("toolCallId")
        && !calls.is_empty()
        && calls.len() == batch_keys.len()
    {
        let last_key = &batch_keys[batch_keys.len() - 1];
        let batch: Vec<&Map<String, Value>> = calls
            .iter()
            .zip(batch_keys.iter())
            .filter(|(_, k)| *k == last_key)
            .filter_map(|(r, _)| r.as_object())
            .collect();
        let is_failed = |s: &str| matches!(s, "error" | "failed" | "timeout" | "rejected");
        let in_flight = batch.iter().find(|r| {
            let st = val_str_or_empty(r.get("status"));
            !terminal_statuses.contains(&st) && !is_failed(&st)
        });
        let failed = batch
            .iter()
            .rev()
            .find(|r| is_failed(&val_str_or_empty(r.get("status"))));
        if let Some(selected) = in_flight.or(failed) {
            if let Some(tn) = selected
                .get("toolName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                attr.insert("toolName".to_string(), Value::String(take_chars(tn, 128)));
            }
            if let Some(tcid) = selected
                .get("toolCallId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                attr.insert(
                    "toolCallId".to_string(),
                    Value::String(take_chars(tcid, 128)),
                );
            }
        }
    }
    Value::Object(attr)
}

pub fn append_turn_retry_receipt(
    chain: &[Value],
    attempt: i64,
    kind: &str,
    backoff_s: f64,
    now_ts: f64,
    error: &Value,
) -> Vec<Value> {
    let mut next: Vec<Value> = chain.to_vec();
    let k = if kind.is_empty() { "generic" } else { kind };
    let mut receipt = Map::new();
    receipt.insert("attempt".to_string(), Value::from(attempt));
    receipt.insert("kind".to_string(), Value::String(take_chars(k, 64)));
    receipt.insert(
        "backoff_s".to_string(),
        json!(py_round_digits(backoff_s, 2)),
    );
    receipt.insert("at".to_string(), json!(py_round_digits(now_ts, 3)));
    if let Some(err) = error.as_object() {
        if let Some(detail) = err
            .get("detail")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            receipt.insert("detail".to_string(), Value::String(take_chars(detail, 300)));
        }
        if let Some(attr) = err
            .get("failureAttribution")
            .and_then(Value::as_object)
            .filter(|m| !m.is_empty())
        {
            receipt.insert(
                "failureAttribution".to_string(),
                Value::Object(attr.clone()),
            );
        }
    }
    next.push(Value::Object(receipt));
    if next.len() > MAX_RETRY_CHAIN {
        next = next.split_off(next.len() - MAX_RETRY_CHAIN);
    }
    next
}

// ═══════════════════════════════════════════════════════════════════════════════
//  8. programmatic_escalation.py
// ═══════════════════════════════════════════════════════════════════════════════

fn push_bounded_event(events: &[Value], ev: Value) -> Vec<Value> {
    let mut out = events.to_vec();
    out.push(ev);
    if out.len() > MAX_ESCALATION_EVENTS {
        out = out.split_off(out.len() - MAX_ESCALATION_EVENTS);
    }
    out
}

pub fn activate_serial_gateway_transition(
    current_policy: &str,
    existing_state: &Value,
    events: &[Value],
    messages: Option<&[Value]>,
    round_num: i64,
    chain: &[String],
) -> Value {
    if current_policy != "serial_gateway" {
        return json!({"activated": false});
    }
    if existing_state.as_object().is_some_and(|s| {
        matches!(
            s.get("status").and_then(Value::as_str),
            Some("pending" | "served")
        )
    }) {
        return json!({"activated": false});
    }
    let slice = if chain.len() > 6 {
        &chain[chain.len() - 6..]
    } else {
        chain
    };
    let bounded: Vec<String> = slice
        .iter()
        .filter(|s| !s.is_empty())
        .map(|s| take_chars(s, 128))
        .collect();
    if bounded.is_empty() {
        return json!({"activated": false});
    }
    let after_round = (round_num + 1).max(1);
    let target_round = (round_num + 2).max(1);
    let msg_count = messages.map(|m| m.len() as i64).unwrap_or(0);
    let genuine = messages.map(genuine_user_message_count).unwrap_or(0);
    let state = json!({
        "status": "pending",
        "activatedAfterRound": after_round,
        "targetRound": target_round,
        "messageCount": msg_count,
        "genuineUserMessageCount": genuine,
        "chainLength": bounded.len() as i64,
        "tools": bounded,
    });
    let next_events = push_bounded_event(
        events,
        json!({
            "kind": "activated",
            "afterRound": after_round,
            "targetRound": target_round,
            "chainLength": state["chainLength"],
            "tools": state["tools"],
        }),
    );
    json!({
        "activated": true,
        "state": state,
        "events": next_events,
    })
}

pub fn resolve_programmatic_exposure_transition(
    existing_state: &Value,
    events: &[Value],
    messages: Option<&[Value]>,
    round_num: i64,
    requested_policy: &str,
    programmatic_active: bool,
) -> Value {
    let norm = requested_policy.trim().to_ascii_lowercase();
    if !programmatic_active {
        return json!({
            "normalized_policy": norm,
            "exposure": "additive",
            "reason": "programmatic_inactive",
            "state_action": "keep",
        });
    }
    if norm != "serial_gateway" {
        return json!({
            "normalized_policy": norm,
            "exposure": "additive",
            "reason": "additive_policy",
            "state_action": "clear",
        });
    }
    let Some(state_obj) = existing_state.as_object() else {
        return json!({
            "normalized_policy": norm,
            "exposure": "additive",
            "reason": "awaiting_serial_chain",
            "state_action": "keep",
        });
    };
    let status = state_obj
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !matches!(status, "pending" | "served") {
        return json!({
            "normalized_policy": norm,
            "exposure": "additive",
            "reason": "awaiting_serial_chain",
            "state_action": "keep",
        });
    }
    let activated_user_count = as_int_like(state_obj.get("genuineUserMessageCount"))
        .unwrap_or(0)
        .max(0);
    let activated_msg_count = as_int_like(state_obj.get("messageCount"))
        .unwrap_or(0)
        .max(0) as usize;
    let has_new_user = match messages {
        Some(msgs) if msgs.len() >= activated_msg_count => {
            genuine_user_message_count(&msgs[activated_msg_count..]) > 0
        }
        Some(msgs) => genuine_user_message_count(msgs) > activated_user_count,
        None => 0 > activated_user_count,
    };
    let current_round = (round_num + 1).max(1);
    if has_new_user {
        let next_events = push_bounded_event(
            events,
            json!({
                "kind": "reset",
                "reason": "genuine_user_steering",
                "beforeRound": current_round,
            }),
        );
        return json!({
            "normalized_policy": norm,
            "exposure": "additive",
            "reason": "genuine_user_steering",
            "state_action": "clear",
            "events": next_events,
        });
    }
    let target_round = as_int_like(state_obj.get("targetRound"))
        .unwrap_or(current_round)
        .max(1);
    if current_round == target_round && status == "pending" {
        let mut next_state = state_obj.clone();
        next_state.insert("status".to_string(), Value::String("served".to_string()));
        next_state.insert("servedRound".to_string(), Value::from(current_round));
        let next_events = push_bounded_event(
            events,
            json!({
                "kind": "served",
                "round": current_round,
                "reason": "single_request_gateway_trial",
            }),
        );
        return json!({
            "normalized_policy": norm,
            "exposure": "gateway_only",
            "reason": "serial_chain_one_shot",
            "state_action": "set",
            "state": Value::Object(next_state),
            "events": next_events,
        });
    }
    if current_round > target_round || status == "served" {
        let next_events = push_bounded_event(
            events,
            json!({
                "kind": "reset",
                "reason": "gateway_trial_consumed",
                "beforeRound": current_round,
            }),
        );
        return json!({
            "normalized_policy": norm,
            "exposure": "additive",
            "reason": "gateway_trial_consumed",
            "state_action": "clear",
            "events": next_events,
        });
    }
    json!({
        "normalized_policy": norm,
        "exposure": "additive",
        "reason": "awaiting_target_round",
        "state_action": "keep",
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  9. round_prep_timing.py
// ═══════════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn build_round_prep_record(
    identity: &Map<String, Value>,
    round_num: i64,
    total_s: f64,
    tail: &str,
    active_is_none: bool,
    raw_steps: &Map<String, Value>,
    facts: &Map<String, Value>,
    span_id: &str,
    request_tag: &str,
    observed_at_ms: i64,
) -> Value {
    let total = total_s.max(0.0);
    let mut timing_steps: Vec<(String, f64)> = raw_steps
        .iter()
        .map(|(k, v)| (k.clone(), v.as_f64().unwrap_or(0.0)))
        .collect();
    if !tail.is_empty() && active_is_none {
        let used: f64 = timing_steps.iter().map(|(_, v)| *v).sum();
        let add = (total - used).max(0.0);
        if let Some((_, val)) = timing_steps.iter_mut().find(|(k, _)| k == tail) {
            *val += add;
        } else {
            timing_steps.push((tail.to_string(), add));
        }
    }

    let mut steps_order: Vec<String> = ROUND_PREP_STEPS.iter().map(|s| (*s).to_string()).collect();
    let mut steps: HashMap<String, f64> = ROUND_PREP_STEPS
        .iter()
        .map(|&s| (s.to_string(), 0.0))
        .collect();
    let mut details: HashMap<String, Map<String, Value>> = HashMap::new();
    let mut details_order: Vec<String> = Vec::new();

    for (name, seconds) in timing_steps {
        let (group, detail) = match name.split_once('.') {
            Some((g, d)) => (g, Some(d)),
            None => (name.as_str(), None),
        };
        if !steps.contains_key(group) {
            steps_order.push(group.to_string());
        }
        *steps.entry(group.to_string()).or_insert(0.0) += seconds;
        if let Some(d) = detail {
            if !d.is_empty() {
                if !details.contains_key(group) {
                    details_order.push(group.to_string());
                }
                details
                    .entry(group.to_string())
                    .or_default()
                    .insert(d.to_string(), json!(py_round_digits(seconds * 1000.0, 1)));
            }
        }
    }

    let sum_steps: f64 = steps.values().sum();
    let mut steps_ms = Map::new();
    for name in steps_order {
        let sec = steps.get(&name).copied().unwrap_or(0.0);
        steps_ms.insert(name, json!(py_round_digits(sec * 1000.0, 1)));
    }
    steps_ms.insert(
        "other".to_string(),
        json!(py_round_digits((total - sum_steps).max(0.0) * 1000.0, 1)),
    );

    let mut record = Map::new();
    for (k, v) in identity {
        record.insert(k.clone(), v.clone());
    }
    record.insert("roundNum".to_string(), Value::from(round_num + 1));
    record.insert(
        "requestTag".to_string(),
        Value::String(take_chars(request_tag, 80)),
    );
    record.insert(
        "spanId".to_string(),
        Value::String(take_chars(span_id, 160)),
    );
    record.insert("observedAtMs".to_string(), Value::from(observed_at_ms));
    record.insert(
        "totalMs".to_string(),
        json!(py_round_digits(total * 1000.0, 1)),
    );
    record.insert("stepsMs".to_string(), Value::Object(steps_ms));
    for group in details_order {
        if let Some(dmap) = details.remove(&group) {
            record.insert(format!("{group}Ms"), Value::Object(dmap));
        }
    }
    for (k, v) in facts {
        record.insert(k.clone(), v.clone());
    }
    json!({
        "record": Value::Object(record),
        "should_log": total >= ROUND_PREP_LOG_THRESHOLD_SECONDS,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  10. liveness.py
// ═══════════════════════════════════════════════════════════════════════════════

#[allow(clippy::too_many_arguments)]
pub fn judge_liveness(
    explained_reason: &str,
    now: f64,
    threshold: f64,
    origin: f64,
    created: f64,
    last_event: f64,
    dispatch_heartbeat: f64,
    commands: &[Value],
    cmd_interrupt: &Value,
    interrupt_grace: f64,
) -> Value {
    if !explained_reason.is_empty() {
        return json!({
            "state": "explained",
            "reason": explained_reason,
            "silent_seconds": 0.0,
            "pid": Value::Null,
            "command_silence": 0.0,
        });
    }
    let event_silent = now - last_event.max(origin);
    let dispatch_silent = now - dispatch_heartbeat.max(origin);
    let _ = created;
    let silent = event_silent.min(dispatch_silent).max(0.0);

    let parsed_cmds: Vec<(i64, f64)> = commands
        .iter()
        .filter_map(|c| {
            let arr = c.as_array()?;
            if arr.len() < 2 {
                return None;
            }
            let pid = as_int_like(arr.first())?;
            let sil = as_finite_f64(arr.get(1))?;
            Some((pid, sil.min(now - origin)))
        })
        .collect();

    if !parsed_cmds.is_empty() {
        if let Some(pending) = cmd_interrupt.as_object() {
            let pending_pid = pending.get("pid");
            let matches_pending = pending_pid.is_none()
                || pending_pid.is_some_and(Value::is_null)
                || as_int_like(pending_pid)
                    .is_some_and(|pp| parsed_cmds.iter().any(|(pid, _)| *pid == pp));
            if matches_pending {
                let issued_at = as_finite_f64(pending.get("ts")).unwrap_or(now);
                if now - issued_at >= interrupt_grace
                    && event_silent >= threshold
                    && dispatch_silent >= threshold
                {
                    return json!({
                        "state": "wedged",
                        "reason": "",
                        "silent_seconds": silent,
                        "pid": Value::Null,
                        "command_silence": 0.0,
                    });
                }
                return json!({
                    "state": "alive",
                    "reason": "",
                    "silent_seconds": silent,
                    "pid": Value::Null,
                    "command_silence": 0.0,
                });
            }
        }
        if dispatch_silent < threshold {
            return json!({
                "state": "alive",
                "reason": "",
                "silent_seconds": silent,
                "pid": Value::Null,
                "command_silence": 0.0,
            });
        }
        let mut best: Option<(f64, i64)> = None;
        for (pid, sil) in parsed_cmds {
            if sil >= threshold && best.is_none_or(|(bs, _)| sil > bs) {
                best = Some((sil, pid));
            }
        }
        if let Some((cmd_sil, pid)) = best {
            return json!({
                "state": "interrupt",
                "reason": "",
                "silent_seconds": silent,
                "pid": pid,
                "command_silence": cmd_sil,
            });
        }
        return json!({
            "state": "alive",
            "reason": "",
            "silent_seconds": silent,
            "pid": Value::Null,
            "command_silence": 0.0,
        });
    }

    if event_silent < threshold || dispatch_silent < threshold {
        return json!({
            "state": "alive",
            "reason": "",
            "silent_seconds": silent,
            "pid": Value::Null,
            "command_silence": 0.0,
        });
    }
    json!({
        "state": "wedged",
        "reason": "",
        "silent_seconds": silent,
        "pid": Value::Null,
        "command_silence": 0.0,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
//  11. floor_retry.py & 12. turn_retry.py
// ═══════════════════════════════════════════════════════════════════════════════

pub fn is_floor_collapse(cache_read: i64, cache_write: i64) -> bool {
    cache_write > FLOOR_WRITE_LO && cache_read <= FLOOR_READ_HI
}

pub fn wire_prefix_stable(prev_fp: &[Value], cur_fp: &[Value]) -> bool {
    let n = prev_fp.len().min(cur_fp.len());
    if n == 0 {
        return false;
    }
    prev_fp[..n] == cur_fp[..n]
}

pub fn auto_turn_retry_max(cfg: Option<&Value>) -> i64 {
    if let Some(v) = cfg
        .and_then(Value::as_object)
        .and_then(|m| m.get("autoTurnRetryMax"))
    {
        if !v.is_null() {
            if let Some(iv) = as_int_like(Some(v)) {
                if iv >= 0 {
                    return iv;
                }
            }
        }
    }
    AUTO_TURN_RETRY_MAX
}

pub fn evaluate_auto_retry_turn(
    error_envelope: &Value,
    attempt: i64,
    cfg: Option<&Value>,
    blocker_present: bool,
) -> Value {
    if cfg
        .and_then(Value::as_object)
        .is_some_and(|m| is_truthy(m.get("disableAutoTurnRetry")))
    {
        return json!({"retry": false, "backoff_base": 0.0});
    }
    let Some(env) = error_envelope.as_object() else {
        return json!({"retry": false, "backoff_base": 0.0});
    };
    let kind = env.get("kind").and_then(Value::as_str).unwrap_or("");
    if !AUTO_RETRY_KINDS.contains(&kind) || blocker_present {
        return json!({"retry": false, "backoff_base": 0.0});
    }
    let cap = auto_turn_retry_max(cfg);
    if attempt >= cap {
        return json!({"retry": false, "backoff_base": 0.0});
    }
    let exp = attempt.clamp(0, 30) as i32; // next attempt is attempt + 1 => (attempt+1)-1 = attempt
    let base = (AUTO_TURN_BACKOFF_BASE_S * 2_f64.powi(exp)).min(AUTO_TURN_BACKOFF_MAX_S);
    json!({"retry": true, "backoff_base": base})
}

// ═══════════════════════════════════════════════════════════════════════════════
//  13. tool_search_outcome.py & 14. tool_search_projection.py
// ═══════════════════════════════════════════════════════════════════════════════

fn re_tool_name_query() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9_.:-]+$").expect("valid tool name query regex"))
}

#[allow(clippy::too_many_arguments)]
pub fn build_tool_search_outcome_detail(
    task_meta: &Map<String, Value>,
    arguments: &Map<String, Value>,
    result: &Map<String, Value>,
    source: &str,
    call_id: &str,
    llm_round: i64,
    catalog_names: &[String],
    visible_names: &[String],
    disclosed_names: &[String],
    gateway_names: &HashSet<String>,
    exception_type: Option<&str>,
    duration_ms: f64,
) -> Value {
    let query = val_str_or_empty(arguments.get("query"));
    let trimmed = query.trim();
    let name = trimmed
        .strip_prefix('+')
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    let names: BTreeSet<String> = catalog_names
        .iter()
        .filter(|v| !v.is_empty() && !gateway_names.contains(v.as_str()))
        .cloned()
        .collect();
    let visible_lower: HashSet<String> = visible_names
        .iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    let disclosed_lower: HashSet<String> = disclosed_names
        .iter()
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();

    let mut visible_count = 0i64;
    let mut disclosed_count = 0i64;
    let mut name_in_catalog = false;
    for catalog_name in &names {
        let lower = catalog_name.to_ascii_lowercase();
        if lower == name {
            name_in_catalog = true;
        }
        if visible_lower.contains(&lower) {
            visible_count += 1;
        } else if disclosed_lower.contains(&lower) {
            disclosed_count += 1;
        }
    }
    let hidden_count = (names.len() as i64) - visible_count - disclosed_count;
    let exact = name_in_catalog || (name.contains('_') && re_tool_name_query().is_match(&name));

    let (outcome, reason) = if exception_type.is_some() || is_truthy(result.get("fail_open")) {
        ("error".to_string(), "retrieval_exception".to_string())
    } else if result.get("status").and_then(Value::as_str) != Some("ok") {
        let code = result
            .get("error")
            .and_then(Value::as_object)
            .map(|e| val_str_or_empty(e.get("code")))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "search_error".to_string());
        ("error".to_string(), code)
    } else if !is_truthy(result.get("items")) {
        let r = if let Some(avail) = result
            .get("capability_availability")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            avail[0]
                .as_object()
                .map(|m| val_str_or_empty(m.get("reason_code")))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "capability_unavailable".to_string())
        } else if is_truthy(result.get("missing_name")) {
            "exact_name_absent".to_string()
        } else if is_truthy(result.get("already_visible")) {
            "already_visible".to_string()
        } else if is_truthy(result.get("ambiguous_names")) {
            "ambiguous_name".to_string()
        } else if is_truthy(result.get("available_namespaces")) {
            "namespace_absent".to_string()
        } else if is_truthy(result.get("total")) {
            "page_exhausted".to_string()
        } else if name_in_catalog && is_truthy(arguments.get("namespace")) {
            "namespace_filtered_name".to_string()
        } else if names.is_empty() {
            "catalog_empty".to_string()
        } else if hidden_count == 0 {
            "all_tools_disclosed".to_string()
        } else {
            "no_match".to_string()
        };
        ("empty".to_string(), r)
    } else {
        ("matched".to_string(), "matched".to_string())
    };

    let joined_names: String = names.iter().cloned().collect::<Vec<_>>().join("\0");
    let catalog_sha = hex::encode(Sha256::digest(joined_names.as_bytes()));
    let result_count = result
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0) as i64;
    let total = as_int_like(result.get("total")).unwrap_or(0);

    let mut detail = Map::new();
    detail.insert("schema_version".to_string(), Value::from(1));
    detail.insert("backend".to_string(), Value::String("local".to_string()));
    detail.insert("source".to_string(), Value::String(source.to_string()));
    detail.insert("outcome".to_string(), Value::String(outcome));
    detail.insert("reason".to_string(), Value::String(reason));
    detail.insert("query".to_string(), Value::String(take_chars(&query, 512)));
    detail.insert(
        "query_truncated".to_string(),
        Value::Bool(query.chars().count() > 512),
    );
    detail.insert(
        "namespace".to_string(),
        Value::String(take_chars(
            &val_str_or_empty(arguments.get("namespace")),
            128,
        )),
    );
    detail.insert(
        "has_cursor".to_string(),
        Value::Bool(is_truthy(arguments.get("cursor"))),
    );
    detail.insert("query_is_tool_name".to_string(), Value::Bool(exact));
    detail.insert(
        "query_name_in_catalog".to_string(),
        Value::Bool(name_in_catalog),
    );
    detail.insert("catalog_count".to_string(), Value::from(names.len() as i64));
    detail.insert("visible_count".to_string(), Value::from(visible_count));
    detail.insert("disclosed_count".to_string(), Value::from(disclosed_count));
    detail.insert("hidden_count".to_string(), Value::from(hidden_count));
    detail.insert(
        "catalog_names_sha256".to_string(),
        Value::String(catalog_sha),
    );
    detail.insert("result_count".to_string(), Value::from(result_count));
    detail.insert("total".to_string(), Value::from(total));
    detail.insert(
        "fail_open".to_string(),
        Value::Bool(is_truthy(result.get("fail_open"))),
    );
    detail.insert(
        "duration_ms".to_string(),
        json!(py_round_digits(duration_ms, 3)),
    );
    for &(out_k, in_k) in &[
        ("task_id", "task_id"),
        ("conv_id", "conv_id"),
        ("user_id", "user_id"),
        ("attempt_id", "attempt_id"),
        ("model", "model"),
    ] {
        detail.insert(
            out_k.to_string(),
            Value::String(take_chars(&val_str_or_empty(task_meta.get(in_k)), 128)),
        );
    }
    detail.insert(
        "call_id".to_string(),
        Value::String(take_chars(call_id, 128)),
    );
    detail.insert("llm_round".to_string(), Value::from(llm_round));

    let resolved = result
        .get("resolved_name")
        .filter(|v| is_truthy(Some(v)))
        .or_else(|| result.get("already_visible").filter(|v| is_truthy(Some(v))))
        .or_else(|| {
            result
                .get("already_disclosed")
                .filter(|v| is_truthy(Some(v)))
        });
    if let Some(res_val) = resolved {
        detail.insert(
            "resolved_name".to_string(),
            Value::String(take_chars(&value_to_py_str(res_val), 128)),
        );
    }
    if is_truthy(result.get("repeated_query")) {
        if let Some(rq) = as_int_like(result.get("repeated_query")) {
            detail.insert("repeated_query".to_string(), Value::from(rq));
        }
    }
    if let Some(et) = exception_type {
        detail.insert(
            "exception_type".to_string(),
            Value::String(take_chars(et, 128)),
        );
    }
    Value::Object(detail)
}

fn schema_type_label(schema: &Value) -> String {
    let Some(obj) = schema.as_object() else {
        return "value".to_string();
    };
    if let Some(raw_type) = obj.get("type") {
        if let Some(arr) = raw_type.as_array() {
            let types: Vec<String> = arr
                .iter()
                .filter(|v| v.as_str() != Some("null"))
                .map(value_to_py_str)
                .collect();
            return if types.is_empty() {
                "value".to_string()
            } else {
                types.join(" | ")
            };
        }
        if is_truthy(Some(raw_type)) {
            return value_to_py_str(raw_type);
        }
    }
    if obj.contains_key("enum") {
        return "enum".to_string();
    }
    if obj.contains_key("oneOf") || obj.contains_key("anyOf") {
        return "variant".to_string();
    }
    "value".to_string()
}

pub fn tool_search_display_results(result: &Value) -> RpcResult<Vec<Value>> {
    let mut rows: Vec<Value> = Vec::new();
    if let Some(items) = result.get("items").and_then(Value::as_array) {
        for item in items {
            let Some(iobj) = item.as_object() else {
                continue;
            };
            if !is_truthy(iobj.get("name")) {
                continue;
            }
            let name = value_to_py_str(iobj.get("name").unwrap());
            let schema = iobj.get("arguments_schema").and_then(Value::as_object);
            let props = schema
                .and_then(|s| s.get("properties"))
                .and_then(Value::as_object);
            let required: HashSet<String> = schema
                .and_then(|s| s.get("required"))
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            let mut arguments: Vec<Value> = Vec::new();
            if let Some(pmap) = props {
                for (arg_name, arg_schema) in pmap {
                    arguments.push(json!({
                        "name": arg_name,
                        "type": schema_type_label(arg_schema),
                        "required": required.contains(arg_name),
                    }));
                }
            }
            let ns = {
                let n = val_str_or_empty(iobj.get("namespace"));
                if n.is_empty() {
                    "general".to_string()
                } else {
                    n
                }
            };
            let snippet = {
                let s = val_str_or_empty(iobj.get("summary"));
                if s.is_empty() {
                    val_str_or_empty(iobj.get("description"))
                } else {
                    s
                }
            };
            rows.push(json!({
                "type": "tool_catalog_match",
                "toolName": name,
                "title": name,
                "namespace": ns,
                "snippet": snippet,
                "arguments": arguments,
                "score": iobj.get("score").cloned().unwrap_or(Value::Null),
            }));
        }
    }
    if let Some(avails) = result
        .get("capability_availability")
        .and_then(Value::as_array)
    {
        for av in avails {
            let Some(aobj) = av.as_object() else {
                return Err(RpcError::type_error("availability entry must be an object"));
            };
            let ns = aobj
                .get("namespace")
                .ok_or_else(|| RpcError::key_error("namespace"))?;
            let rc = aobj
                .get("reason_code")
                .ok_or_else(|| RpcError::key_error("reason_code"))?;
            let msg = aobj
                .get("message")
                .ok_or_else(|| RpcError::key_error("message"))?;
            let hint = aobj
                .get("recovery_hint")
                .ok_or_else(|| RpcError::key_error("recovery_hint"))?;
            rows.push(json!({
                "type": "tool_catalog_availability",
                "namespace": ns,
                "reasonCode": rc,
                "message": msg,
                "recoveryHint": hint,
            }));
        }
    }
    Ok(rows)
}

pub fn tool_search_metadata(result: &Value) -> Value {
    json!({
        "toolSearchTotal": as_int_like(result.get("total")).unwrap_or(0),
        "toolSearchNextCursor": result.get("next_cursor").cloned().unwrap_or(Value::Null),
        "toolSearchFailOpen": is_truthy(result.get("fail_open")),
    })
}

pub fn cached_tool_search_projection(content: &Value) -> Value {
    let Some(s) = content.as_str() else {
        return Value::Null;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(s) else {
        return Value::Null;
    };
    let Some(obj) = parsed.as_object() else {
        return Value::Null;
    };
    if obj.get("status").and_then(Value::as_str) != Some("ok") {
        return Value::Null;
    }
    let Some(items) = obj.get("items").and_then(Value::as_array) else {
        return Value::Null;
    };
    if as_strict_int(obj.get("total")).is_none_or(|t| t < 0) {
        return Value::Null;
    }
    if items
        .iter()
        .any(|it| !it.is_object() || !is_truthy(it.get("name")))
    {
        return Value::Null;
    }
    let Ok(rows) = tool_search_display_results(&parsed) else {
        return Value::Null;
    };
    json!([rows, tool_search_metadata(&parsed)])
}

// ═══════════════════════════════════════════════════════════════════════════════
//  15..21. round_evidence, assistant_messages, continuation_rounds,
//          invocation, round_costs, model_images, workspace_delivery
// ═══════════════════════════════════════════════════════════════════════════════

pub fn projects_to_itself(message: &Value) -> bool {
    let Some(obj) = message.as_object() else {
        return false;
    };
    for &f in &[
        "_responses_items",
        "_anthropic_content_blocks",
        "_tofuSameRoleSeam",
    ] {
        if obj.contains_key(f) {
            return false;
        }
    }
    match obj.get("content") {
        Some(Value::String(s)) if s.chars().count() > 100_000 => return false,
        Some(Value::Array(blocks))
            if blocks.iter().any(|b| {
                b.as_object()
                    .and_then(|m| m.get("type"))
                    .and_then(Value::as_str)
                    == Some("image_url")
            }) =>
        {
            return false;
        }
        _ => {}
    }
    if let Some(calls_val) = obj.get("tool_calls") {
        if !calls_val.is_null() {
            let Some(calls) = calls_val.as_array() else {
                return false;
            };
            for call in calls {
                let Some(cobj) = call.as_object() else {
                    return false;
                };
                if let Some(args) = cobj
                    .get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("arguments"))
                    .and_then(Value::as_str)
                {
                    if args.chars().count() > 50_000 {
                        return false;
                    }
                }
            }
        }
    }
    true
}

pub fn build_assistant_prose_message(assistant_message: &Value) -> Value {
    let Some(obj) = assistant_message.as_object() else {
        return Value::Null;
    };
    let content = obj
        .get("content")
        .filter(|v| is_truthy(Some(v)))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let reasoning = obj
        .get("reasoning_content")
        .filter(|v| is_truthy(Some(v)))
        .cloned();
    let responses_items = obj
        .get("_responses_items")
        .filter(|v| is_truthy(Some(v)))
        .cloned();
    let anthropic_blocks = obj
        .get("_anthropic_content_blocks")
        .filter(|v| is_truthy(Some(v)))
        .cloned();
    if !is_truthy(Some(&content))
        && reasoning.is_none()
        && responses_items.is_none()
        && anthropic_blocks.is_none()
    {
        return Value::Null;
    }
    let mut msg = Map::new();
    msg.insert("role".to_string(), Value::String("assistant".to_string()));
    msg.insert("content".to_string(), content);
    if let Some(r) = reasoning {
        msg.insert("reasoning_content".to_string(), r);
    }
    if let Some(ri) = responses_items {
        msg.insert("_responses_items".to_string(), ri);
    }
    if let Some(ab) = anthropic_blocks {
        msg.insert("_anthropic_content_blocks".to_string(), ab);
    }
    Value::Object(msg)
}

pub fn continuation_round_counters(batch_llm_rows: &[Value], tool_rows: &[Value]) -> Value {
    let mut next_model_round: i64 = 0;
    let mut model_scope: Option<Value> = None;
    let mut model_offset: i64 = 0;
    for entry in batch_llm_rows {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let Some(raw) = as_strict_int(obj.get("llmRound")) else {
            continue;
        };
        if raw < 0 {
            continue;
        }
        let scope = obj.get("scope").cloned().unwrap_or(Value::Null);
        if model_scope.as_ref() != Some(&scope) {
            model_offset = 0;
        }
        let logical = (raw + model_offset).max(next_model_round);
        model_offset = logical - raw;
        next_model_round = logical + 1;
        model_scope = Some(scope);
    }

    let mut last_tool_round: i64 = 0;
    let mut tool_scope: Option<Value> = None;
    let mut tool_offset: i64 = 0;
    for entry in tool_rows {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if !is_truthy(obj.get("toolCallId")) {
            continue;
        }
        if matches!(
            obj.get("source").and_then(Value::as_str),
            Some("execute_calls" | "execute_program")
        ) {
            continue;
        }
        let Some(raw) = as_strict_int(obj.get("roundNum")) else {
            continue;
        };
        if raw < 1 {
            continue;
        }
        let scope = obj.get("scope").cloned().unwrap_or(Value::Null);
        if tool_scope.as_ref() != Some(&scope) {
            tool_offset = 0;
        }
        let logical = (raw + tool_offset).max(last_tool_round + 1);
        tool_offset = logical - raw;
        last_tool_round = logical;
        tool_scope = Some(scope);
    }
    json!([next_model_round, last_tool_round])
}

pub fn validate_invocation_policy(
    parent_task_id: &Value,
    kickoff: &Value,
    timeout_seconds: &Value,
    max_429_attempts: &Value,
) -> RpcResult<Value> {
    let valid_timeout = match timeout_seconds {
        Value::Number(n) => n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0),
        _ => false,
    };
    if !valid_timeout {
        return Err(RpcError::value_error(
            "Invocation timeout must be finite and nonnegative",
        ));
    }
    if !max_429_attempts.is_null() {
        let ok = as_strict_int(Some(max_429_attempts)).is_some_and(|v| (1..=4096).contains(&v));
        if !ok {
            return Err(RpcError::value_error(
                "Invocation provider retry allowance must be 1..4096",
            ));
        }
    }
    if !parent_task_id.is_null() {
        let ok = parent_task_id
            .as_str()
            .is_some_and(|s| !s.trim().is_empty());
        if !ok {
            return Err(RpcError::value_error(
                "Invocation creator identity must be a nonempty string",
            ));
        }
    }
    if !kickoff.is_boolean() {
        return Err(RpcError::value_error(
            "Invocation kickoff policy must be boolean",
        ));
    }
    Ok(Value::Bool(true))
}

pub fn usage_with_round_costs(usage: &Value, api_rounds: &[Value]) -> Value {
    let mut result = usage.as_object().cloned().unwrap_or_default();
    let mut priced: Vec<f64> = Vec::new();
    for row in api_rounds {
        let Some(obj) = row.as_object() else {
            continue;
        };
        let reported = obj
            .get("usage")
            .and_then(Value::as_object)
            .and_then(|u| u.get("cost_usd"))
            .filter(|v| !v.is_null());
        let cost_val = reported.or_else(|| {
            obj.get("cost")
                .and_then(Value::as_object)
                .and_then(|c| c.get("costUsd"))
        });
        if let Some(Value::Number(n)) = cost_val {
            if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    priced.push(f);
                }
            }
        }
    }
    if !priced.is_empty() {
        let sum: f64 = priced.into_iter().sum();
        result.insert("cost_usd".to_string(), json!(sum));
    }
    Value::Object(result)
}

pub fn has_valid_usage_tokens(usage: &Value) -> bool {
    let Some(obj) = usage.as_object() else {
        return false;
    };
    USAGE_TOKEN_KEYS.iter().any(|&key| {
        matches!(obj.get(key), Some(Value::Number(n)) if n.as_f64().is_some_and(|f| f.is_finite() && f >= 0.0))
    })
}

pub fn extract_inline_image_payloads(messages: &[Value]) -> Vec<String> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for msg in messages {
        let Some(blocks) = msg.get("content").and_then(Value::as_array) else {
            continue;
        };
        for block in blocks {
            let url = block
                .as_object()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image_url"))
                .and_then(|b| b.get("image_url"))
                .and_then(Value::as_object)
                .and_then(|im| im.get("url"))
                .and_then(Value::as_str);
            if let Some(u) = url {
                if u.starts_with("data:") {
                    let payload = u.split_once(',').map(|(_, p)| p).unwrap_or("");
                    seen.insert(payload.to_string());
                }
            }
        }
    }
    seen.into_iter().collect()
}

pub fn build_isolation_refusal_payload(code: &str, project_path: &str, detail_arg: &str) -> Value {
    match code {
        "folder_missing" => json!({
            "reason": format!("Project root {project_path} is not an existing local directory."),
            "remedy": "Open an existing local folder as the project, then delegate again.",
            "remedy_zh": "请将一个存在的本地文件夹作为项目打开，然后重新委派。",
            "code": "folder_missing",
        }),
        "unsupported_git_layout" => json!({
            "reason": format!("Project root {project_path} has an unsupported Git layout ({detail_arg})."),
            "remedy": "Use a standard checkout whose Git directory is .git at the repository top level.",
            "remedy_zh": "请改用 .git 目录位于仓库根目录的标准 Git 检出。",
            "code": "unsupported_git_layout",
        }),
        "concurrent_repository" => json!({
            "reason": format!("Project root {project_path} stopped being a Git repository while Tofu prepared it for isolated workers."),
            "remedy": "Delegate the work again; Tofu prepares the folder automatically.",
            "remedy_zh": "请重新委派，Tofu 会自动准备该文件夹。",
            "code": "concurrent_repository",
        }),
        "linked_worktree" => json!({
            "reason": format!("Project root {project_path} is a linked Git worktree of {detail_arg}; workers are isolated only from a primary checkout."),
            "remedy": format!("Open the primary checkout {detail_arg} as the project."),
            "remedy_zh": format!("请将主检出 {detail_arg} 作为项目打开。"),
            "code": "linked_worktree",
        }),
        "inside_other_repository" => json!({
            "reason": format!("Project root {project_path} is a subdirectory of the Git repository {detail_arg}; worker workspaces are registered per repository."),
            "remedy": format!("Open {detail_arg} as the project, or make {project_path} its own Git repository."),
            "remedy_zh": format!("请将 {detail_arg} 作为项目打开，或把 {project_path} 初始化为独立的 Git 仓库。"),
            "code": "inside_other_repository",
        }),
        "no_commits" => json!({
            "reason": format!("The Git repository {detail_arg} has no commits yet, so workers have no baseline to start from or publish onto."),
            "remedy": "Delegate the work again; Tofu records the first commit automatically.",
            "remedy_zh": "请重新委派，Tofu 会自动创建第一次提交。",
            "code": "no_commits",
        }),
        _ => Value::Null,
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
//  RPC Dispatcher
// ═══════════════════════════════════════════════════════════════════════════════

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    let empty_map = Map::new();
    match op {
        "execution_and_rounds.compute_write_breakdown" => {
            let tool_rounds = payload
                .get("tool_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(compute_write_breakdown(
                as_int_like(payload.get("write")).unwrap_or(0),
                as_int_like(payload.get("cur_read")).unwrap_or(0),
                as_int_like(payload.get("prev_read")).unwrap_or(0),
                as_int_like(payload.get("prev_output")).unwrap_or(0),
                tool_rounds,
                as_int_like(payload.get("round_num")).unwrap_or(0),
                payload.get("cache_break").unwrap_or(&Value::Null),
            ))
        }
        "execution_and_rounds.merge_progress_buffer" => {
            let buf = payload
                .get("buffer")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Array(merge_progress_buffer(buf)))
        }
        "execution_and_rounds.update_bounded_snapshot" => {
            let texts: Vec<String> = payload
                .get("texts")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            Ok(update_bounded_snapshot(
                payload
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                payload
                    .get("suffix")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                as_int_like(payload.get("total_chars")).unwrap_or(0).max(0) as usize,
                as_int_like(payload.get("prefix_limit")).unwrap_or(1).max(0) as usize,
                as_int_like(payload.get("suffix_limit")).unwrap_or(1).max(1) as usize,
                as_int_like(payload.get("snapshot_limit"))
                    .unwrap_or(1)
                    .max(1) as usize,
                &texts,
            ))
        }
        "execution_and_rounds.render_bounded_snapshot" => {
            Ok(Value::String(render_bounded_snapshot(
                payload.get("prefix").and_then(Value::as_str).unwrap_or(""),
                payload.get("suffix").and_then(Value::as_str).unwrap_or(""),
                as_int_like(payload.get("total_chars")).unwrap_or(0).max(0) as usize,
                as_int_like(payload.get("snapshot_limit"))
                    .unwrap_or(1)
                    .max(1) as usize,
            )))
        }
        "execution_and_rounds.build_progress_event_fields" => Ok(build_progress_event_fields(
            payload.get("task_id").and_then(Value::as_str).unwrap_or(""),
            as_int_like(payload.get("round_num")).unwrap_or(0),
            payload
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            as_int_like(payload.get("seq")).unwrap_or(0),
            payload.get("stream").and_then(Value::as_str).unwrap_or(""),
            payload.get("text").and_then(Value::as_str).unwrap_or(""),
            as_int_like(payload.get("raw_count")).unwrap_or(0),
            payload
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            payload
                .get("caller_fields")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("terminal_reason").and_then(Value::as_str),
        )),
        "execution_and_rounds.rewrite_input_messages" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(rewrite_input_messages(
                msgs,
                payload
                    .get("input_turn_id")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("original")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("translated")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
            ))
        }
        "execution_and_rounds.model_view_carries" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            Ok(Value::Bool(model_view_carries(
                msgs,
                payload.get("text").and_then(Value::as_str).unwrap_or(""),
            )))
        }
        "execution_and_rounds.pending_committed_steers" => {
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let taken = string_set_from(payload.get("taken"));
            let now_ts = as_finite_f64(payload.get("now_ts")).unwrap_or(0.0);
            Ok(Value::Array(pending_committed_steers(
                records, &taken, now_ts,
            )))
        }
        "execution_and_rounds.merge_and_order_steers" => {
            let local = payload
                .get("local_items")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let records = payload
                .get("records")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let taken = string_set_from(payload.get("taken"));
            let now_ts = as_finite_f64(payload.get("now_ts")).unwrap_or(0.0);
            Ok(merge_and_order_steers(local, records, &taken, now_ts))
        }
        "execution_and_rounds.provider_wait_detail" => Ok(Value::String(provider_wait_detail(
            payload.get("marker").unwrap_or(&Value::Null),
            payload.get("clock").and_then(Value::as_str).unwrap_or(""),
            as_finite_f64(payload.get("elapsed")).unwrap_or(0.0),
        ))),
        "execution_and_rounds.wait_phase_fields" => Ok(wait_phase_fields(
            payload.get("marker").unwrap_or(&Value::Null),
            payload.get("clock").and_then(Value::as_str).unwrap_or(""),
            as_finite_f64(payload.get("elapsed")).unwrap_or(0.0),
        )),
        "execution_and_rounds.build_provider_wait_snapshot" => Ok(build_provider_wait_snapshot(
            payload.get("marker").unwrap_or(&Value::Null),
            payload.get("clock").and_then(Value::as_str).unwrap_or(""),
            as_finite_f64(payload.get("now")).unwrap_or(0.0),
        )),
        "execution_and_rounds.build_provider_wait_marker" => Ok(build_provider_wait_marker(
            as_finite_f64(payload.get("seconds")).unwrap_or(0.0),
            as_finite_f64(payload.get("now")).unwrap_or(0.0),
            payload.get("reason").and_then(Value::as_str).unwrap_or(""),
            payload.get("model").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload.get("action").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("action_hint")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("provider_named")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            as_finite_f64(payload.get("provider_reset_at")),
        )),
        "execution_and_rounds.build_round_outcome_detail" => Ok(build_round_outcome_detail(
            payload
                .get("base")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("round_entry")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("status").and_then(Value::as_str).unwrap_or(""),
            payload.get("rejection").and_then(Value::as_object),
            payload
                .get("typed_error_fields")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            &string_set_from(payload.get("outcome_statuses")),
        )),
        "execution_and_rounds.build_gateway_rejected_detail" => Ok(build_gateway_rejected_detail(
            payload
                .get("base")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("error")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("source").and_then(Value::as_str).unwrap_or(""),
        )),
        "execution_and_rounds.build_program_outcome_detail" => Ok(build_program_outcome_detail(
            payload
                .get("base")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("run")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("backend").and_then(Value::as_str).unwrap_or(""),
            payload.get("status").and_then(Value::as_str).unwrap_or(""),
        )),
        "execution_and_rounds.build_failure_attribution" => Ok(build_failure_attribution(
            as_strict_int(payload.get("active_round_num")),
            payload.get("phase").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("tool_call_id")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("calls")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("batch_keys")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            &string_set_from(payload.get("terminal_statuses")),
        )),
        "execution_and_rounds.append_turn_retry_receipt" => {
            Ok(Value::Array(append_turn_retry_receipt(
                payload
                    .get("chain")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                as_int_like(payload.get("attempt")).unwrap_or(0),
                payload.get("kind").and_then(Value::as_str).unwrap_or(""),
                as_finite_f64(payload.get("backoff_s")).unwrap_or(0.0),
                as_finite_f64(payload.get("now_ts")).unwrap_or(0.0),
                payload.get("error").unwrap_or(&Value::Null),
            )))
        }
        "execution_and_rounds.activate_serial_gateway" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            let chain: Vec<String> = payload
                .get("chain")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(value_to_py_str).collect())
                .unwrap_or_default();
            Ok(activate_serial_gateway_transition(
                payload
                    .get("current_policy")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload.get("existing_state").unwrap_or(&Value::Null),
                payload
                    .get("events")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                msgs,
                as_int_like(payload.get("round_num")).unwrap_or(0),
                &chain,
            ))
        }
        "execution_and_rounds.resolve_programmatic_exposure" => {
            let msgs = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice);
            Ok(resolve_programmatic_exposure_transition(
                payload.get("existing_state").unwrap_or(&Value::Null),
                payload
                    .get("events")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
                msgs,
                as_int_like(payload.get("round_num")).unwrap_or(0),
                payload
                    .get("requested_policy")
                    .and_then(Value::as_str)
                    .unwrap_or(""),
                payload
                    .get("programmatic_active")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ))
        }
        "execution_and_rounds.build_round_prep_record" => Ok(build_round_prep_record(
            payload
                .get("identity")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            as_int_like(payload.get("round_num")).unwrap_or(0),
            as_finite_f64(payload.get("total_s")).unwrap_or(0.0),
            payload.get("tail").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("active_is_none")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            payload
                .get("steps")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload
                .get("facts")
                .and_then(Value::as_object)
                .unwrap_or(&empty_map),
            payload.get("span_id").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("request_tag")
                .and_then(Value::as_str)
                .unwrap_or(""),
            as_int_like(payload.get("observed_at_ms")).unwrap_or(0),
        )),
        "execution_and_rounds.judge_liveness" => Ok(judge_liveness(
            payload
                .get("explained_reason")
                .and_then(Value::as_str)
                .unwrap_or(""),
            as_finite_f64(payload.get("now")).unwrap_or(0.0),
            as_finite_f64(payload.get("threshold")).unwrap_or(0.0),
            as_finite_f64(payload.get("origin")).unwrap_or(0.0),
            as_finite_f64(payload.get("created")).unwrap_or(0.0),
            as_finite_f64(payload.get("last_event")).unwrap_or(0.0),
            as_finite_f64(payload.get("dispatch_heartbeat")).unwrap_or(0.0),
            payload
                .get("commands")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload.get("cmd_interrupt").unwrap_or(&Value::Null),
            as_finite_f64(payload.get("interrupt_grace")).unwrap_or(120.0),
        )),
        "execution_and_rounds.is_floor_collapse" => Ok(Value::Bool(is_floor_collapse(
            as_int_like(payload.get("cache_read")).unwrap_or(0),
            as_int_like(payload.get("cache_write")).unwrap_or(0),
        ))),
        "execution_and_rounds.wire_prefix_stable" => Ok(Value::Bool(wire_prefix_stable(
            payload
                .get("prev_fp")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("cur_fp")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        ))),
        "execution_and_rounds.auto_turn_retry_max" => {
            Ok(Value::from(auto_turn_retry_max(payload.get("cfg"))))
        }
        "execution_and_rounds.evaluate_auto_retry_turn" => Ok(evaluate_auto_retry_turn(
            payload.get("error_envelope").unwrap_or(&Value::Null),
            as_int_like(payload.get("attempt")).unwrap_or(0),
            payload.get("cfg"),
            payload
                .get("blocker_present")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        )),
        "execution_and_rounds.build_tool_search_outcome_detail" => {
            let str_vec = |key: &str| -> Vec<String> {
                payload
                    .get(key)
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(value_to_py_str).collect())
                    .unwrap_or_default()
            };
            Ok(build_tool_search_outcome_detail(
                payload
                    .get("task_meta")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                payload
                    .get("arguments")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                payload
                    .get("result")
                    .and_then(Value::as_object)
                    .unwrap_or(&empty_map),
                payload.get("source").and_then(Value::as_str).unwrap_or(""),
                payload.get("call_id").and_then(Value::as_str).unwrap_or(""),
                as_int_like(payload.get("llm_round")).unwrap_or(0),
                &str_vec("catalog_names"),
                &str_vec("visible_names"),
                &str_vec("disclosed_names"),
                &string_set_from(payload.get("gateway_names")),
                payload.get("exception_type").and_then(Value::as_str),
                as_finite_f64(payload.get("duration_ms")).unwrap_or(0.0),
            ))
        }
        "execution_and_rounds.tool_search_display_results" => Ok(Value::Array(
            tool_search_display_results(payload.get("result").unwrap_or(&Value::Null))?,
        )),
        "execution_and_rounds.tool_search_metadata" => Ok(tool_search_metadata(
            payload.get("result").unwrap_or(&Value::Null),
        )),
        "execution_and_rounds.cached_tool_search_projection" => Ok(cached_tool_search_projection(
            payload.get("content").unwrap_or(&Value::Null),
        )),
        "execution_and_rounds.projects_to_itself" => Ok(Value::Bool(projects_to_itself(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "execution_and_rounds.build_assistant_prose_message" => Ok(build_assistant_prose_message(
            payload.get("assistant_message").unwrap_or(&Value::Null),
        )),
        "execution_and_rounds.continuation_round_counters" => Ok(continuation_round_counters(
            payload
                .get("batch_llm_rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            payload
                .get("tool_rows")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )),
        "execution_and_rounds.validate_invocation_policy" => validate_invocation_policy(
            payload.get("parent_task_id").unwrap_or(&Value::Null),
            payload.get("kickoff").unwrap_or(&Value::Null),
            payload.get("timeout_seconds").unwrap_or(&Value::Null),
            payload.get("max_429_attempts").unwrap_or(&Value::Null),
        ),
        "execution_and_rounds.usage_with_round_costs" => Ok(usage_with_round_costs(
            payload.get("usage").unwrap_or(&Value::Null),
            payload
                .get("api_rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        )),
        "execution_and_rounds.has_valid_usage_tokens" => Ok(Value::Bool(has_valid_usage_tokens(
            payload.get("usage").unwrap_or(&Value::Null),
        ))),
        "execution_and_rounds.extract_inline_image_payloads" => Ok(Value::Array(
            extract_inline_image_payloads(
                payload
                    .get("messages")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            )
            .into_iter()
            .map(Value::String)
            .collect(),
        )),
        "execution_and_rounds.build_isolation_refusal" => Ok(build_isolation_refusal_payload(
            payload.get("code").and_then(Value::as_str).unwrap_or(""),
            payload
                .get("project_path")
                .and_then(Value::as_str)
                .unwrap_or(""),
            payload
                .get("detail_arg")
                .and_then(Value::as_str)
                .unwrap_or(""),
        )),
        _ => {
            if let Some(res) = crate::deep_execution_rounds::dispatch(op, payload)? {
                return Ok(res);
            }
            if let Some(res) = crate::deep_costs_lifecycle::dispatch_execution(op, payload)? {
                return Ok(res);
            }
            Err(RpcError::value_error(format!(
                "unknown execution_and_rounds op: {op}"
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_breakdown_conserves_write_and_detects_read_drop() {
        let rounds = vec![json!({"llmRound": 0, "toolTokens": 500})];
        let res = compute_write_breakdown(10_000, 100_000, 105_000, 300, &rounds, 1, &Value::Null);
        let sum = res["toolResults"].as_i64().unwrap()
            + res["prevOutput"].as_i64().unwrap()
            + res["contextWrite"].as_i64().unwrap()
            + res["recacheBody"].as_i64().unwrap()
            + res["envelope"].as_i64().unwrap();
        assert_eq!(sum, 10_000);
        assert_eq!(res["recacheBody"], 5_000);
        assert_eq!(res["contextWrite"], 3_400);
        assert_eq!(res["envelope"], 800);
    }

    #[test]
    fn liveness_command_ladder_selects_most_silent_pid() {
        let cmds = vec![json!([101, 200.0]), json!([202, 2000.0])];
        let v = judge_liveness(
            "",
            5000.0,
            1800.0,
            0.0,
            0.0,
            1000.0,
            1000.0,
            &cmds,
            &Value::Null,
            120.0,
        );
        assert_eq!(v["state"], "interrupt");
        assert_eq!(v["pid"], 202);
    }

    #[test]
    fn bounded_snapshot_truncates_with_commas_and_search_projection_decodes() {
        let res = update_bounded_snapshot(
            String::new(),
            String::new(),
            0,
            75,
            25,
            100,
            &["a".repeat(1200)],
        );
        assert_eq!(res["truncated"], true);
        assert!(res["rendered"]
            .as_str()
            .unwrap()
            .contains("1,200 chars total"));

        let payload = json!({
            "status": "ok",
            "total": 1,
            "items": [{
                "name": "read_files",
                "summary": "Read files",
                "arguments_schema": {
                    "properties": {"path": {"type": "string"}},
                    "required": ["path"]
                }
            }]
        });
        let proj = cached_tool_search_projection(&Value::String(payload.to_string()));
        assert_eq!(proj[0][0]["toolName"], "read_files");
        assert_eq!(proj[1]["toolSearchTotal"], 1);
    }
}
