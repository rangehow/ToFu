//! Pure-Rust stream analysis, intent-stall classification, canned-greeting detection,
//! retry budget math, abnormal terminal recovery, and transport/response/tool recovery
//! planning (`lib/tasks_pkg/stream_handler/`).

use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;

use crate::conv_message_builder::value_to_py_str;
use crate::segments::{execution_batch_keys, is_truthy};

// ── Constants ────────────────────────────────────────────────────────────

pub const END_TURN_MARKER: &str = "[END_TURN:";
pub const END_TURN_AWAITING_HUMAN: &str = "awaiting_human";
pub const END_TURN_DONE: &str = "done";
pub const END_TURN_BLOCKED: &str = "blocked";
pub const SILENT_TURN_MARKER: &str = "[SILENT]";

pub const ABNORMAL_TERMINAL_RECOVERY_MAX: i64 = 2;
pub const ZERO_BYTE_STALL_THRESHOLD_MS: f64 = 60_000.0;
pub const PREMATURE_RETRY_MAX_CLASSIC: i64 = 16;
pub const PREMATURE_RETRY_MAX_ZERO_BYTE: i64 = 16;
pub const PREMATURE_RETRY_MAX_ZERO_BYTE_STALLED: i64 = 2;
pub const NO_ACTIONABLE_RETRY_MAX: i64 = 2;
pub const NO_ACTIONABLE_CONSECUTIVE_RETRY_MAX: i64 = 1;
pub const EMPTY_STOP_RETRY_MAX: i64 = 2;
pub const CANNED_GREETING_RETRY_MAX: i64 = 2;
pub const TOOL_CALLS_NO_PAYLOAD_RETRY_MAX: i64 = 2;
pub const GATEWAY_LIMIT_RETRY_MAX: i64 = 2;
pub const ZERO_BYTE_BACKOFF_BASE_S: f64 = 0.5;
pub const ZERO_BYTE_BACKOFF_MAX_S: f64 = 8.0;

pub const NUDGE_TEXT: &str = "\
[SYSTEM: UNRESOLVED TOOL FAILURE]\n\
A previous tool call was rejected or failed, and no later tool result \
has resolved that failure. This response contains no tool calls.\n\n\
Inspect the failure evidence before deciding the next action. A failed \
command may already have executed and changed state; do not blindly \
repeat side effects. If recovery is needed, use an appropriate tool, \
adjusting invalid arguments or checking existing state first.\n\
If you are waiting on the user, or the task is genuinely finished or \
blocked, end your turn with [END_TURN: awaiting_human], \
[END_TURN: done] or [END_TURN: blocked] so this is not \
mistaken for an interrupted turn.";

const HUMAN_HANDOFF_TOOLS: &[&str] = &["ask_user", "request_human_input"];
const NON_RETRYABLE_MARKERS: &[&str] =
    &["is not a real tool", "not in the list of tools available"];
const OUTPUT_LIMIT_FINISH_REASONS: &[&str] = &["length", "max_tokens"];

const LEGACY_STREAM_SEMANTIC_KEYS: &[&str] = &[
    "_stream_state",
    "_stream_anomaly",
    "_missing_done",
    "_missing_finish_reason",
    "_malformed_stream",
    "_malformed_frames",
    "_semantic_progress_timeout",
    "_semantic_idle_timeout_ms",
    "_no_actionable_timeout",
    "_no_actionable_timeout_s",
    "_empty_stop",
    "_tool_calls_void",
];

// ── Regexes ──────────────────────────────────────────────────────────────

fn end_turn_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[END_TURN:[^\]]*\]").expect("valid regex"))
}

fn end_turn_fragment_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[END_TURN(?::[^\]]*)?$").expect("valid regex"))
}

fn triple_newline_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\n{3,}").expect("valid regex"))
}

fn canned_greeting_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?is)^\s*(?:hi|hello|hey|greetings|good\s+(?:morning|afternoon|evening|day)|你好|您好|嗨|哈喽)[\s!！?？,，.。·~～:：;；—–-]{0,3}.{0,24}?(?:how\s+(?:can|may|could)\s+i\s+(?:help|assist)|what\s+can\s+i\s+do|can\s+i\s+(?:help|assist)|我能为您做些什么|我可以为你做些什么|有什么可以帮|需要.{0,6}帮助|怎么帮|如何帮)",
        )
        .expect("valid regex")
    })
}

fn system_reminder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<system-reminder>.*?</system-reminder>").expect("valid regex")
    })
}

fn smalltalk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:hi+|hello+|hey+|yo|hiya|howdy|greetings|good\s+(?:morning|afternoon|evening|day)|你好|您好|嗨|哈喽|在吗|在么|早|早上好|上午好|下午好|晚上好|thanks|thank\s+you|thx|谢谢|感谢|多谢)[\s!！?？,，.。·~～:：;；—–-]*$",
        )
        .expect("valid regex")
    })
}

// ── _intent_stall ────────────────────────────────────────────────────────

pub fn parse_end_turn_reason(content: &str) -> Option<String> {
    if content.is_empty() || !content.contains(END_TURN_MARKER) {
        return None;
    }
    let mut reason: Option<String> = None;
    for m in end_turn_token_re().find_iter(content) {
        let tok = m.as_str();
        let inner = &tok[END_TURN_MARKER.len()..tok.len() - 1];
        let cand = inner.trim().to_lowercase();
        if matches!(
            cand.as_str(),
            END_TURN_AWAITING_HUMAN | END_TURN_DONE | END_TURN_BLOCKED
        ) {
            reason = Some(cand);
        }
    }
    reason
}

pub fn is_silent_turn(content: &str) -> bool {
    if content.is_empty() || !content.contains(SILENT_TURN_MARKER) {
        return false;
    }
    let stripped = end_turn_token_re().replace_all(content, "");
    stripped.replace(SILENT_TURN_MARKER, "").trim().is_empty()
}

pub fn strip_silent_turn_marker(content: &str) -> String {
    if content.is_empty() || !content.contains(SILENT_TURN_MARKER) {
        return content.to_string();
    }
    if is_silent_turn(content) {
        String::new()
    } else {
        content.to_string()
    }
}

pub fn strip_end_turn_marker(content: &str) -> String {
    if content.is_empty() || !content.contains(END_TURN_MARKER) {
        return content.to_string();
    }
    let out = end_turn_token_re().replace_all(content, "");
    let collapsed = triple_newline_re().replace_all(&out, "\n\n");
    collapsed.trim_end().to_string()
}

pub fn hold_silent_text_delta_check(content: &str) -> bool {
    if is_silent_turn(content) {
        return true;
    }
    let without_end = end_turn_token_re().replace_all(content, "");
    let without_frag = end_turn_fragment_re().replace(&without_end, "");
    let candidate = without_frag.trim();
    if candidate.is_empty() || !SILENT_TURN_MARKER.starts_with(candidate) {
        return false;
    }
    candidate == content.trim()
}

pub fn round_failed(entry: &Value) -> bool {
    let Some(eo) = entry.as_object() else {
        return false;
    };
    let status = eo
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    if matches!(status.as_str(), "rejected" | "error" | "failed" | "timeout") {
        return true;
    }
    if let Some(results) = eo.get("results").and_then(Value::as_array) {
        for res in results {
            let Some(ro) = res.as_object() else {
                continue;
            };
            if is_truthy(ro.get("notRun")) {
                return true;
            }
            let badge = ro
                .get("badge")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase();
            if matches!(badge.as_str(), "blocked" | "error" | "failed" | "timeout") {
                return true;
            }
            if ro.get("type").and_then(Value::as_str) == Some("error") {
                return true;
            }
            if let Some(code) = ro.get("exitCode") {
                let is_ok_code = code.is_null()
                    || code
                        .as_str()
                        .is_some_and(|s| matches!(s, "" | "0" | "background"))
                    || code.as_i64() == Some(0);
                if !is_ok_code {
                    return true;
                }
            }
        }
    }
    false
}

pub fn is_non_retryable(entry: &Value) -> bool {
    let Some(eo) = entry.as_object() else {
        return false;
    };
    let has_rej = is_truthy(eo.get("_rejected"))
        || eo
            .get("results")
            .and_then(Value::as_array)
            .is_some_and(|arr| {
                arr.iter()
                    .any(|r| is_truthy(r.get("rejected")) || is_truthy(r.get("_rejected")))
            });
    let mut blob = String::new();
    if has_rej {
        if let Some(v) = eo.get("_rejected").filter(|v| is_truthy(Some(*v))) {
            blob.push_str(&value_to_py_str(v));
        }
        if let Some(arr) = eo.get("results").and_then(Value::as_array) {
            for res in arr {
                let part = res
                    .get("reason")
                    .filter(|v| is_truthy(Some(*v)))
                    .or_else(|| res.get("content").filter(|v| is_truthy(Some(*v))))
                    .map(value_to_py_str)
                    .unwrap_or_default();
                blob.push_str(&part);
            }
        }
    } else if let Some(arr) = eo.get("results").and_then(Value::as_array) {
        let parts: Vec<String> = arr
            .iter()
            .map(|r| {
                r.get("reason")
                    .filter(|v| is_truthy(Some(*v)))
                    .or_else(|| r.get("content").filter(|v| is_truthy(Some(*v))))
                    .map(value_to_py_str)
                    .unwrap_or_default()
            })
            .collect();
        blob = parts.join(" ");
    }
    let low = blob.to_lowercase();
    NON_RETRYABLE_MARKERS.iter().any(|m| low.contains(m))
}

fn ordered_rounds(task: &Value) -> Vec<Value> {
    let Some(arr) = task
        .as_object()
        .and_then(|o| o.get("toolRounds"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    arr.iter().filter(|r| r.is_object()).cloned().collect()
}

pub fn uncovered_failure(task: &Value) -> Option<Value> {
    let ordered = ordered_rounds(task);
    if ordered.is_empty() {
        return None;
    }
    let batch_keys = execution_batch_keys(&ordered);
    let last_key = batch_keys.last().unwrap();
    let mut last_failed: Option<Value> = None;
    for (r, bk) in ordered.iter().zip(batch_keys.iter()) {
        if bk == last_key && round_failed(r) {
            last_failed = Some(r.clone());
        }
    }
    last_failed
}

pub fn awaiting_human(task: &Value, assistant_msg: &Value, content: &str) -> bool {
    if let Some(tcs) = assistant_msg
        .as_object()
        .and_then(|o| o.get("tool_calls"))
        .and_then(Value::as_array)
    {
        for tc in tcs {
            let name = tc
                .get("function")
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if HUMAN_HANDOFF_TOOLS.contains(&name) {
                return true;
            }
        }
    }
    for entry in ordered_rounds(task) {
        let tool_name = entry
            .get("tool")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| entry.get("toolName").and_then(Value::as_str))
            .unwrap_or("");
        if HUMAN_HANDOFF_TOOLS.contains(&tool_name) {
            return true;
        }
        if matches!(
            entry.get("status").and_then(Value::as_str),
            Some("awaiting_human" | "awaiting_stdin" | "pending_approval")
        ) {
            return true;
        }
    }
    if is_truthy(task.get("_pendingHumanGuidance")) || is_truthy(task.get("pendingGuidanceId")) {
        return true;
    }
    parse_end_turn_reason(content).is_some()
}

pub fn build_stall_nudge_record(task: &Value, round_num: i64) -> Value {
    let entry = uncovered_failure(task).unwrap_or_else(|| Value::Object(Map::new()));
    let meta = entry
        .get("results")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_object);
    let tool = entry
        .get("toolName")
        .filter(|v| is_truthy(Some(*v)))
        .or_else(|| entry.get("tool").filter(|v| is_truthy(Some(*v))))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let failed_round = entry.get("roundNum").cloned().unwrap_or(Value::Null);
    let badge = meta
        .and_then(|m| m.get("badge"))
        .filter(|v| is_truthy(Some(*v)))
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    json!({
        "round": round_num + 2,
        "tool": tool,
        "failedRound": failed_round,
        "badge": badge,
        "prompt": NUDGE_TEXT,
        "max": 1,
    })
}

pub fn should_nudge_intent_stall(
    task: &Value,
    assistant_msg: &Value,
    content: &str,
    has_external_blocker: bool,
) -> (bool, &'static str) {
    if content.trim().is_empty() {
        return (false, "no_content");
    }
    if is_truthy(assistant_msg.get("tool_calls")) {
        return (false, "has_tool_calls");
    }
    if awaiting_human(task, assistant_msg, content) {
        return (false, "awaiting_human");
    }
    if ordered_rounds(task).is_empty() {
        return (false, "no_tool_rounds");
    }
    if has_external_blocker {
        return (false, "external_blocker");
    }
    let Some(entry) = uncovered_failure(task) else {
        return (false, "prev_tool_ok");
    };
    if is_non_retryable(&entry) {
        return (false, "non_retryable");
    }
    (true, "intent_stall")
}

// ── _canned_greeting ─────────────────────────────────────────────────────

pub fn strip_tofu_context_envelopes(input: &str) -> String {
    // Matches: <!-- tofu-context:([^:\n]+):start -->.*?<!-- tofu-context:\1:end --> (DOTALL)
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let start_prefix = "<!-- tofu-context:";
    let start_suffix = ":start -->";
    while let Some(pos) = rest.find(start_prefix) {
        out.push_str(&rest[..pos]);
        let after_prefix = &rest[pos + start_prefix.len()..];
        let Some(end_tag_pos) = after_prefix.find(start_suffix) else {
            out.push_str(&rest[pos..]);
            return out;
        };
        let label = &after_prefix[..end_tag_pos];
        if label.is_empty() || label.contains(':') || label.contains('\n') {
            out.push_str(start_prefix);
            rest = after_prefix;
            continue;
        }
        let body_start = &after_prefix[end_tag_pos + start_suffix.len()..];
        let closing = format!("<!-- tofu-context:{label}:end -->");
        if let Some(close_pos) = body_start.find(&closing) {
            rest = &body_start[close_pos + closing.len()..];
        } else {
            out.push_str(&rest[pos..]);
            return out;
        }
    }
    out.push_str(rest);
    out
}

pub fn message_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|b| {
                let bo = b.as_object()?;
                if bo.get("type").and_then(Value::as_str) == Some("text") {
                    Some(bo.get("text").map(value_to_py_str).unwrap_or_default())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

pub fn user_own_text(content: &Value) -> String {
    let flat = message_text(content);
    let stripped = strip_tofu_context_envelopes(&flat);
    system_reminder_re()
        .replace_all(&stripped, "")
        .trim()
        .to_string()
}

pub fn last_user_is_smalltalk(messages: &[Value]) -> bool {
    for m in messages.iter().rev() {
        let Some(mo) = m.as_object() else {
            continue;
        };
        if mo.get("role").and_then(Value::as_str) != Some("user") {
            continue;
        }
        let text = user_own_text(mo.get("content").unwrap_or(&Value::Null));
        if text.is_empty() {
            continue;
        }
        if text.chars().count() > 30 {
            return false;
        }
        return smalltalk_re().is_match(&text);
    }
    false
}

pub fn is_canned_greeting_reply(content: &str, messages: &[Value]) -> bool {
    let text = content.trim();
    if text.is_empty() || text.chars().count() > 60 {
        return false;
    }
    if !canned_greeting_re().is_match(text) {
        return false;
    }
    if messages.is_empty() {
        return false;
    }
    !last_user_is_smalltalk(messages)
}

// ── _budget ──────────────────────────────────────────────────────────────

pub fn zero_byte_backoff_base(attempt: i64) -> f64 {
    let exp = (attempt - 1).clamp(0, 30) as u32;
    let raw = ZERO_BYTE_BACKOFF_BASE_S * (1u64 << exp) as f64;
    raw.min(ZERO_BYTE_BACKOFF_MAX_S)
}

// ── _terminal_recovery ───────────────────────────────────────────────────

pub fn abnormal_terminal_kind(
    assistant_msg: &Value,
    finish_reason: &str,
    task: &Value,
    usage: Option<&Value>,
) -> Option<&'static str> {
    if is_truthy(task.get("aborted")) || is_truthy(task.get("error")) {
        return None;
    }
    if OUTPUT_LIMIT_FINISH_REASONS.contains(&finish_reason) {
        let content = assistant_msg
            .get("content")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut awaiting_ev = assistant_msg.as_object().cloned().unwrap_or_default();
        awaiting_ev.insert("tool_calls".to_string(), Value::Array(Vec::new()));
        let check_content = if parse_end_turn_reason(content).is_some() {
            content
        } else {
            ""
        };
        if awaiting_human(task, &Value::Object(awaiting_ev), check_content) {
            return None;
        }
        return Some("output_limit");
    }
    let content = assistant_msg
        .get("content")
        .and_then(Value::as_str)
        .unwrap_or("");
    if awaiting_human(task, assistant_msg, content) {
        return None;
    }
    if let Some(u) = usage {
        if is_truthy(u.get("_semantic_progress_timeout"))
            || is_truthy(u.get("_no_actionable_timeout"))
        {
            return None;
        }
        if is_truthy(u.get("_stream_anomaly")) && !is_truthy(u.get("_empty_stop")) {
            return None;
        }
    }
    if is_truthy(assistant_msg.get("tool_calls")) {
        return None;
    }
    if !matches!(finish_reason, "stop" | "tool_calls" | "tool_use") {
        return None;
    }
    if usage.is_some_and(|u| is_truthy(u.get("_unresolved_tool_marker"))) {
        return Some("unresolved_tool_marker");
    }
    if matches!(finish_reason, "tool_calls" | "tool_use") {
        return Some("tool_calls_no_payload");
    }
    if content.trim().is_empty() {
        return Some("empty_stop");
    }
    None
}

/// Build the sanitized cut assistant message and recovery notice for `_continue_from_output_limit`.
pub fn build_output_limit_continuation(assistant_msg: &Value, base_notice: &str) -> Value {
    let mut cut = assistant_msg.as_object().cloned().unwrap_or_default();
    let cut_calls = cut
        .remove("tool_calls")
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default();
    let responses_replay_types = ["reasoning", "message", "tofu_state_origin"];
    let orig_responses = assistant_msg
        .get("_responses_items")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_incomplete_responses = orig_responses.iter().any(|item| {
        item.as_object().is_some_and(|o| {
            !matches!(
                o.get("type").and_then(Value::as_str),
                Some("reasoning" | "message" | "tofu_state_origin")
            )
        })
    });
    let kept_responses: Vec<Value> = orig_responses
        .into_iter()
        .filter(|item| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| responses_replay_types.contains(&t))
        })
        .collect();
    cut.insert("_responses_items".to_string(), Value::Array(kept_responses));

    let orig_anthropic = assistant_msg
        .get("_anthropic_content_blocks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let has_incomplete_anthropic = orig_anthropic.iter().any(|block| {
        block.as_object().is_some_and(|o| {
            !matches!(
                o.get("type").and_then(Value::as_str),
                Some("text" | "thinking" | "redacted_thinking")
            )
        })
    });
    let kept_anthropic: Vec<Value> = orig_anthropic
        .into_iter()
        .filter(|block| {
            block
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                .is_some_and(|t| matches!(t, "text" | "thinking" | "redacted_thinking"))
        })
        .collect();
    cut.insert(
        "_anthropic_content_blocks".to_string(),
        Value::Array(kept_anthropic),
    );

    let names = if cut_calls.is_empty() {
        "none".to_string()
    } else {
        let collected: Vec<String> = cut_calls
            .iter()
            .filter_map(|c| c.as_object())
            .map(|co| {
                co.get("function")
                    .and_then(Value::as_object)
                    .and_then(|f| f.get("name"))
                    .filter(|v| is_truthy(Some(*v)))
                    .map(value_to_py_str)
                    .unwrap_or_else(|| "unknown".to_string())
            })
            .collect();
        if collected.is_empty() {
            "none".to_string()
        } else {
            collected.join(", ")
        }
    };

    let mut text = base_notice.to_string();
    if !cut_calls.is_empty() {
        text.push_str(&format!(
            "\nThe cut response proposed incomplete tool call(s): {names}. Their arguments were not executed or replayed; issue any still needed operation afresh with complete arguments."
        ));
    }
    if has_incomplete_responses {
        text.push_str("\nThe cut response contained an incomplete Responses item. It was not executed or replayed; issue any needed operation afresh.");
    }
    if has_incomplete_anthropic {
        text.push_str("\nThe cut response contained an incomplete Anthropic tool item. It was not executed or replayed; issue any needed operation afresh.");
    }
    json!({
        "cut": Value::Object(cut),
        "text": text,
    })
}

// ── _transport_recovery ──────────────────────────────────────────────────

pub fn diagnostic_seconds(val: Option<&Value>, fallback: f64) -> f64 {
    let parsed = match val {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(v) if v.is_finite() => v.max(0.0),
        _ => fallback.max(0.0),
    }
}

pub fn diagnostic_milliseconds(val: Option<&Value>, fallback_seconds: f64) -> f64 {
    let parsed = match val {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        _ => None,
    };
    match parsed {
        Some(v) if v.is_finite() => (v / 1000.0).max(0.0),
        _ => fallback_seconds.max(0.0),
    }
}

pub fn stream_diagnostics(usage: Option<&Value>) -> Value {
    let empty = Map::new();
    let values = usage.and_then(Value::as_object).unwrap_or(&empty);
    let network_route = values.get("_network_route").and_then(Value::as_object);
    let trace_id = values
        .get("trace_id")
        .cloned()
        .unwrap_or_else(|| Value::String("N/A".to_string()));
    let resp_trace_id = values
        .get("resp_trace_id")
        .cloned()
        .unwrap_or_else(|| Value::String(String::new()));
    let stream_elapsed_ms = values
        .get("stream_elapsed_ms")
        .cloned()
        .unwrap_or_else(|| json!(0));
    let stream_anomaly = values
        .get("_stream_anomaly")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let empty_stop = values
        .get("_empty_stop")
        .cloned()
        .unwrap_or(Value::Bool(false));
    let route_id: String = network_route
        .and_then(|nr| nr.get("routeId"))
        .filter(|v| is_truthy(Some(*v)))
        .map(value_to_py_str)
        .unwrap_or_else(|| "unknown".to_string())
        .chars()
        .take(160)
        .collect();
    let route_mode: String = network_route
        .and_then(|nr| nr.get("routeMode"))
        .filter(|v| is_truthy(Some(*v)))
        .map(value_to_py_str)
        .unwrap_or_else(|| "unknown".to_string())
        .chars()
        .take(24)
        .collect();
    let failure_stage: String = values
        .get("_failure_stage")
        .filter(|v| is_truthy(Some(*v)))
        .map(value_to_py_str)
        .unwrap_or_default()
        .chars()
        .take(80)
        .collect();
    let semantic_progress_timeout = is_truthy(values.get("_semantic_progress_timeout"))
        || is_truthy(values.get("_no_actionable_timeout"));
    let chunks_received = values
        .get("_chunks_received")
        .cloned()
        .unwrap_or(Value::Null);

    json!({
        "trace_id": trace_id,
        "resp_trace_id": resp_trace_id,
        "stream_elapsed_ms": stream_elapsed_ms,
        "stream_anomaly": stream_anomaly,
        "empty_stop": empty_stop,
        "route_id": route_id,
        "route_mode": route_mode,
        "failure_stage": failure_stage,
        "semantic_progress_timeout": semantic_progress_timeout,
        "chunks_received": chunks_received,
    })
}

#[allow(clippy::too_many_arguments)]
pub fn build_abnormal_retry_phase_fields(
    model: &str,
    elapsed_ms: f64,
    route_id: &str,
    route_mode: &str,
    failure_stage: &str,
    semantic_progress_timeout: bool,
    semantic_stall_s: f64,
    request_elapsed_s: f64,
    is_zero_byte: bool,
    retry_count: i64,
    retry_cap: i64,
    retry_bucket: &str,
    backoff_seconds: f64,
) -> Value {
    let (detail_key, detail) = if semantic_progress_timeout {
        (
            "stream.phase.semanticProgressTimeoutRetry".to_string(),
            format!(
                "{model} produced no new reasoning progress, assistant text, or tool action for {semantic_stall_s:.1}s (request elapsed {request_elapsed_s:.1}s); retrying on another slot ({retry_count}/{retry_cap})…"
            ),
        )
    } else if is_zero_byte {
        (
            "stream.phase.emptyStreamRetry".to_string(),
            format!(
                "{model} returned an empty stream over {route_id} after {:.1}s; retrying ({retry_count}/{retry_cap})…",
                elapsed_ms / 1000.0
            ),
        )
    } else {
        let suffix = match route_mode {
            "direct" => "Direct",
            "proxy" | "env" => "Proxy",
            "desktop" => "Desktop",
            _ => "Unknown",
        };
        (
            format!("stream.phase.streamInterruptedRetry{suffix}"),
            format!(
                "{model} stream ended over {route_id} after {:.1}s; retrying on another slot ({retry_count}/{retry_cap})…",
                elapsed_ms / 1000.0
            ),
        )
    };
    let round_1 = |x: f64| (x * 10.0).round() / 10.0;
    let round_2 = |x: f64| (x * 100.0).round() / 100.0;
    let mut detail_args = Map::new();
    detail_args.insert("model".into(), Value::String(model.into()));
    detail_args.insert(
        "elapsed".into(),
        json!(round_1(if semantic_progress_timeout {
            semantic_stall_s
        } else {
            elapsed_ms / 1000.0
        })),
    );
    if semantic_progress_timeout {
        detail_args.insert("requestElapsed".into(), json!(round_1(request_elapsed_s)));
    }
    detail_args.insert("attempt".into(), json!(retry_count));
    detail_args.insert("max".into(), json!(retry_cap));
    detail_args.insert("backoff".into(), json!(round_1(backoff_seconds)));

    json!({
        "attempt": retry_count,
        "max": retry_cap,
        "bucket": retry_bucket,
        "backoff_s": round_2(backoff_seconds),
        "errorKind": if semantic_progress_timeout { "semantic_progress_timeout" } else { "premature_close" },
        "routeId": route_id,
        "routeMode": route_mode,
        "failureStage": failure_stage,
        "detail": detail,
        "detailKey": detail_key,
        "detailArgs": Value::Object(detail_args),
    })
}

/// Classify empty abnormal stream and compute retry vs exhaustion plan.
#[allow(clippy::too_many_arguments)]
pub fn classify_empty_abnormal_stream(
    usage: Option<&Value>,
    round_thinking_len: usize,
    round_content: &str,
    stream_elapsed_ms: f64,
    stream_anomaly: bool,
    semantic_progress_timeout: bool,
    is_zero_byte: bool,
    phase_retry_count: i64,
    no_actionable_streak: i64,
    model: &str,
    round_num: i64,
    trace_id: &str,
    route_id: &str,
    route_mode: &str,
    failure_stage: &str,
) -> Value {
    let empty = Map::new();
    let uv = usage.and_then(Value::as_object).unwrap_or(&empty);
    let no_actionable_window_s = diagnostic_milliseconds(
        uv.get("_semantic_idle_timeout_ms"),
        diagnostic_seconds(uv.get("_no_actionable_timeout_s"), 0.0),
    );
    let fallback_stall = diagnostic_seconds(
        uv.get("_no_actionable_stall_elapsed_s"),
        if no_actionable_window_s > 0.0 {
            no_actionable_window_s
        } else {
            stream_elapsed_ms / 1000.0
        },
    );
    let semantic_stall_s =
        diagnostic_milliseconds(uv.get("_semantic_progress_idle_ms"), fallback_stall);
    let request_elapsed_s = diagnostic_seconds(
        uv.get("_no_actionable_request_elapsed_s"),
        stream_elapsed_ms / 1000.0,
    );
    let reasoning_progress_chunks = uv
        .get("_no_actionable_reasoning_chunks")
        .and_then(Value::as_i64)
        .unwrap_or(0)
        .max(0);
    let reasoning_progress_chars = uv
        .get("_no_actionable_reasoning_chars")
        .and_then(Value::as_i64)
        .unwrap_or(round_thinking_len as i64)
        .max(0);

    let blank = round_content.trim().is_empty();
    let is_classic_premature = blank && round_thinking_len > 1000;
    let is_semantic_timeout = semantic_progress_timeout && blank;
    let is_anomaly_empty = blank && stream_anomaly && !is_zero_byte;
    let is_zero_byte_stalled = is_zero_byte && stream_elapsed_ms >= ZERO_BYTE_STALL_THRESHOLD_MS;

    if !(is_classic_premature || is_anomaly_empty || is_zero_byte) {
        return json!({"matched": false});
    }

    let abnormal_type = if is_semantic_timeout {
        "semantic_progress_timeout"
    } else if is_classic_premature {
        "premature_close"
    } else if is_zero_byte {
        "zero_byte"
    } else {
        "stream_anomaly"
    };
    let retry_cap = if is_semantic_timeout {
        NO_ACTIONABLE_RETRY_MAX
    } else if is_zero_byte_stalled {
        PREMATURE_RETRY_MAX_ZERO_BYTE_STALLED
    } else if is_zero_byte {
        PREMATURE_RETRY_MAX_ZERO_BYTE
    } else {
        PREMATURE_RETRY_MAX_CLASSIC
    };
    let retry_bucket = if is_semantic_timeout {
        "semantic_progress_timeout"
    } else if is_zero_byte_stalled {
        "zero_byte_stalled"
    } else if is_zero_byte {
        "zero_byte"
    } else {
        "classic"
    };
    let streak = if is_semantic_timeout {
        no_actionable_streak
    } else {
        0
    };
    let streak_exhausted = is_semantic_timeout && streak >= NO_ACTIONABLE_CONSECUTIVE_RETRY_MAX;

    if phase_retry_count < retry_cap && !streak_exhausted {
        let next_retry = phase_retry_count + 1;
        return json!({
            "matched": true,
            "action": "continue",
            "abnormal_type": abnormal_type,
            "retry_cap": retry_cap,
            "retry_bucket": retry_bucket,
            "next_retry_count": next_retry,
            "is_semantic_timeout": is_semantic_timeout,
            "is_zero_byte_stalled": is_zero_byte_stalled,
            "semantic_stall_s": semantic_stall_s,
            "request_elapsed_s": request_elapsed_s,
            "reasoning_progress_chunks": reasoning_progress_chunks,
            "reasoning_progress_chars": reasoning_progress_chars,
        });
    }

    let finish_reason = if is_semantic_timeout {
        "abnormal_stop"
    } else if is_classic_premature {
        "premature_close"
    } else {
        "abnormal_stop"
    };
    let mut extensions = json!({
        "failureStage": failure_stage,
        "routeId": route_id,
        "routeMode": route_mode,
    });
    let mut retry_budget_detail = format!("phase={phase_retry_count}/{retry_cap}");
    if is_semantic_timeout || is_zero_byte_stalled {
        extensions["autoRetryExhausted"] = Value::Bool(true);
        if is_semantic_timeout {
            retry_budget_detail.push_str(&format!(
                "; consecutive={streak}/{NO_ACTIONABLE_CONSECUTIVE_RETRY_MAX}"
            ));
        }
    }
    let message = if is_semantic_timeout {
        format!(
            "⚠️ 模型连续 {semantic_stall_s:.1} 秒没有新的推理进展、正文或工具动作\nNo new reasoning progress, assistant text, or tool action for {semantic_stall_s:.1}s"
        )
    } else if is_zero_byte_stalled {
        "⚠️ 上游长时间没有返回任何流数据\nUpstream returned no stream data for an extended period"
            .to_string()
    } else {
        String::new()
    };
    let hint: Value = if is_semantic_timeout {
        Value::String("系统已自动尝试其他同模型槽位；继续自动重放收益很低，已停止避免长时间空耗。\n\nAlternate slots for the same model were tried automatically; replay stopped to avoid another long no-progress loop.".to_string())
    } else if is_zero_byte_stalled {
        Value::String("已自动尝试其他同模型槽位；上游持续无数据时自动重放收益很低，已停止避免长时间空耗。\n\nAlternate slots for the same model were tried automatically; replay stopped to avoid another long silent stall.".to_string())
    } else {
        Value::Null
    };
    let detail = format!(
        "Retry budget exhausted ({retry_budget_detail}). type={abnormal_type} bucket={retry_bucket} M-TraceId={trace_id} request_elapsed={request_elapsed_s:.1}s last_progress_age={semantic_stall_s:.1}s reasoning={reasoning_progress_chars}chars/{reasoning_progress_chunks}chunks"
    );
    let raw = format!(
        "abnormal_type={abnormal_type} bucket={retry_bucket} retry_budget={retry_budget_detail} thinking={round_thinking_len}chars reasoning_progress={reasoning_progress_chars}chars/{reasoning_progress_chunks}chunks request_elapsed={request_elapsed_s:.1}s last_progress_age={semantic_stall_s:.1}s content={}chars",
        round_content.chars().count()
    );

    json!({
        "matched": true,
        "action": "break",
        "finish_reason": finish_reason,
        "loop_exit_reason": format!("{finish_reason}_retries_exhausted_round_{round_num}"),
        "abnormal_type": abnormal_type,
        "retry_bucket": retry_bucket,
        "retry_budget_detail": retry_budget_detail,
        "semantic_stall_s": semantic_stall_s,
        "reasoning_progress_chunks": reasoning_progress_chunks,
        "reasoning_progress_chars": reasoning_progress_chars,
        "envelope": {
            "kind": finish_reason,
            "message": message,
            "hint": hint,
            "detail": detail,
            "model": model,
            "context": format!("round-{round_num}"),
            "source": "llm-stream",
            "raw": raw,
            "extensions": extensions,
        }
    })
}

// ── api.py compatibility usage projection ────────────────────────────────

pub fn compatibility_usage_from_typed_stream(
    usage: Option<&Value>,
    state: &str,
    saw_done: bool,
    saw_finish_reason: bool,
    malformed_frame_count: i64,
    semantic_idle_timeout_ms: i64,
    tool_payload_missing_cause: &str,
) -> Value {
    let mut values = usage
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    for key in LEGACY_STREAM_SEMANTIC_KEYS {
        values.remove(*key);
    }
    values.insert("_stream_state".into(), Value::String(state.into()));
    if state == "client_aborted" {
        return Value::Object(values);
    }
    if !saw_done {
        values.insert("_missing_done".into(), Value::Bool(true));
    }
    if !saw_finish_reason {
        values.insert("_missing_finish_reason".into(), Value::Bool(true));
    }
    if state != "provider_finished" {
        values.insert("_stream_anomaly".into(), Value::Bool(true));
    }
    match state {
        "malformed_stream" => {
            values.insert("_malformed_stream".into(), Value::Bool(true));
            values.insert(
                "_malformed_frames".into(),
                json!(malformed_frame_count.max(1)),
            );
        }
        "semantic_progress_timeout" | "no_actionable_output" => {
            values.insert("_no_actionable_timeout".into(), Value::Bool(true));
            if state == "semantic_progress_timeout" {
                values.insert("_semantic_progress_timeout".into(), Value::Bool(true));
            }
            values.insert(
                "_semantic_idle_timeout_ms".into(),
                json!(semantic_idle_timeout_ms),
            );
            let secs = ((semantic_idle_timeout_ms as f64) / 1000.0 * 1000.0).round() / 1000.0;
            values.insert("_no_actionable_timeout_s".into(), json!(secs));
        }
        "empty_response" => {
            values.insert("_empty_stop".into(), Value::Bool(true));
        }
        "tool_payload_missing" => {
            let cause = if tool_payload_missing_cause.is_empty() {
                "gateway_no_payload"
            } else {
                tool_payload_missing_cause
            };
            values.insert("_tool_calls_void".into(), Value::String(cause.into()));
        }
        _ => {}
    }
    Value::Object(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_end_turn_and_silent_markers() {
        assert_eq!(
            parse_end_turn_reason("All set. [END_TURN: done]"),
            Some("done".to_string())
        );
        assert_eq!(parse_end_turn_reason("[END_TURN: banana]"), None);
        assert_eq!(
            strip_end_turn_marker("Hello\n\n\n[END_TURN: banana]  "),
            "Hello"
        );
        assert!(is_silent_turn("  [SILENT] \n"));
        assert!(!is_silent_turn("Hello [SILENT]"));
        assert!(hold_silent_text_delta_check("[SIL"));
        assert!(!hold_silent_text_delta_check("Hello"));
    }

    #[test]
    fn test_canned_greeting_detector() {
        let real_msgs = vec![json!({"role": "user", "content": "Fix the bug in parser.rs"})];
        assert!(is_canned_greeting_reply(
            "Hi! How can I help you today?",
            &real_msgs
        ));
        let smalltalk_msgs = vec![json!({
            "role": "user",
            "content": "<!-- tofu-context:date:start -->2026<!-- tofu-context:date:end -->你好！"
        })];
        assert!(!is_canned_greeting_reply(
            "你好！有什么可以帮你的？",
            &smalltalk_msgs
        ));
    }

    #[test]
    fn test_intent_stall_four_criteria() {
        let task = json!({
            "toolRounds": [
                {"llmRound": 0, "roundNum": 1, "toolName": "run_command", "status": "error"}
            ]
        });
        let msg = json!({"role": "assistant", "content": "Let me retry."});
        assert_eq!(
            should_nudge_intent_stall(&task, &msg, "Let me retry.", false),
            (true, "intent_stall")
        );
        assert_eq!(
            should_nudge_intent_stall(&task, &msg, "Done [END_TURN: done]", false),
            (false, "awaiting_human")
        );
    }
}
