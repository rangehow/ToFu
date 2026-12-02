//! Presentation budgets, ASCII JSON byte sizing, browser snapshot tool-timeline
//! projection, checkpoint tool-timeline projection, file-write counting, and
//! flow public round / image URI sanitization.

use std::collections::HashSet;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Map, Value};

pub const SWARM_TOOL_TIMELINE_ROW_LIMIT: usize = 30;
pub const SWARM_TOOL_TIMELINE_DETAIL_CHARS: usize = 2_000;
pub const SWARM_TOOL_TIMELINE_JSON_BYTES: usize = 32 * 1024;
pub const SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES: usize = 128 * 1024;
pub const SWARM_TOOL_NAME_CHARS: usize = 128;
pub const SWARM_TOOL_ARGS_BRIEF_CHARS: usize = 512;
const SWARM_TOOL_STATUS_CHARS: usize = 64;

const STRIPPABLE_DETAIL_FIELDS: [(&str, &str, &str); 3] = [
    ("preview", "previewFullChars", "previewTruncated"),
    ("error", "errorFullChars", "errorTruncated"),
    ("argsBrief", "argsBriefFullChars", "argsBriefTruncated"),
];

const FILE_WRITE_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "apply_diff",
    "apply_diffs",
    "insert_content",
    "insert_contents",
];

const FLOW_ROUND_MAX_DEPTH: usize = 6;
const FLOW_ROUND_MAX_ITEMS: usize = 100;
const FLOW_ROUND_MAX_STRING_CHARS: usize = SWARM_TOOL_TIMELINE_DETAIL_CHARS;
const FLOW_ROUND_MAX_IMAGE_URI_CHARS: usize = 2 * 1024 * 1024;
const FLOW_ROUND_MAX_IMAGE_URIS: usize = 16;

const FLOW_CANONICAL_ROUND_KEYS: &[&str] = &[
    "taskId",
    "roundNum",
    "llmRound",
    "agentId",
    "toolCallId",
    "toolName",
    "inspectorRef",
    "toolArgs",
    "query",
    "results",
    "status",
    "error",
    "toolContent",
    "isError",
    "tStart",
    "tEnd",
    "_repaired",
    "rejection",
    "toolRejection",
];

const FLOW_TODO_WRITE_KEYS: &[&str] = &[
    "todos",
    "todoOperation",
    "todoNoop",
    "todoRejected",
    "todoAutoPopped",
    "todoUpdateCount",
    "todoBreadcrumbs",
    "checklistId",
    "todoRevision",
    "badge",
    "todoExplanation",
];

const FLOW_RUN_COMMAND_KEYS: &[&str] = &[
    "command",
    "exitCode",
    "notRun",
    "timedOut",
    "interrupted",
    "badge",
    "reason",
    "recovered",
    "grepSearchIntercepted",
];

/// Exact Python `json.encoder.encode_basestring_ascii(s)` encoding.
pub fn py_ascii_json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c if (c as u32) <= 0x7e => out.push(c),
            c if (c as u32) <= 0xffff => {
                use std::fmt::Write;
                let _ = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => {
                use std::fmt::Write;
                let code = (c as u32) - 0x1_0000;
                let hi = 0xd800 + (code >> 10);
                let lo = 0xdc00 + (code & 0x3ff);
                let _ = write!(&mut out, "\\u{hi:04x}\\u{lo:04x}");
            }
        }
    }
    out.push('"');
    out
}

/// Exact byte length of Python `json.encoder.encode_basestring_ascii(s)`.
pub fn py_ascii_json_string_bytes(s: &str) -> usize {
    let mut total = 2usize; // surrounding quotes
    for ch in s.chars() {
        let code = ch as u32;
        total += match ch {
            '"' | '\\' | '\u{0008}' | '\u{000c}' | '\n' | '\r' | '\t' => 2,
            _ if code < 0x20 => 6,
            _ if code <= 0x7e => 1,
            _ if code <= 0xffff => 6,
            _ => 12,
        };
    }
    total
}

/// Exact byte length of Python `json.dumps(value, ensure_ascii=True, separators=(",", ":"))`.
pub fn json_bytes(value: &Value) -> usize {
    match value {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(n) => n.to_string().len(),
        Value::String(s) => py_ascii_json_string_bytes(s),
        Value::Array(arr) => {
            if arr.is_empty() {
                2
            } else {
                2 + arr.iter().map(json_bytes).sum::<usize>() + (arr.len() - 1)
            }
        }
        Value::Object(map) => {
            if map.is_empty() {
                2
            } else {
                2 + map
                    .iter()
                    .map(|(k, v)| py_ascii_json_string_bytes(k) + 1 + json_bytes(v))
                    .sum::<usize>()
                    + (map.len() - 1)
            }
        }
    }
}

fn value_text(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    s.chars().take(max_chars).collect()
}

fn nonnegative_int(value: Option<&Value>) -> usize {
    match value {
        None | Some(Value::Null) => 0,
        Some(Value::Bool(true)) => 1,
        Some(Value::Bool(false)) => 0,
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i > 0 {
                    i as usize
                } else {
                    0
                }
            } else if let Some(u) = n.as_u64() {
                u as usize
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() && f >= 1.0 {
                    f.trunc() as usize
                } else {
                    0
                }
            } else {
                0
            }
        }
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|&v| v > 0)
            .map(|v| v as usize)
            .unwrap_or(0),
        _ => 0,
    }
}

fn is_truthy(value: Option<&Value>) -> bool {
    match value {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn declared_full_chars(source: &Map<String, Value>, full_chars_key: &str, text: &str) -> usize {
    let text_len = text.chars().count();
    let declared = nonnegative_int(source.get(full_chars_key));
    text_len.max(declared)
}

/// Normalize one historical browser presentation row without retaining extras.
pub fn bounded_browser_tool_call(source: &Value) -> Option<Value> {
    let obj = source.as_object()?;
    let name = truncate_chars(&value_text(obj.get("toolName")), SWARM_TOOL_NAME_CHARS);
    if name.is_empty() {
        return None;
    }
    let raw_args = value_text(obj.get("argsBrief"));
    let args_brief = truncate_chars(&raw_args, SWARM_TOOL_ARGS_BRIEF_CHARS);
    let raw_status = truncate_chars(&value_text(obj.get("status")), SWARM_TOOL_STATUS_CHARS);
    let status = if raw_status.is_empty() {
        "done".to_owned()
    } else {
        raw_status
    };

    let mut call = Map::new();
    call.insert("toolName".to_owned(), Value::String(name));
    call.insert("argsBrief".to_owned(), Value::String(args_brief.clone()));
    call.insert("status".to_owned(), Value::String(status));
    call.insert("preview".to_owned(), Value::String(String::new()));
    call.insert("error".to_owned(), Value::String(String::new()));

    let call_id = value_text(obj.get("callId"));
    if !call_id.is_empty() {
        call.insert("callId".to_owned(), Value::String(call_id));
    }

    if let Some(ref_obj) = obj.get("inspectorRef").and_then(Value::as_object) {
        let round_num = nonnegative_int(ref_obj.get("roundNum"));
        if is_truthy(ref_obj.get("taskId")) && is_truthy(ref_obj.get("turn")) && round_num > 0 {
            let mut r = Map::new();
            r.insert(
                "taskId".to_owned(),
                Value::String(truncate_chars(&value_text(ref_obj.get("taskId")), 256)),
            );
            r.insert(
                "turn".to_owned(),
                Value::String(truncate_chars(&value_text(ref_obj.get("turn")), 128)),
            );
            r.insert("roundNum".to_owned(), json!(round_num));
            call.insert("inspectorRef".to_owned(), Value::Object(r));
        }
    }

    let args_full_chars = declared_full_chars(obj, "argsBriefFullChars", &raw_args);
    if args_full_chars > args_brief.chars().count() || is_truthy(obj.get("argsBriefTruncated")) {
        call.insert("argsBriefFullChars".to_owned(), json!(args_full_chars));
        call.insert("argsBriefTruncated".to_owned(), Value::Bool(true));
    }

    for (field, full_key, trunc_key) in [
        ("preview", "previewFullChars", "previewTruncated"),
        ("error", "errorFullChars", "errorTruncated"),
    ] {
        let raw_text = value_text(obj.get(field));
        let full_chars = declared_full_chars(obj, full_key, &raw_text);
        let visible = truncate_chars(&raw_text, SWARM_TOOL_TIMELINE_DETAIL_CHARS);
        let visible_len = visible.chars().count();
        call.insert(field.to_owned(), Value::String(visible));
        if full_chars > 0 {
            call.insert(full_key.to_owned(), json!(full_chars));
            call.insert(
                trunc_key.to_owned(),
                Value::Bool(is_truthy(obj.get(trunc_key)) || visible_len < full_chars),
            );
        }
    }

    if let Some(elapsed_val) = obj.get("elapsed") {
        if !elapsed_val.is_boolean() {
            if let Some(f) = elapsed_val.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    call.insert("elapsed".to_owned(), elapsed_val.clone());
                }
            }
        }
    }

    Some(Value::Object(call))
}

fn member_bytes(key: &str) -> usize {
    1 + py_ascii_json_string_bytes(key) + 1
}

fn decimal_len(n: usize) -> usize {
    n.to_string().len()
}

fn elide_detail(call: &mut Map<String, Value>, field: &str, text: &str) -> isize {
    let (full_key, trunc_key) = match field {
        "preview" => ("previewFullChars", "previewTruncated"),
        "error" => ("errorFullChars", "errorTruncated"),
        _ => ("argsBriefFullChars", "argsBriefTruncated"),
    };
    let full_chars = nonnegative_int(call.get(full_key)).max(text.chars().count());
    let delta_full: isize = if let Some(prev) = call.get(full_key) {
        decimal_len(full_chars) as isize - json_bytes(prev) as isize
    } else {
        (member_bytes(full_key) + decimal_len(full_chars)) as isize
    };
    let delta_trunc: isize = if let Some(prev) = call.get(trunc_key) {
        4isize - json_bytes(prev) as isize
    } else {
        (member_bytes(trunc_key) + 4) as isize
    };
    call.insert(full_key.to_owned(), json!(full_chars));
    call.insert(trunc_key.to_owned(), Value::Bool(true));
    call.insert(field.to_owned(), Value::String(String::new()));
    delta_full + delta_trunc
}

pub fn strip_detail(call: &mut Map<String, Value>, field: &str, text: &str) -> isize {
    2isize - py_ascii_json_string_bytes(text) as isize + elide_detail(call, field, text)
}

pub fn fully_stripped(tool_calls: &[Value]) -> (Vec<Value>, usize) {
    let mut rows = Vec::with_capacity(tool_calls.len());
    let mut growth = 0usize;
    for call in tool_calls {
        let mut row = call.as_object().cloned().unwrap_or_default();
        for (field, _, _) in STRIPPABLE_DETAIL_FIELDS {
            let text = row
                .get(field)
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if !text.is_empty() {
                let d = elide_detail(&mut row, field, &text) - 1;
                if d > 0 {
                    growth += d as usize;
                }
            }
        }
        rows.push(Value::Object(row));
    }
    (rows, growth)
}

pub struct FitTimelineResult {
    pub calls: Vec<Value>,
    pub omitted: usize,
    pub used_bulk: bool,
    pub used_seq: bool,
}

pub fn fit_timeline_byte_budget(
    mut calls: Vec<Value>,
    mut omitted: usize,
    budget_bytes: usize,
) -> FitTimelineResult {
    let mut total: Option<isize> = None;
    let mut used_bulk = false;
    let mut used_seq = false;

    let detail_chars: usize = calls
        .iter()
        .filter_map(Value::as_object)
        .map(|call| {
            STRIPPABLE_DETAIL_FIELDS
                .iter()
                .map(|(f, _, _)| {
                    call.get(*f)
                        .and_then(Value::as_str)
                        .map(|s| s.chars().count())
                        .unwrap_or(0)
                })
                .sum::<usize>()
        })
        .sum();

    if detail_chars > budget_bytes {
        used_bulk = true;
        let (stripped, growth) = fully_stripped(&calls);
        let stripped_total = json_bytes(&Value::Array(stripped.clone()));
        if stripped_total.saturating_sub(growth) > budget_bytes {
            calls = stripped;
            total = Some(stripped_total as isize);
        }
    }

    if total.is_none() {
        let mut cur = json_bytes(&Value::Array(calls.clone())) as isize;
        'outer: for call in &mut calls {
            if let Some(map) = call.as_object_mut() {
                for (field, _, _) in STRIPPABLE_DETAIL_FIELDS {
                    if cur <= budget_bytes as isize {
                        return FitTimelineResult {
                            calls,
                            omitted,
                            used_bulk,
                            used_seq,
                        };
                    }
                    let text = map
                        .get(field)
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    if !text.is_empty() {
                        used_seq = true;
                        cur += strip_detail(map, field, &text);
                    }
                }
            }
            if cur <= budget_bytes as isize {
                break 'outer;
            }
        }
        total = Some(cur);
    }

    let mut cur = total.unwrap_or(0);
    while !calls.is_empty() && cur > budget_bytes as isize {
        let removed = calls.remove(0);
        let comma = if calls.is_empty() { 0 } else { 1 };
        cur -= (json_bytes(&removed) + comma) as isize;
        omitted += 1;
    }

    FitTimelineResult {
        calls,
        omitted,
        used_bulk,
        used_seq,
    }
}

pub fn bounded_browser_tool_timeline(
    value: &Value,
    omitted: Option<&Value>,
    budget_bytes: usize,
) -> (Vec<Value>, usize) {
    let Some(list) = value.as_array() else {
        return (Vec::new(), nonnegative_int(omitted));
    };
    let mut omitted_count =
        nonnegative_int(omitted) + list.len().saturating_sub(SWARM_TOOL_TIMELINE_ROW_LIMIT);
    let start = list.len().saturating_sub(SWARM_TOOL_TIMELINE_ROW_LIMIT);
    let mut calls = Vec::new();
    for source in &list[start..] {
        match bounded_browser_tool_call(source) {
            Some(call) => calls.push(call),
            None => omitted_count += 1,
        }
    }
    let fitted = fit_timeline_byte_budget(calls, omitted_count, budget_bytes);
    (fitted.calls, fitted.omitted)
}

/// Bound reconstructible tool timelines in one request-local snapshot.
/// Returns `(projected_value, changed)`.
pub fn swarm_snapshot_for_browser(value: &Value) -> (Value, bool) {
    let Some(obj) = value.as_object() else {
        return (value.clone(), false);
    };
    let Some(agents_in) = obj.get("agents").and_then(Value::as_array) else {
        return (value.clone(), false);
    };

    let mut budget_bytes = SWARM_TOOL_TIMELINE_JSON_BYTES;
    if obj.get("settled").and_then(Value::as_bool) == Some(true) {
        let timelines = agents_in
            .iter()
            .filter(|a| {
                a.as_object()
                    .map(|m| m.contains_key("toolCalls"))
                    .unwrap_or(false)
            })
            .count();
        budget_bytes =
            budget_bytes.min(SWARM_SETTLED_SNAPSHOT_TIMELINE_JSON_BYTES / timelines.max(1));
    }

    let mut changed = false;
    let mut agents_out = Vec::with_capacity(agents_in.len());
    for source in agents_in {
        let Some(src_obj) = source.as_object() else {
            agents_out.push(source.clone());
            continue;
        };
        if !src_obj.contains_key("toolCalls") {
            agents_out.push(source.clone());
            continue;
        }
        let (calls, omitted) = bounded_browser_tool_timeline(
            src_obj.get("toolCalls").unwrap_or(&Value::Null),
            src_obj.get("toolCallsOmitted"),
            budget_bytes,
        );
        let mut agent = src_obj.clone();
        agent.insert("toolCalls".to_owned(), Value::Array(calls));
        if omitted > 0 {
            agent.insert("toolCallsOmitted".to_owned(), json!(omitted));
        } else {
            agent.remove("toolCallsOmitted");
        }
        let agent_val = Value::Object(agent);
        if &agent_val == source {
            agents_out.push(source.clone());
        } else {
            agents_out.push(agent_val);
            changed = true;
        }
    }

    if !changed {
        return (value.clone(), false);
    }
    let mut out = obj.clone();
    out.insert("agents".to_owned(), Value::Array(agents_out));
    (Value::Object(out), true)
}

/// Count unambiguous file-mutating tool calls in a sub-agent's `tool_log`.
pub fn count_file_writes(tool_log: &[Value]) -> usize {
    tool_log
        .iter()
        .filter(|entry| {
            entry
                .as_object()
                .and_then(|m| m.get("tool"))
                .and_then(Value::as_str)
                .map(|t| FILE_WRITE_TOOLS.contains(&t))
                .unwrap_or(false)
        })
        .count()
}

pub fn bounded_timeline_call(entry: &Value, name: &str) -> Value {
    match entry.as_object() {
        Some(map) => bounded_checkpoint_timeline_call(map, name),
        None => bounded_checkpoint_timeline_call(&Map::new(), name),
    }
}

fn bounded_checkpoint_timeline_call(entry: &Map<String, Value>, name: &str) -> Value {
    let raw_args = value_text(entry.get("args_brief"));
    let args_brief = truncate_chars(&raw_args, SWARM_TOOL_ARGS_BRIEF_CHARS);
    let status = match entry.get("status") {
        Some(v) if is_truthy(Some(v)) => v.clone(),
        _ => Value::String("done".to_owned()),
    };

    let mut call = Map::new();
    call.insert(
        "toolName".to_owned(),
        Value::String(truncate_chars(name, SWARM_TOOL_NAME_CHARS)),
    );
    call.insert("argsBrief".to_owned(), Value::String(args_brief.clone()));
    call.insert("status".to_owned(), status);
    call.insert("preview".to_owned(), Value::String(String::new()));
    call.insert("error".to_owned(), Value::String(String::new()));

    let call_id = entry
        .get("tool_call_id")
        .filter(|v| is_truthy(Some(v)))
        .or_else(|| {
            entry
                .get("provider_tool_call_id")
                .filter(|v| is_truthy(Some(v)))
        });
    if let Some(cid) = call_id {
        call.insert("callId".to_owned(), Value::String(value_text(Some(cid))));
    }
    if let Some(ref_obj) = entry.get("inspectorRef").and_then(Value::as_object) {
        call.insert("inspectorRef".to_owned(), Value::Object(ref_obj.clone()));
    }
    if let Some(elapsed) = entry.get("elapsed") {
        if elapsed.is_number() {
            call.insert("elapsed".to_owned(), elapsed.clone());
        }
    }

    let args_full = declared_full_chars(entry, "args_brief_full_chars", &raw_args);
    if args_brief.chars().count() < args_full {
        call.insert("argsBriefTruncated".to_owned(), Value::Bool(true));
        call.insert("argsBriefFullChars".to_owned(), json!(args_full));
    }

    for (field, full_in, trunc_in, full_out, trunc_out) in [
        (
            "preview",
            "preview_full_chars",
            "preview_truncated",
            "previewFullChars",
            "previewTruncated",
        ),
        (
            "error",
            "error_full_chars",
            "error_truncated",
            "errorFullChars",
            "errorTruncated",
        ),
    ] {
        let raw_text = value_text(entry.get(field));
        let full_chars = declared_full_chars(entry, full_in, &raw_text);
        let visible = truncate_chars(&raw_text, SWARM_TOOL_TIMELINE_DETAIL_CHARS);
        let visible_len = visible.chars().count();
        call.insert(field.to_owned(), Value::String(visible));
        if full_chars > 0 {
            call.insert(full_out.to_owned(), json!(full_chars));
            call.insert(
                trunc_out.to_owned(),
                Value::Bool(is_truthy(entry.get(trunc_in)) || visible_len < full_chars),
            );
        }
    }
    Value::Object(call)
}

/// Derive `(tools, tool_calls, omitted)` from a sub-agent's `tool_log`
/// (matches `lib/swarm/master.py:_snapshot_tool_timeline`).
pub fn snapshot_tool_timeline(tool_log: &[Value]) -> (Vec<String>, Vec<Value>, usize) {
    if tool_log.is_empty() {
        return (Vec::new(), Vec::new(), 0);
    }
    let mut tools = Vec::new();
    let mut seen_tools = HashSet::new();
    let mut tool_calls = Vec::new();
    for entry in tool_log {
        let Some(map) = entry.as_object() else {
            continue;
        };
        let raw_name = value_text(map.get("tool"));
        if raw_name.is_empty() {
            continue;
        }
        let name = truncate_chars(&raw_name, SWARM_TOOL_NAME_CHARS);
        if seen_tools.insert(name.clone()) {
            tools.push(name.clone());
        }
        tool_calls.push(bounded_checkpoint_timeline_call(map, &name));
    }

    let omitted = tool_calls
        .len()
        .saturating_sub(SWARM_TOOL_TIMELINE_ROW_LIMIT);
    if tool_calls.len() > SWARM_TOOL_TIMELINE_ROW_LIMIT {
        let drain_end = tool_calls.len() - SWARM_TOOL_TIMELINE_ROW_LIMIT;
        tool_calls.drain(0..drain_end);
    }
    let fitted = fit_timeline_byte_budget(tool_calls, omitted, SWARM_TOOL_TIMELINE_JSON_BYTES);
    (tools, fitted.calls, fitted.omitted)
}

fn sniff_image_mime(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 8 && &head[0..8] == b"\x89PNG\r\n\x1a\n" {
        return Some("image/png");
    }
    if head.len() >= 3 && &head[0..3] == b"\xff\xd8\xff" {
        return Some("image/jpeg");
    }
    if head.len() >= 6 && (&head[0..6] == b"GIF87a" || &head[0..6] == b"GIF89a") {
        return Some("image/gif");
    }
    if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    None
}

/// Validate one renderer image reference without fetching external data
/// (matches `lib/swarm/agent.py:_safe_flow_image_uri`).
pub fn safe_flow_image_uri(value: &Value) -> Option<String> {
    let s = value.as_str()?;
    if s.is_empty() {
        return None;
    }
    if s.starts_with("http://")
        || s.starts_with("https://")
        || s.starts_with("blob:")
        || s.starts_with('/')
    {
        return if s.chars().count() <= FLOW_ROUND_MAX_STRING_CHARS {
            Some(s.to_owned())
        } else {
            None
        };
    }
    if !s.to_ascii_lowercase().starts_with("data:") {
        let scheme_re = Regex::new(r"^[A-Za-z][A-Za-z0-9+.-]*:").ok()?;
        if s.chars().count() <= FLOW_ROUND_MAX_STRING_CHARS
            && !s.contains("://")
            && !s.starts_with("//")
            && !scheme_re.is_match(s)
        {
            return Some(s.to_owned());
        }
        return None;
    }
    if s.chars().count() > FLOW_ROUND_MAX_IMAGE_URI_CHARS {
        return None;
    }
    let data_re = Regex::new(
        r"(?i)^data:(image/(?:avif|gif|jpeg|png|svg\+xml|webp));base64,([A-Za-z0-9+/]*={0,2})$",
    )
    .ok()?;
    let caps = data_re.captures(s)?;
    let media_type = caps.get(1)?.as_str().to_ascii_lowercase();
    let encoded = caps.get(2)?.as_str();
    if encoded.is_empty() || encoded.len() % 4 != 0 {
        return None;
    }
    let raw = BASE64_STANDARD.decode(encoded).ok()?;
    if raw.is_empty() {
        return None;
    }
    match media_type.as_str() {
        "image/gif" | "image/jpeg" | "image/png" | "image/webp" => {
            let prefix = &raw[..raw.len().min(16)];
            if sniff_image_mime(prefix) != Some(media_type.as_str()) {
                return None;
            }
        }
        "image/avif" => {
            let window_end = raw.len().min(32);
            if raw.len() < 12
                || &raw[4..8] != b"ftyp"
                || !raw[8..window_end].windows(4).any(|w| w == b"avif")
            {
                return None;
            }
        }
        "image/svg+xml" => {
            let head_slice = &raw[..raw.len().min(1024)];
            let trimmed_start = head_slice
                .iter()
                .position(|b| !b.is_ascii_whitespace())
                .unwrap_or(head_slice.len());
            let lower: Vec<u8> = head_slice[trimmed_start..]
                .iter()
                .map(u8::to_ascii_lowercase)
                .collect();
            let starts_svg = lower.starts_with(b"<svg");
            let starts_xml_svg =
                lower.starts_with(b"<?xml") && lower.windows(4).any(|w| w == b"<svg");
            if !(starts_svg || starts_xml_svg) {
                return None;
            }
        }
        _ => return None,
    }
    Some(s.to_owned())
}

/// Return a bounded, context-aware JSON-safe public presentation copy
/// (matches `lib/swarm/agent.py:_sanitize_flow_public_value`).
pub fn sanitize_flow_public_value(value: &Value, depth: usize, field_name: &str) -> Value {
    if field_name == "imageDataUris" || field_name == "qrImages" {
        let Some(items) = value.as_array() else {
            return Value::Array(Vec::new());
        };
        let mut images = Vec::new();
        for item in items.iter().take(FLOW_ROUND_MAX_IMAGE_URIS) {
            if item.is_string() {
                if let Some(uri) = safe_flow_image_uri(item) {
                    images.push(Value::String(uri));
                }
                continue;
            }
            let Some(obj) = item.as_object() else {
                continue;
            };
            let uri_key = if obj.contains_key("uri") {
                "uri"
            } else if obj.contains_key("dataUrl") {
                "dataUrl"
            } else {
                ""
            };
            let uri = if uri_key.is_empty() {
                None
            } else {
                obj.get(uri_key).and_then(safe_flow_image_uri)
            };
            let Some(uri) = uri else {
                continue;
            };
            let mut descriptor = sanitize_flow_public_value(item, depth + 1, "");
            if let Some(d_obj) = descriptor.as_object_mut() {
                d_obj.insert(uri_key.to_owned(), Value::String(uri));
                images.push(descriptor);
            }
        }
        return Value::Array(images);
    }

    match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => value.clone(),
        Value::String(s) => Value::String(truncate_chars(s, FLOW_ROUND_MAX_STRING_CHARS)),
        Value::Array(arr) => {
            if depth >= FLOW_ROUND_MAX_DEPTH {
                return Value::Null;
            }
            Value::Array(
                arr.iter()
                    .take(FLOW_ROUND_MAX_ITEMS)
                    .map(|item| sanitize_flow_public_value(item, depth + 1, ""))
                    .collect(),
            )
        }
        Value::Object(map) => {
            if depth >= FLOW_ROUND_MAX_DEPTH {
                return Value::Null;
            }
            let mut sanitized = Map::new();
            for (k, v) in map.iter().take(FLOW_ROUND_MAX_ITEMS) {
                let key = truncate_chars(k, 128);
                if key == "todoState" || key.starts_with("_runtime") {
                    continue;
                }
                let val = sanitize_flow_public_value(v, depth + 1, &key);
                sanitized.insert(key, val);
            }
            Value::Object(sanitized)
        }
    }
}

/// Snapshot executor-finalized public round fields under strict bounds.
pub fn flow_canonical_public_round(
    round_entry: &Value,
    agent_id: &str,
    tool_call_id: &str,
    tool_args: &Value,
    tool_content: &Value,
    task_id: &str,
) -> Value {
    let mut source = round_entry.as_object().cloned().unwrap_or_default();
    let llm_round = source.get("roundNum").cloned().unwrap_or(Value::Null);
    source.insert("llmRound".to_owned(), llm_round);
    source.insert("taskId".to_owned(), Value::String(task_id.to_owned()));
    source.insert("agentId".to_owned(), Value::String(agent_id.to_owned()));
    source.insert(
        "toolCallId".to_owned(),
        Value::String(tool_call_id.to_owned()),
    );
    source.insert("toolArgs".to_owned(), tool_args.clone());
    source.insert("toolContent".to_owned(), tool_content.clone());

    let mut out = Map::new();
    for (k, v) in source {
        if FLOW_CANONICAL_ROUND_KEYS.contains(&k.as_str()) {
            let sanitized = sanitize_flow_public_value(&v, 0, &k);
            out.insert(k, sanitized);
        }
    }
    Value::Object(out)
}

/// Compatibility helper for `flow_structured_result_meta`.
pub fn flow_structured_result_meta(fn_name: &str, results: &Value) -> Value {
    let keys: &[&str] = match fn_name {
        "todo_write" => FLOW_TODO_WRITE_KEYS,
        "run_command" => FLOW_RUN_COMMAND_KEYS,
        _ => return json!({}),
    };
    let Some(first) = results
        .as_array()
        .and_then(|arr| arr.first())
        .and_then(Value::as_object)
    else {
        return json!({});
    };
    let mut out = Map::new();
    for &k in keys {
        if let Some(v) = first.get(k) {
            out.insert(k.to_owned(), sanitize_flow_public_value(v, 0, ""));
        }
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_json_bytes_counts_astral_surrogates_like_python() {
        assert_eq!(py_ascii_json_string("🧪"), "\"\\ud83e\\uddea\"");
        assert_eq!(py_ascii_json_string_bytes("🧪"), 14);
        assert_eq!(py_ascii_json_string_bytes("中"), 8);
        assert_eq!(py_ascii_json_string_bytes("a\nb"), 6);
    }

    #[test]
    fn browser_snapshot_bounds_and_preserves_identity_flag() {
        let current = json!({
            "agents": [{
                "id": "a",
                "status": "done",
                "toolCalls": [{
                    "toolName": "read_files",
                    "argsBrief": "a.py",
                    "status": "done",
                    "preview": "ok",
                    "error": "",
                    "callId": "c1",
                    "previewFullChars": 2,
                    "previewTruncated": false
                }]
            }],
            "settled": true
        });
        let (_out, changed) = swarm_snapshot_for_browser(&current);
        assert!(!changed);
    }
}
