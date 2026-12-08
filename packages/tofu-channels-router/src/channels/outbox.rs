//! Pure-Rust channel outbox state machine, chunking, part reconciliation, and policy admission.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Map, Value};

use crate::channels::attachments::{degraded_note, identities, limits_text, size_below_bytes};
use crate::channels::codec::DEFINITE_SEND_FAILURES;
use crate::channels::contracts::{adapter_attachment_ack, channels_contract};
use crate::channels::model::{
    channel_trait_bool, channel_trait_str, disclosure_label, outbox_authorities, parse_event_id,
    ThreadKey,
};
use crate::channels::policy::{effective_reply_policy, is_command_chat, owner_uid};
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty};

pub const DEFERRED_SEND_CODES: &[&str] = &["not_connected", "rate_limited"];
pub const ROBOT_ECHO: &str = "-";
pub const TEXT_INDEX: i64 = -1;
const NOT_SENT: &str = "not_sent";
const NOT_DELIVERED: &str = "not_delivered";
const AWAITING: &str = "awaiting_confirmation";
const HISTORY_FAILED: &str = "history_failed";
const NEEDS_OWNER: &str = "needs_owner_confirmation";
const UNCONFIRMED: &[&str] = &[NEEDS_OWNER, HISTORY_FAILED];

fn part_marker_template() -> &'static str {
    channels_contract()["x-dxAttachments"]["partMarker"]
        .as_str()
        .unwrap_or("{item}/{part}")
}

fn part_separator() -> &'static str {
    let tmpl = part_marker_template();
    tmpl.split_once("{item}")
        .and_then(|(_, rest)| rest.split_once("{part}"))
        .map(|(sep, _)| sep)
        .unwrap_or("/")
}

pub fn part_marker(item_id: &str, index: i64) -> String {
    part_marker_template()
        .replace("{item}", item_id)
        .replace("{part}", &index.to_string())
}

pub fn split_marker(marker: &str) -> (String, Option<i64>) {
    let sep = part_separator();
    if let Some((item_id, part)) = marker.split_once(sep) {
        if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(idx) = part.parse::<i64>() {
                return (item_id.to_string(), Some(idx));
            }
        }
        return (item_id.to_string(), None);
    }
    (marker.to_string(), None)
}

pub fn chunk_marker(item_id: &str, index: usize) -> String {
    format!("{item_id}/t{index}")
}

/// UTF-8 byte-bounded line-aware chunk end offsets (in Unicode scalar char indices, matching Python `str` slicing!).
pub fn chunk_ends(text: &str, limit: usize) -> Result<Vec<usize>, RpcError> {
    let mut ends: Vec<usize> = Vec::new();
    let mut end: usize = 0;
    let mut size: usize = 0;

    // Match Python `str.splitlines(keepends=True)`: splits on `\n`, `\r\n`, `\r`, `\v`, `\f`, `\x1c`, `\x1d`, `\x1e`, `\x85`, `\u2028`, `\u2029`.
    let lines = splitlines_keepends(text);
    for mut line in lines {
        let mut width = line.len();
        if size > 0 && size + width > limit {
            ends.push(end);
            size = 0;
        }
        while width > limit {
            // Find largest prefix of `line` with UTF-8 byte length <= limit.
            let mut byte_cut = 0usize;
            let mut char_cut = 0usize;
            for ch in line.chars() {
                let clen = ch.len_utf8();
                if byte_cut + clen > limit {
                    break;
                }
                byte_cut += clen;
                char_cut += 1;
            }
            if char_cut == 0 {
                return Err(RpcError::value(format!(
                    "a text limit of {limit} bytes cannot hold one character"
                )));
            }
            end += char_cut;
            ends.push(end);
            line = &line[byte_cut..];
            width = line.len();
        }
        end += line.chars().count();
        size += width;
    }
    if size > 0 || ends.is_empty() {
        ends.push(end);
    }
    Ok(ends)
}

fn splitlines_keepends(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        let is_break = matches!(
            ch,
            '\n' | '\r'
                | '\u{000b}'
                | '\u{000c}'
                | '\u{001c}'
                | '\u{001d}'
                | '\u{001e}'
                | '\u{0085}'
                | '\u{2028}'
                | '\u{2029}'
        );
        if is_break {
            let mut end = idx + ch.len_utf8();
            if ch == '\r' {
                if let Some(&(_, '\n')) = chars.peek() {
                    chars.next();
                    end += 1;
                }
            }
            out.push(&text[start..end]);
            start = end;
        }
    }
    if start < text.len() {
        out.push(&text[start..]);
    }
    out
}

pub fn chunk_text_slice(text: &str, chunks: &[Value], index: usize) -> String {
    let start_char = if index == 0 {
        0usize
    } else {
        chunks
            .get(index - 1)
            .and_then(|c| c.get("end"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as usize
    };
    let end_char = chunks
        .get(index)
        .and_then(|c| c.get("end"))
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    text.chars()
        .skip(start_char)
        .take(end_char.saturating_sub(start_char))
        .collect()
}

pub fn require_bridge_check(state: &str, channel: &str) -> Result<String, RpcError> {
    if state == "running" {
        return Ok("running".to_string());
    }
    let label = channel_trait_str(channel, "label");
    if state == "not_hosted" {
        return Err(RpcError::channel(
            "channel_bridge_not_hosted",
            format!(
                "{label} has no running message bridge, so this message was not queued and nothing was sent. Ask the owner to reconnect {label} in 设置 → 消息平台 → {label}, then send again."
            ),
        ));
    }
    Err(RpcError::channel(
        "channel_bridge_unverified",
        format!(
            "This process cannot verify a live {label} bridge, so this message was not queued. Read the channel status, or ask the owner to reconnect {label} in 设置 → 消息平台 → {label}."
        ),
    ))
}

#[allow(clippy::too_many_arguments)]
pub fn admission_decide(
    key: &ThreadKey,
    thread_record: Option<&Value>,
    account: Option<&Value>,
    authority: &str,
    review: &[String],
    reply_to: Option<&str>,
    needs_approval: bool,
) -> Result<(String, String), RpcError> {
    let key_str = key.as_str_repr();
    if is_command_chat(&key_str, account) {
        return Ok(("queued".to_string(), "command_chat".to_string()));
    }
    let policy = effective_reply_policy(thread_record);
    if policy == "never" {
        return Err(RpcError::channel(
            "reply_policy_never",
            format!("Thread {key_str} has reply policy never; nothing was recorded"),
        ));
    }
    if authority == "third_party" {
        let mut review_threads: HashSet<String> = HashSet::new();
        for ev_id in review {
            let (tk, _) = parse_event_id(ev_id)?;
            review_threads.insert(tk.as_str_repr());
        }
        if !review_threads.contains(&key_str) {
            return Err(RpcError::channel(
                "outside_review",
                format!(
                    "Thread {key_str} is not under review; while reviewing other people's messages you may write only to the threads under review and the command chat. Nothing was recorded"
                ),
            ));
        }
        if policy == "notify" {
            return Err(RpcError::channel(
                "reply_policy_notify",
                format!(
                    "Thread {key_str} is notify-only: tell the owner in the command chat instead; nothing was recorded"
                ),
            ));
        }
        let reply_in_review = reply_to
            .map(|r| review.iter().any(|ev| ev == r))
            .unwrap_or(false);
        if policy == "auto" && !needs_approval && reply_in_review {
            return Ok(("queued".to_string(), "auto_reply".to_string()));
        }
        return Ok(("draft".to_string(), String::new()));
    }
    if authority == "owner" && policy == "auto" && !needs_approval {
        return Ok(("queued".to_string(), "owner_request".to_string()));
    }
    Ok(("draft".to_string(), String::new()))
}

pub fn attachment_binding(account: Option<&Value>) -> Value {
    let acc = account.and_then(Value::as_object);
    let app_id = acc
        .and_then(|a| a.get("appId"))
        .cloned()
        .unwrap_or(Value::Null);
    let uid = acc
        .and_then(|a| a.get("identity"))
        .and_then(|i| i.get("uid"))
        .cloned()
        .unwrap_or(Value::Null);
    let cred_name = acc
        .and_then(|a| a.get("credential"))
        .and_then(|c| c.get("name"))
        .cloned()
        .unwrap_or(Value::Null);
    let api_base = acc
        .and_then(|a| a.get("apiBaseUrl"))
        .cloned()
        .unwrap_or(Value::Null);
    json!([app_id, uid, cred_name, api_base])
}

pub fn attachment_binding_matches(account: Option<&Value>, item_record: &Value) -> bool {
    let binding = attachment_binding(account);
    let Some(arr) = binding.as_array() else {
        return false;
    };
    let first3_truthy = arr.iter().take(3).all(is_py_truthy);
    first3_truthy && item_record.get("attachmentBinding") == Some(&binding)
}

fn is_py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn item_parts(record: &Map<String, Value>) -> Vec<Value> {
    let mut parts = Vec::new();
    let text_part = record
        .get("textPart")
        .filter(|v| v.is_object() && is_py_truthy(v))
        .cloned()
        .unwrap_or_else(|| json!({ "state": "pending" }));
    parts.push(text_part);
    if let Some(atts) = record.get("attachments").and_then(Value::as_array) {
        parts.extend(atts.iter().cloned());
    }
    parts
}

fn part_unsent(part: &Value) -> bool {
    let state = part.get("state").and_then(Value::as_str).unwrap_or("");
    let acked = part.get("acked").map(is_py_truthy).unwrap_or(false);
    state == "pending" && !acked
}

pub fn item_blocks(record: &Map<String, Value>) -> bool {
    let state = record.get("state").and_then(Value::as_str).unwrap_or("");
    let error = record.get("error").and_then(Value::as_str).unwrap_or("");
    if state == "unknown" && error == "delivery_unconfirmed" {
        return false;
    }
    let has_atts = record
        .get("attachments")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if !has_atts {
        return true;
    }
    item_parts(record).iter().any(part_unsent)
}

pub fn item_outcome(
    record: &Map<String, Value>,
) -> Result<(String, Option<String>, Option<Value>), RpcError> {
    let parts = item_parts(record);
    let unsent: Vec<&Value> = parts.iter().filter(|p| part_unsent(p)).collect();
    if let Some(first_unsent) = unsent.first() {
        let thread = record.get("thread").and_then(Value::as_str).unwrap_or("");
        let tk = ThreadKey::parse(thread)?;
        if tk.channel == "wechat" {
            return Ok((
                "unknown".to_string(),
                Some("delivery_unconfirmed".to_string()),
                Some((*first_unsent).clone()),
            ));
        }
        let err = py_str_or_empty(first_unsent.get("error"));
        return Ok((
            "unknown".to_string(),
            Some(if err.is_empty() {
                "unknown".to_string()
            } else {
                err
            }),
            Some((*first_unsent).clone()),
        ));
    }
    let pending: Vec<&Value> = parts
        .iter()
        .filter(|p| p.get("state").and_then(Value::as_str) == Some("pending"))
        .collect();
    if !pending.is_empty() {
        let waiting: HashSet<Option<&str>> = pending
            .iter()
            .map(|p| p.get("error").and_then(Value::as_str))
            .collect();
        let reason = UNCONFIRMED
            .iter()
            .copied()
            .find(|r| waiting.contains(&Some(*r)))
            .unwrap_or(AWAITING);
        let chosen = pending
            .iter()
            .find(|p| p.get("error").and_then(Value::as_str) == Some(reason))
            .copied()
            .or_else(|| pending.first().copied())
            .cloned();
        return Ok(("unknown".to_string(), Some(reason.to_string()), chosen));
    }
    let text = &parts[0];
    if text.get("state").and_then(Value::as_str) == Some("failed") {
        let err = py_str_or_empty(text.get("error"));
        return Ok((
            "failed".to_string(),
            Some(if err.is_empty() {
                "failed".to_string()
            } else {
                err
            }),
            Some(text.clone()),
        ));
    }
    if let Some(failed) = parts[1..]
        .iter()
        .find(|p| p.get("state").and_then(Value::as_str) == Some("failed"))
    {
        return Ok((
            "failed".to_string(),
            Some("attachment_failed".to_string()),
            Some(failed.clone()),
        ));
    }
    Ok(("sent".to_string(), None, None))
}

fn part_failure_reason(code: &str, is_wechat: bool) -> Option<String> {
    let base = match code {
        "invalid_input" => "大象拒绝了这次上传",
        "attachment_rejected" => "大象拒收了这条文件消息",
        "attachment_changed" => "排队后文件被改动了，未发送改动后的版本",
        "attachment_unavailable" => "发送时读不到这个文件",
        "preview_unavailable" => "预览副本做不出来了",
        NOT_DELIVERED => "大象接收了但聊天里没有出现",
        NOT_SENT => "它所属的文字没发出去，文件也没有发",
        _ => return None,
    };
    Some(if is_wechat {
        base.replace("大象", "微信")
    } else {
        base.to_string()
    })
}

pub fn attachment_failure_text(record: &Map<String, Value>, thread_title: &str) -> String {
    let thread = record.get("thread").and_then(Value::as_str).unwrap_or("");
    let display = if thread_title.is_empty() {
        thread
    } else {
        thread_title
    };
    let is_wechat = thread.starts_with("wechat:");
    let mut lines = vec![format!(
        "[附件未送达] 发往「{display}」的消息里，以下文件没有发出："
    )];
    if let Some(atts) = record.get("attachments").and_then(Value::as_array) {
        for att in atts {
            if att.get("state").and_then(Value::as_str) == Some("failed") {
                let code_raw = py_str_or_empty(att.get("error"));
                let code = if code_raw.is_empty() {
                    "failed"
                } else {
                    code_raw.as_str()
                };
                let name = att.get("name").and_then(Value::as_str).unwrap_or("");
                if let Some(reason) = part_failure_reason(code, is_wechat) {
                    lines.push(format!("- {name}：{reason}（{code}）"));
                } else {
                    lines.push(format!("- {name}：{code}"));
                }
            }
        }
    }
    lines
        .push("可以让 Tofu 重新发送这些文件；发件箱里也能看到这条消息的每个附件状态。".to_string());
    lines.join("\n")
}

fn error_detail_str(result: &Value) -> Option<String> {
    let detail = py_str_or_empty(result.get("error").and_then(|e| e.get("message")));
    if detail.is_empty() {
        None
    } else {
        Some(detail)
    }
}

fn copy_error_detail(record: &mut Map<String, Value>, part: Option<&Value>) {
    record.remove("errorDetail");
    if let Some(detail) = part
        .and_then(|p| p.get("errorDetail"))
        .filter(|v| is_py_truthy(v))
    {
        record.insert("errorDetail".into(), detail.clone());
    }
}

pub fn deferral_of(result: &Value) -> Option<(String, Option<i64>)> {
    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        return None;
    }
    let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
    if !DEFERRED_SEND_CODES.contains(&code.as_str()) {
        return None;
    }
    let retry = result.get("retryAfterMs").and_then(|v| {
        if v.is_boolean() {
            None
        } else {
            v.as_i64().filter(|&n| n > 0)
        }
    });
    Some((code, retry))
}

fn merge_translated_text(item_text: &str, authored: &str, translated: Option<&str>) -> String {
    let Some(trans) = translated.filter(|t| !t.is_empty()) else {
        return item_text.to_string();
    };
    if let Some(prefix) = item_text.strip_suffix(authored) {
        let ptrim = prefix.trim();
        let labelled = !ptrim.is_empty() && trans.starts_with(ptrim);
        if labelled {
            trans.to_string()
        } else {
            format!("{prefix}{trans}")
        }
    } else {
        item_text.to_string()
    }
}

pub fn resolve_sent_message(
    record: &Map<String, Value>,
    marker: &str,
    message_id: &str,
    thread: &str,
) -> Option<Value> {
    if record.get("thread").and_then(Value::as_str) != Some(thread) {
        return None;
    }
    let attempt = py_int_or_zero(record.get("attemptAtMs"));
    let updated = py_int_or_zero(record.get("updatedAtMs"));
    let sent_at: Value = if attempt != 0 {
        json!(attempt)
    } else if updated != 0 {
        json!(updated)
    } else {
        Value::Null
    };
    let sep = part_separator();
    let part = marker.split_once(sep).map(|(_, p)| p).unwrap_or("");
    if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
        let idx = part.parse::<usize>().ok()?;
        let atts = record.get("attachments").and_then(Value::as_array)?;
        let att = atts.get(idx)?;
        let kind_raw = py_str_or_empty(att.get("kind"));
        let kind = if kind_raw.is_empty() {
            "file".to_string()
        } else {
            kind_raw
        };
        let name = py_str_or_empty(att.get("name"));
        return Some(json!({
            "text": "",
            "attachments": [[kind, name]],
            "sent_at_ms": sent_at,
        }));
    }
    if let Some(rest) = part.strip_prefix('t') {
        if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
            let idx = rest.parse::<usize>().ok()?;
            let chunks = record.get("textChunks").and_then(Value::as_array)?;
            if idx >= chunks.len() {
                return None;
            }
            let text = record.get("text").and_then(Value::as_str).unwrap_or("");
            return Some(json!({
                "text": chunk_text_slice(text, chunks, idx),
                "attachments": [],
                "sent_at_ms": sent_at,
            }));
        }
    }
    let posted: Vec<String> = record
        .get("robotPosted")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let texts: Vec<String> = record
        .get("robotTexts")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    if let Some(pos) = posted.iter().position(|p| p == message_id) {
        if pos < texts.len() {
            return Some(json!({
                "text": texts[pos],
                "attachments": [],
                "sent_at_ms": sent_at,
            }));
        }
    }
    Some(json!({
        "text": record.get("text").and_then(Value::as_str).unwrap_or(""),
        "attachments": [],
        "sent_at_ms": sent_at,
    }))
}

#[allow(clippy::too_many_lines)]
pub fn dispatch(op: &str, payload: &Value) -> Result<Value, RpcError> {
    match op {
        "channels.outbox.require_bridge" => {
            let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
            let channel = payload.get("channel").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "state": require_bridge_check(state, channel)? }))
        }
        "channels.outbox.part_marker" => {
            let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
            let index = py_int_or_zero(payload.get("index"));
            Ok(json!({ "marker": part_marker(item_id, index) }))
        }
        "channels.outbox.split_marker" => {
            let marker = py_str_or_empty(payload.get("marker"));
            let (id, idx) = split_marker(&marker);
            Ok(json!({ "item_id": id, "index": idx }))
        }
        "channels.outbox.chunk_ends" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let limit = payload
                .get("limit")
                .and_then(Value::as_u64)
                .ok_or_else(|| RpcError::value("limit must be a non-negative integer"))?
                as usize;
            Ok(json!({ "ends": chunk_ends(text, limit)? }))
        }
        "channels.outbox.chunk_text" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let chunks = payload
                .get("chunks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
            Ok(json!({ "text": chunk_text_slice(text, chunks, index) }))
        }
        "channels.outbox.attachment_binding" => {
            Ok(json!({ "binding": attachment_binding(payload.get("account")) }))
        }
        "channels.outbox.attachment_binding_matches" => {
            let record = payload
                .get("record")
                .ok_or_else(|| RpcError::value("record required"))?;
            Ok(json!({ "matches": attachment_binding_matches(payload.get("account"), record) }))
        }
        "channels.outbox.attachment_failure_text" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            let title = payload
                .get("thread_title")
                .and_then(Value::as_str)
                .unwrap_or("");
            Ok(json!({ "text": attachment_failure_text(record, title) }))
        }
        "channels.outbox.blocks" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            Ok(json!({ "blocks": item_blocks(record) }))
        }
        "channels.outbox.outcome" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            let (state, error, part) = item_outcome(record)?;
            Ok(json!({ "state": state, "error": error, "part": part }))
        }
        "channels.outbox.deferral" => {
            let result = payload
                .get("result")
                .ok_or_else(|| RpcError::value("result required"))?;
            match deferral_of(result) {
                Some((code, retry)) => {
                    Ok(json!({ "deferred": true, "code": code, "retry_after_ms": retry }))
                }
                None => Ok(json!({ "deferred": false })),
            }
        }
        "channels.outbox.prepare_enqueue" => op_prepare_enqueue(payload),
        "channels.outbox.build_enqueue_record" => op_build_enqueue_record(payload),
        "channels.outbox.check_idempotency" => op_check_idempotency(payload),
        "channels.outbox.sent_message" => {
            let record = payload
                .get("record")
                .and_then(Value::as_object)
                .ok_or_else(|| RpcError::value("record required"))?;
            let marker = py_str_or_empty(payload.get("marker"));
            let message_id = payload
                .get("message_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let thread = payload.get("thread").and_then(Value::as_str).unwrap_or("");
            Ok(json!({ "result": resolve_sent_message(record, &marker, message_id, thread) }))
        }
        "channels.outbox.merge_translated_text" => {
            let item_text = payload
                .get("item_text")
                .and_then(Value::as_str)
                .unwrap_or("");
            let authored = payload
                .get("authored")
                .and_then(Value::as_str)
                .unwrap_or("");
            let translated = payload.get("translated").and_then(Value::as_str);
            Ok(json!({ "text": merge_translated_text(item_text, authored, translated) }))
        }
        "channels.outbox.transition_approve" => op_transition_approve(payload),
        "channels.outbox.transition_discard" => op_transition_discard(payload),
        "channels.outbox.transition_confirm_echo" => op_transition_confirm_echo(payload),
        "channels.outbox.transition_confirm_part" => op_transition_confirm_part(payload),
        "channels.outbox.transition_claim" => op_transition_claim(payload),
        "channels.outbox.transition_defer" => op_transition_defer(payload),
        "channels.outbox.transition_settle_send" => op_transition_settle_send(payload),
        "channels.outbox.reconcile_text" => op_reconcile_text(payload),
        "channels.outbox.transition_plan_chunks" => op_transition_plan_chunks(payload),
        "channels.outbox.transition_record_chunk" => op_transition_record_chunk(payload),
        "channels.outbox.transition_settle_chunks" => op_transition_settle_chunks(payload),
        "channels.outbox.reconcile_chunks" => op_reconcile_chunks(payload),
        "channels.outbox.transition_settle_parts" => op_transition_settle_parts(payload),
        "channels.outbox.transition_record_part" => op_transition_record_part(payload),
        "channels.outbox.transition_abandon" => op_transition_abandon(payload),
        "channels.outbox.apply_history" => op_apply_history(payload),
        "channels.outbox.transition_confirmation_read_failed" => {
            op_transition_confirmation_read_failed(payload)
        }
        "channels.outbox.transition_refuse_unsubmitted" => {
            op_transition_refuse_unsubmitted(payload)
        }
        "channels.outbox.wechat_reconcile_decision" => op_wechat_reconcile_decision(payload),
        "channels.outbox.prepare_first_plan" => op_prepare_first_plan(payload),
        "channels.outbox.prepare_retry_updates" => op_prepare_retry_updates(payload),
        "channels.outbox.acknowledged_wechat_part" => op_acknowledged_wechat_part(payload),
        "channels.outbox.transition_robot_texts" => op_transition_robot_texts(payload),
        "channels.outbox.transition_robot_posted" => op_transition_robot_posted(payload),
        "channels.outbox.robot_echo_match" => op_robot_echo_match(payload),
        "channels.outbox.delivery_text_check" => op_delivery_text_check(payload),
        "channels.outbox.transition_apply_delivery_text" => {
            op_transition_apply_delivery_text(payload)
        }
        "channels.outbox.unbound_file_check" => op_unbound_file_check(payload),
        "channels.outbox.transition_refuse_unbound_wechat" => {
            op_transition_refuse_unbound_wechat(payload)
        }
        "channels.outbox.transition_with_notes" => op_transition_with_notes(payload),
        "channels.outbox.transition_begin_part_submission" => {
            op_transition_begin_part_submission(payload)
        }
        "channels.outbox.transition_apply_prepare" => op_transition_apply_prepare(payload),
        "channels.outbox.plan_prepare_inputs" => op_plan_prepare_inputs(payload),
        "channels.outbox.pick_history_query" => op_pick_history_query(payload),
        "channels.outbox.transition_resume_wechat" => op_transition_resume_wechat(payload),
        "channels.outbox.transition_resume_parts" => op_transition_resume_parts(payload),
        "channels.outbox.plan_execute_pass" => op_plan_execute_pass(payload),
        "channels.outbox.announce_draft_plan" => op_announce_draft_plan(payload),
        "channels.outbox.announce_failure_plan" => op_announce_failure_plan(payload),
        "channels.outbox.settle_flags" => op_settle_flags(payload),
        "channels.outbox.part_send_action" => op_part_send_action(payload),
        _ => Err(RpcError::unknown_op(op)),
    }
}

fn op_prepare_enqueue(payload: &Value) -> Result<Value, RpcError> {
    let authority = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !outbox_authorities().contains(authority) {
        return Err(RpcError::value(format!(
            "unknown outbox authority '{authority}'"
        )));
    }
    let Some(thread_str) = payload.get("thread").and_then(Value::as_str) else {
        return Err(RpcError::channel(
            "invalid_thread",
            "Thread key must look like dx:gid:<digits> or github:<owner>/<repo>#<number>",
        ));
    };
    let key = ThreadKey::parse(thread_str)?;
    let Some(text) = payload.get("text").and_then(Value::as_str) else {
        return Err(RpcError::channel("invalid_text", "Text must be non-empty"));
    };
    if text.trim().is_empty() {
        return Err(RpcError::channel("invalid_text", "Text must be non-empty"));
    }
    let Some(idem) = payload.get("idempotency_key").and_then(Value::as_str) else {
        return Err(RpcError::channel(
            "invalid_idempotency_key",
            "An idempotency key of 1..200 characters is required",
        ));
    };
    let idem_len = idem.chars().count();
    if !(1..=200).contains(&idem_len) {
        return Err(RpcError::channel(
            "invalid_idempotency_key",
            "An idempotency key of 1..200 characters is required",
        ));
    }
    let account = payload.get("account");
    let acc_ok = account
        .and_then(Value::as_object)
        .map(|a| {
            a.get("enabled").map(is_py_truthy).unwrap_or(false)
                && a.get("identity").map(is_py_truthy).unwrap_or(false)
        })
        .unwrap_or(false);
    if !acc_ok {
        return Err(RpcError::channel(
            "account_unavailable",
            "The channel account is not enabled",
        ));
    }
    let has_attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if has_attachments && key.channel == "wechat" && key.kind != "uid" {
        return Err(RpcError::channel(
            "unsupported_target",
            "Personal 微信 supports file sends only in private chats",
        ));
    }
    let reply_to = payload
        .get("reply_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mut reply_external: Option<String> = None;
    if let Some(rt) = reply_to {
        if !channel_trait_bool(&key.channel, "quoteReply") {
            let label = channel_trait_str(&key.channel, "label");
            return Err(RpcError::channel(
                "reply_to_unsupported",
                format!("{label} threads have no quote replies; omit reply_to"),
            ));
        }
        let (reply_thread, reply_ext) = parse_event_id(rt)?;
        if reply_thread != key {
            return Err(RpcError::channel(
                "invalid_reply_to",
                "reply_to must be an event of the same thread",
            ));
        }
        reply_external = Some(reply_ext);
    }
    let command = is_command_chat(&key.as_str_repr(), account);
    let require_command_chat = payload
        .get("require_command_chat")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if require_command_chat && !command {
        return Err(RpcError::channel(
            "command_chat_changed",
            "The account no longer uses this thread as its command chat; nothing was recorded",
        ));
    }
    let review: Vec<String> = payload
        .get("review")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let needs_approval = payload
        .get("needs_approval")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let (state, decided_by) = admission_decide(
        &key,
        payload.get("thread_record"),
        account,
        authority,
        &review,
        reply_to,
        needs_approval,
    )?;
    Ok(json!({
        "thread": key.to_json(),
        "command": command,
        "state": state,
        "decided_by": decided_by,
        "reply_external": reply_external,
    }))
}

fn op_build_enqueue_record(payload: &Value) -> Result<Value, RpcError> {
    let item_id = payload.get("item_id").and_then(Value::as_str).unwrap_or("");
    let thread_str = payload.get("thread").and_then(Value::as_str).unwrap_or("");
    let key = ThreadKey::parse(thread_str)?;
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let idempotency_key = payload
        .get("idempotency_key")
        .and_then(Value::as_str)
        .unwrap_or("");
    let state = payload.get("state").and_then(Value::as_str).unwrap_or("");
    let decided_by = payload
        .get("decided_by")
        .and_then(Value::as_str)
        .unwrap_or("");
    let command = payload
        .get("command")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let origin = payload.get("origin").cloned().unwrap_or_else(|| json!({}));
    let created = py_int_or_zero(payload.get("created_at_ms"));
    let queue_seq = py_int_or_zero(payload.get("queue_seq"));
    let reply_to = payload
        .get("reply_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let reply_external = payload
        .get("reply_external")
        .cloned()
        .unwrap_or(Value::Null);
    let authority = payload
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or("owner");
    let attachments: Vec<Value> = payload
        .get("attachments")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut display_text = if command {
        text.to_string()
    } else {
        format!("{} {text}", disclosure_label())
    };

    let mut rec = Map::new();
    rec.insert("id".into(), json!(item_id));
    rec.insert("thread".into(), json!(key.as_str_repr()));
    rec.insert("idempotencyKey".into(), json!(idempotency_key));
    rec.insert("state".into(), json!(state));
    rec.insert("origin".into(), origin.clone());
    rec.insert("createdAtMs".into(), json!(created));
    rec.insert("updatedAtMs".into(), json!(created));
    rec.insert(
        "queuedAtMs".into(),
        json!(if state == "queued" { created } else { 0 }),
    );
    rec.insert("queueSeq".into(), json!(queue_seq));
    rec.insert(
        "replyTo".into(),
        reply_to.map(|s| json!(s)).unwrap_or(Value::Null),
    );
    rec.insert("externalId".into(), Value::Null);
    rec.insert("clientId".into(), Value::Null);
    rec.insert("error".into(), Value::Null);
    rec.insert("attemptAtMs".into(), json!(0));
    rec.insert("authoredText".into(), json!(text));
    rec.insert("replyToExternalId".into(), reply_external);
    rec.insert("authority".into(), json!(authority));

    if !decided_by.is_empty() {
        let turn_id = py_str_or_empty(origin.get("turnId"));
        rec.insert(
            "decision".into(),
            json!({
                "kind": "queued",
                "by": decided_by,
                "atMs": created,
                "turnId": turn_id,
            }),
        );
    }

    if !attachments.is_empty() {
        if channel_trait_bool(&key.channel, "attachments") {
            rec.insert("attachments".into(), Value::Array(attachments.clone()));
        } else {
            let platform = channel_trait_str(&key.channel, "label");
            let notes: Vec<String> = attachments
                .iter()
                .map(|r| degraded_note(r, &platform))
                .collect();
            display_text = format!("{}\n\n{}", display_text.trim_end(), notes.join("\n"));
            rec.insert(
                "degradedAttachments".into(),
                Value::Array(attachments.clone()),
            );
        }
    }
    rec.insert("text".into(), json!(display_text));

    let required_binding = payload.get("required_binding").filter(|v| !v.is_null());
    if key.channel == "wechat" && (!attachments.is_empty() || required_binding.is_some()) {
        let binding = match required_binding {
            Some(b) => b.clone(),
            None => attachment_binding(payload.get("account")),
        };
        rec.insert("attachmentBinding".into(), binding);
        rec.insert("trackPartSubmission".into(), json!(true));
        rec.entry("attachments".to_string())
            .or_insert_with(|| json!([]));
    }

    Ok(json!({ "record": Value::Object(rec) }))
}

fn op_check_idempotency(payload: &Value) -> Result<Value, RpcError> {
    let stored = payload
        .get("stored")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("stored required"))?;
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let reply_to = payload
        .get("reply_to")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let attachments = payload
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let stored_authored = stored.get("authoredText").and_then(Value::as_str);
    let stored_reply = stored
        .get("replyTo")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let requested = stored
        .get("attachments")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .or_else(|| {
            stored
                .get("degradedAttachments")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
        })
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    if stored_authored != Some(text)
        || stored_reply != reply_to
        || identities(requested) != identities(attachments)
    {
        return Err(RpcError::channel(
            "idempotency_conflict",
            "This idempotency_key was already used with different content",
        ));
    }
    Ok(json!({ "ok": true }))
}

fn op_transition_approve(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "draft" {
        if matches!(state, "queued" | "sending" | "unknown" | "sent") {
            return Ok(json!({ "changed": false }));
        }
        return Err(RpcError::channel(
            "invalid_state",
            format!("Only drafts can be approved (state {state})"),
        ));
    }
    let now = py_int_or_zero(payload.get("now_ms"));
    let queue_seq = py_int_or_zero(payload.get("queue_seq"));
    let by = payload
        .get("by")
        .and_then(Value::as_str)
        .unwrap_or("owner_settings");
    let turn_id = py_str_or_empty(payload.get("turn_id"));
    rec.insert("state".into(), json!("queued"));
    rec.insert("queuedAtMs".into(), json!(now));
    rec.insert("error".into(), Value::Null);
    rec.insert("queueSeq".into(), json!(queue_seq));
    rec.insert(
        "decision".into(),
        json!({
            "kind": "approved",
            "by": by,
            "atMs": now,
            "turnId": turn_id,
        }),
    );
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_discard(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if state == "discarded" {
        return Ok(json!({ "changed": false }));
    }
    if !matches!(state, "draft" | "queued" | "failed") {
        return Err(RpcError::channel(
            "invalid_state",
            format!("Item in state {state} may already be sent; it cannot be discarded"),
        ));
    }
    let now = py_int_or_zero(payload.get("now_ms"));
    let by = payload
        .get("by")
        .and_then(Value::as_str)
        .unwrap_or("owner_settings");
    let turn_id = py_str_or_empty(payload.get("turn_id"));
    rec.insert("state".into(), json!("discarded"));
    rec.insert(
        "decision".into(),
        json!({
            "kind": "discarded",
            "by": by,
            "atMs": now,
            "turnId": turn_id,
        }),
    );
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_confirm_echo(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    let ext = payload
        .get("external_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cid = payload
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    rec.insert("state".into(), json!("sent"));
    rec.insert("externalId".into(), json!(ext));
    rec.insert("error".into(), Value::Null);
    let existing_cid = py_str_or_empty(rec.get("clientId"));
    if existing_cid.is_empty() {
        rec.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_confirm_part(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    let index = payload.get("index").and_then(Value::as_u64);
    let ext = payload
        .get("external_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let cid = payload
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut part = match index {
        None => rec
            .get("textPart")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("state".into(), json!("pending"));
                m
            }),
        Some(idx) => {
            let Some(atts) = rec.get("attachments").and_then(Value::as_array) else {
                return Ok(json!({ "changed": false }));
            };
            let Some(p) = atts.get(idx as usize).and_then(Value::as_object) else {
                return Ok(json!({ "changed": false }));
            };
            p.clone()
        }
    };
    if part.get("state").and_then(Value::as_str) != Some("pending") {
        return Ok(json!({ "changed": false }));
    }
    part.insert("state".into(), json!("sent"));
    if !ext.is_empty() {
        part.insert("externalId".into(), json!(ext));
    } else if !part.contains_key("externalId") {
        part.insert("externalId".into(), Value::Null);
    }
    let existing_part_cid = py_str_or_empty(part.get("clientId"));
    if existing_part_cid.is_empty() {
        part.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
    }
    part.insert("error".into(), Value::Null);

    match index {
        None => {
            rec.insert("textPart".into(), Value::Object(part));
            let existing_ext = py_str_or_empty(rec.get("externalId"));
            if existing_ext.is_empty() {
                rec.insert(
                    "externalId".into(),
                    if ext.is_empty() {
                        Value::Null
                    } else {
                        json!(ext)
                    },
                );
            }
        }
        Some(idx) => {
            if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
                atts[idx as usize] = Value::Object(part);
            }
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_claim(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("queued") {
        return Ok(json!({ "changed": false }));
    }
    let now = py_int_or_zero(payload.get("now_ms"));
    rec.insert("state".into(), json!("sending"));
    rec.insert("attemptAtMs".into(), json!(now));
    rec.remove("notBeforeMs");
    rec.remove("errorDetail");
    if let Some(claim) = payload.get("claim").and_then(Value::as_str) {
        if !claim.is_empty() {
            rec.insert("partClaim".into(), json!(claim));
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_defer(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let code = payload.get("code").and_then(Value::as_str).unwrap_or("");
    let now = py_int_or_zero(payload.get("now_ms"));
    rec.insert("state".into(), json!("queued"));
    rec.insert("error".into(), json!(code));
    rec.remove("errorDetail");
    if let Some(retry) = payload.get("retry_after_ms").and_then(Value::as_i64) {
        if retry > 0 {
            rec.insert("notBeforeMs".into(), json!(now + retry));
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_settle_send(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let result = payload
        .get("result")
        .ok_or_else(|| RpcError::value("result required"))?;
    let res_cid = py_str_or_empty(result.get("clientId"));
    if !res_cid.is_empty() {
        rec.insert("clientId".into(), json!(res_cid));
    }
    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        rec.insert("state".into(), json!("sent"));
        rec.insert("error".into(), Value::Null);
        let ext = py_str_or_empty(result.get("externalId"));
        rec.insert(
            "externalId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        rec.remove("errorDetail");
    } else {
        let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
        if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
            rec.insert("state".into(), json!("failed"));
            rec.insert("error".into(), json!(code));
        } else {
            rec.insert("state".into(), json!("unknown"));
            rec.insert(
                "error".into(),
                json!(if code.is_empty() { "unknown" } else { &code }),
            );
        }
        rec.remove("errorDetail");
        if let Some(detail) = error_detail_str(result) {
            rec.insert("errorDetail".into(), json!(detail));
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_reconcile_text(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false, "robot_echoes": [] }));
    }
    let item_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let item_cid = py_str_or_empty(rec.get("clientId"));
    let owner = payload
        .get("owner_uid")
        .and_then(Value::as_str)
        .unwrap_or("");
    let now = py_int_or_zero(payload.get("now_ms"));
    let history = payload
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut found: Option<&Value> = None;
    for ev in history {
        let ev_marker = py_str_or_empty(ev.get("outbox_marker"));
        let ev_cid = py_str_or_empty(ev.get("client_id"));
        if ev_marker == item_id || (!item_cid.is_empty() && ev_cid == item_cid) {
            found = Some(ev);
            break;
        }
    }

    let robot_texts: Vec<String> = rec
        .get("robotTexts")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let mut shown: Vec<String> = Vec::new();
    let mut robot_echoes: Vec<String> = Vec::new();
    if found.is_none() && !robot_texts.is_empty() {
        let mut posted: HashMap<String, &Value> = HashMap::new();
        for ev in history {
            let sender = py_str_or_empty(ev.get("sender_id"));
            if sender != owner {
                let txt = py_str_or_empty(ev.get("text"));
                posted.insert(txt, ev);
            }
        }
        if robot_texts.iter().all(|t| posted.contains_key(t)) {
            if let Some(last) = robot_texts.last().and_then(|t| posted.get(t)) {
                found = Some(*last);
            }
            for t in &robot_texts {
                if let Some(ev) = posted.get(t) {
                    robot_echoes.push(py_str_or_empty(ev.get("external_id")));
                }
            }
        } else {
            for t in &robot_texts {
                match posted.get(t) {
                    Some(ev) => shown.push(py_str_or_empty(ev.get("external_id"))),
                    None => break,
                }
            }
        }
    }

    if let Some(ev) = found {
        rec.insert("state".into(), json!("sent"));
        rec.insert(
            "externalId".into(),
            json!(py_str_or_empty(ev.get("external_id"))),
        );
        rec.insert("error".into(), Value::Null);
        let ev_cid = py_str_or_empty(ev.get("client_id"));
        if item_cid.is_empty() {
            rec.insert(
                "clientId".into(),
                if ev_cid.is_empty() {
                    Value::Null
                } else {
                    json!(ev_cid)
                },
            );
        }
    } else {
        rec.insert("state".into(), json!("queued"));
        if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
            rec.insert("queuedAtMs".into(), json!(now));
        }
        let prev_len = rec
            .get("robotPosted")
            .and_then(Value::as_array)
            .map(Vec::len)
            .unwrap_or(0);
        if shown.len() > prev_len {
            rec.insert("robotPosted".into(), json!(shown));
        }
    }
    Ok(json!({
        "changed": true,
        "record": Value::Object(rec),
        "robot_echoes": robot_echoes,
    }))
}

fn op_transition_plan_chunks(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") || rec.contains_key("textChunks")
    {
        return Ok(json!({ "changed": false }));
    }
    let text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let limit = payload
        .get("limit")
        .and_then(Value::as_u64)
        .ok_or_else(|| RpcError::value("limit required"))? as usize;
    let ends = chunk_ends(text, limit)?;
    let chunks: Vec<Value> = ends
        .into_iter()
        .map(|end| json!({ "end": end, "state": "pending" }))
        .collect();
    rec.insert("textChunks".into(), Value::Array(chunks));
    rec.insert("deliveryTextReady".into(), json!(true));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_record_chunk(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let index = payload.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
    let result = payload
        .get("result")
        .ok_or_else(|| RpcError::value("result required"))?;
    let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
    let ext = py_str_or_empty(result.get("externalId"));
    let cid = py_str_or_empty(result.get("clientId"));

    let Some(chunks) = rec.get_mut("textChunks").and_then(Value::as_array_mut) else {
        return Ok(json!({ "changed": false }));
    };
    let Some(chunk) = chunks.get_mut(index).and_then(Value::as_object_mut) else {
        return Ok(json!({ "changed": false }));
    };
    if chunk.get("state").and_then(Value::as_str) != Some("pending") {
        return Ok(json!({ "changed": false }));
    }

    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        chunk.insert("state".into(), json!("sent"));
        chunk.insert(
            "externalId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        chunk.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
        chunk.insert("error".into(), Value::Null);
        chunk.remove("errorDetail");
    } else if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
        chunk.insert("state".into(), json!("failed"));
        chunk.insert("error".into(), json!(code));
        if let Some(detail) = error_detail_str(result) {
            chunk.insert("errorDetail".into(), json!(detail));
        }
    } else if DEFERRED_SEND_CODES.contains(&code.as_str()) {
        chunk.insert("error".into(), json!(code));
    } else {
        if !cid.is_empty() {
            chunk.insert("clientId".into(), json!(cid));
        } else if !chunk.contains_key("clientId") {
            chunk.insert("clientId".into(), Value::Null);
        }
        chunk.insert(
            "error".into(),
            json!(if code.is_empty() { "unknown" } else { &code }),
        );
        if let Some(detail) = error_detail_str(result) {
            chunk.insert("errorDetail".into(), json!(detail));
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn mark_chunks_sent(rec: &mut Map<String, Value>) {
    let (first_ext, first_cid) = rec
        .get("textChunks")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .map(|f| {
            (
                py_str_or_empty(f.get("externalId")),
                py_str_or_empty(f.get("clientId")),
            )
        })
        .unwrap_or_default();
    rec.insert("state".into(), json!("sent"));
    rec.insert("error".into(), Value::Null);
    rec.insert(
        "externalId".into(),
        if first_ext.is_empty() {
            Value::Null
        } else {
            json!(first_ext)
        },
    );
    if !first_cid.is_empty() {
        rec.insert("clientId".into(), json!(first_cid));
    }
}

fn op_transition_settle_chunks(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let chunks = rec
        .get("textChunks")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let refused = chunks
        .iter()
        .find(|c| c.get("state").and_then(Value::as_str) == Some("failed"));
    let pending = chunks
        .iter()
        .find(|c| c.get("state").and_then(Value::as_str) == Some("pending"));
    if let Some(r) = refused {
        rec.insert("state".into(), json!("failed"));
        rec.insert(
            "error".into(),
            r.get("error").cloned().unwrap_or(Value::Null),
        );
        copy_error_detail(&mut rec, Some(r));
    } else if let Some(p) = pending {
        let err = py_str_or_empty(p.get("error"));
        rec.insert("state".into(), json!("unknown"));
        rec.insert(
            "error".into(),
            json!(if err.is_empty() { "unknown" } else { &err }),
        );
        copy_error_detail(&mut rec, Some(p));
    } else {
        mark_chunks_sent(&mut rec);
        rec.remove("errorDetail");
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_reconcile_chunks(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false, "found_echoes": [] }));
    }
    let item_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let now = py_int_or_zero(payload.get("now_ms"));
    let history = payload
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let mut found_echoes: Vec<Value> = Vec::new();
    let mut all_sent = true;
    if let Some(chunks) = rec.get_mut("textChunks").and_then(Value::as_array_mut) {
        for (index, chunk) in chunks.iter_mut().enumerate() {
            if let Some(cobj) = chunk.as_object_mut() {
                if cobj.get("state").and_then(Value::as_str) == Some("pending") {
                    let marker = chunk_marker(&item_id, index);
                    let chunk_cid = py_str_or_empty(cobj.get("clientId"));
                    if let Some(ev) = history.iter().find(|e| {
                        py_str_or_empty(e.get("outbox_marker")) == marker
                            || (!chunk_cid.is_empty()
                                && py_str_or_empty(e.get("client_id")) == chunk_cid)
                    }) {
                        let ev_ext = py_str_or_empty(ev.get("external_id"));
                        let ev_cid = py_str_or_empty(ev.get("client_id"));
                        cobj.insert("state".into(), json!("sent"));
                        cobj.insert("externalId".into(), json!(ev_ext));
                        cobj.insert("error".into(), Value::Null);
                        if chunk_cid.is_empty() {
                            cobj.insert(
                                "clientId".into(),
                                if ev_cid.is_empty() {
                                    Value::Null
                                } else {
                                    json!(ev_cid)
                                },
                            );
                        }
                        found_echoes.push(json!({
                            "marker": marker,
                            "external_id": ev_ext,
                            "client_id": if ev_cid.is_empty() { Value::Null } else { json!(ev_cid) },
                        }));
                    }
                }
                if cobj.get("state").and_then(Value::as_str) != Some("sent") {
                    all_sent = false;
                }
            }
        }
    }
    if all_sent {
        mark_chunks_sent(&mut rec);
    } else {
        rec.insert("state".into(), json!("queued"));
        if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
            rec.insert("queuedAtMs".into(), json!(now));
        }
    }
    Ok(json!({
        "changed": true,
        "record": Value::Object(rec),
        "found_echoes": found_echoes,
    }))
}

fn op_transition_settle_parts(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let cur_state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let claim = payload.get("claim").and_then(Value::as_str);
    if !matches!(cur_state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    if let Some(c) = claim {
        if rec.get("partClaim").and_then(Value::as_str) != Some(c) {
            return Ok(json!({ "changed": false }));
        }
    }
    let (state, error, part) = item_outcome(&rec)?;
    let cur_error = rec
        .get("error")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    if state == cur_state && error == cur_error {
        return Ok(json!({ "changed": false }));
    }
    rec.insert("state".into(), json!(state));
    rec.insert(
        "error".into(),
        error.map(|e| json!(e)).unwrap_or(Value::Null),
    );
    copy_error_detail(&mut rec, part.as_ref());
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_record_part(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let claim = payload.get("claim").and_then(Value::as_str);
    let rec_claim = rec.get("partClaim").and_then(Value::as_str);
    if rec.get("state").and_then(Value::as_str) != Some("sending") || rec_claim != claim {
        return Ok(json!({ "changed": false }));
    }
    let index = py_int_or_zero(payload.get("index"));
    let result = payload
        .get("result")
        .ok_or_else(|| RpcError::value("result required"))?;
    let now = py_int_or_zero(payload.get("now_ms"));
    let code = py_str_or_empty(result.get("error").and_then(|e| e.get("code")));
    let ext = py_str_or_empty(result.get("externalId"));
    let cid = py_str_or_empty(result.get("clientId"));

    let mut part = if index == TEXT_INDEX {
        rec.get("textPart")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("state".into(), json!("pending"));
                m
            })
    } else {
        let Some(atts) = rec.get("attachments").and_then(Value::as_array) else {
            return Ok(json!({ "changed": false }));
        };
        let Some(p) = atts.get(index as usize).and_then(Value::as_object) else {
            return Ok(json!({ "changed": false }));
        };
        p.clone()
    };

    if part.get("state").and_then(Value::as_str) != Some("pending")
        || part.get("acked").map(is_py_truthy).unwrap_or(false)
    {
        return Ok(json!({ "changed": false }));
    }

    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let tk = ThreadKey::parse(thread)?;

    if result.get("ok").map(is_py_truthy).unwrap_or(false) {
        let part_kind = part.get("kind").and_then(Value::as_str).unwrap_or("");
        let ack = adapter_attachment_ack(&tk.channel, part_kind);
        part.insert(
            "externalId".into(),
            if ext.is_empty() {
                Value::Null
            } else {
                json!(ext)
            },
        );
        part.insert(
            "clientId".into(),
            if cid.is_empty() {
                Value::Null
            } else {
                json!(cid)
            },
        );
        part.insert("error".into(), Value::Null);
        if index == TEXT_INDEX || ack {
            part.insert("state".into(), json!("sent"));
        } else {
            part.insert("acked".into(), json!(true));
        }
        part.remove("errorDetail");
        if ack && index != TEXT_INDEX {
            part.insert("confirmation".into(), json!("provider_ack"));
        }
    } else if DEFINITE_SEND_FAILURES.contains(&code.as_str()) {
        part.insert("state".into(), json!("failed"));
        part.insert("error".into(), json!(code));
        if let Some(detail) = error_detail_str(result) {
            part.insert("errorDetail".into(), json!(detail));
        }
    } else if DEFERRED_SEND_CODES.contains(&code.as_str()) {
        part.remove("submission");
        part.insert("error".into(), json!(code));
        part.remove("errorDetail");
        if claim.is_some() {
            rec.insert("state".into(), json!("queued"));
            rec.insert("error".into(), json!(code));
            rec.remove("partClaim");
            if let Some((_, Some(retry))) = deferral_of(result) {
                rec.insert("notBeforeMs".into(), json!(now + retry));
            }
        }
    } else {
        part.insert("attempted".into(), json!(true));
        if !cid.is_empty() {
            part.insert("clientId".into(), json!(cid));
        } else if !part.contains_key("clientId") {
            part.insert("clientId".into(), Value::Null);
        }
        part.insert(
            "error".into(),
            json!(if code.is_empty() { "unknown" } else { &code }),
        );
        if let Some(detail) = error_detail_str(result) {
            part.insert("errorDetail".into(), json!(detail));
        }
    }

    if index == TEXT_INDEX {
        let part_state = part
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        rec.insert("textPart".into(), Value::Object(part));
        if !cid.is_empty() {
            rec.insert("clientId".into(), json!(cid));
        }
        if part_state == "failed"
            && rec
                .get("trackPartSubmission")
                .map(is_py_truthy)
                .unwrap_or(false)
        {
            if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
                for att in atts.iter_mut() {
                    if part_unsent(att) && !att.get("submission").map(is_py_truthy).unwrap_or(false)
                    {
                        if let Some(aobj) = att.as_object_mut() {
                            aobj.insert("state".into(), json!("failed"));
                            aobj.insert("error".into(), json!(NOT_SENT));
                        }
                    }
                }
            }
        }
        if part_state == "sent" {
            rec.insert(
                "externalId".into(),
                if ext.is_empty() {
                    Value::Null
                } else {
                    json!(ext)
                },
            );
        }
    } else if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        atts[index as usize] = Value::Object(part);
    }

    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_abandon(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for att in atts.iter_mut() {
            if part_unsent(att) {
                if let Some(aobj) = att.as_object_mut() {
                    aobj.insert("state".into(), json!("failed"));
                    aobj.insert("error".into(), json!(NOT_SENT));
                }
            }
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_apply_history(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false, "found_echoes": [], "robot_echoes": [] }));
    }
    let item_id = rec
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let owner = owner_uid(payload.get("account"));
    let floor = payload.get("floor").and_then(Value::as_i64);
    let confirming = payload
        .get("confirming")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let history = payload
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let newest: Option<i128> = history
        .iter()
        .filter_map(|e| py_str_or_empty(e.get("external_id")).parse::<i128>().ok())
        .max();

    let match_part = |index: i64, part: &Map<String, Value>| -> Option<&Value> {
        let marker = if index == TEXT_INDEX {
            item_id.clone()
        } else {
            part_marker(&item_id, index)
        };
        let p_cid = py_str_or_empty(part.get("clientId"));
        let p_ext = py_str_or_empty(part.get("externalId"));
        history.iter().find(|ev| {
            py_str_or_empty(ev.get("outbox_marker")) == marker
                || (!p_cid.is_empty() && py_str_or_empty(ev.get("client_id")) == p_cid)
                || (!p_ext.is_empty() && py_str_or_empty(ev.get("external_id")) == p_ext)
        })
    };

    let mut changed = false;
    let mut found_echoes: Vec<Value> = Vec::new();
    let mut robot_echoes: Vec<String> = Vec::new();

    let mut text_part = rec
        .get("textPart")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_else(|| {
            let mut m = Map::new();
            m.insert("state".into(), json!("pending"));
            m
        });

    if text_part.get("state").and_then(Value::as_str) == Some("pending") {
        let mut matched = match_part(TEXT_INDEX, &text_part);
        let robot_texts: Vec<String> = rec
            .get("robotTexts")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(py_str).collect())
            .unwrap_or_default();
        if matched.is_none() && !robot_texts.is_empty() {
            let mut posted: HashMap<String, &Value> = HashMap::new();
            for ev in history {
                if py_str_or_empty(ev.get("sender_id")) != owner {
                    posted.insert(py_str_or_empty(ev.get("text")), ev);
                }
            }
            if robot_texts.iter().all(|t| posted.contains_key(t)) {
                matched = robot_texts.last().and_then(|t| posted.get(t)).copied();
                for t in &robot_texts {
                    if let Some(ev) = posted.get(t) {
                        robot_echoes.push(py_str_or_empty(ev.get("external_id")));
                    }
                }
            }
        }
        if let Some(ev) = matched {
            let ev_ext = py_str_or_empty(ev.get("external_id"));
            let ev_cid = py_str_or_empty(ev.get("client_id"));
            text_part.insert("state".into(), json!("sent"));
            text_part.insert("externalId".into(), json!(ev_ext));
            let existing_cid = py_str_or_empty(text_part.get("clientId"));
            if existing_cid.is_empty() {
                text_part.insert(
                    "clientId".into(),
                    if ev_cid.is_empty() {
                        Value::Null
                    } else {
                        json!(ev_cid)
                    },
                );
            }
            text_part.insert("error".into(), Value::Null);
            rec.insert("textPart".into(), Value::Object(text_part));
            if py_str_or_empty(rec.get("externalId")).is_empty() {
                rec.insert("externalId".into(), json!(ev_ext));
            }
            found_echoes.push(json!({
                "marker": item_id,
                "external_id": ev_ext,
                "client_id": if ev_cid.is_empty() { Value::Null } else { json!(ev_cid) },
            }));
            changed = true;
        }
    }

    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for (idx, att) in atts.iter_mut().enumerate() {
            let Some(aobj) = att.as_object_mut() else {
                continue;
            };
            if aobj.get("state").and_then(Value::as_str) != Some("pending") {
                continue;
            }
            if let Some(ev) = match_part(idx as i64, aobj) {
                let ev_ext = py_str_or_empty(ev.get("external_id"));
                let ev_cid = py_str_or_empty(ev.get("client_id"));
                aobj.insert("state".into(), json!("sent"));
                aobj.insert("externalId".into(), json!(ev_ext));
                let existing_cid = py_str_or_empty(aobj.get("clientId"));
                if existing_cid.is_empty() {
                    aobj.insert(
                        "clientId".into(),
                        if ev_cid.is_empty() {
                            Value::Null
                        } else {
                            json!(ev_cid)
                        },
                    );
                }
                aobj.insert("error".into(), Value::Null);
                found_echoes.push(json!({
                    "marker": part_marker(&item_id, idx as i64),
                    "external_id": ev_ext,
                    "client_id": if ev_cid.is_empty() { Value::Null } else { json!(ev_cid) },
                }));
                changed = true;
            } else {
                let acked = aobj.get("acked").map(is_py_truthy).unwrap_or(false);
                let ext_str = py_str_or_empty(aobj.get("externalId"));
                let ext_num = if !ext_str.is_empty() && ext_str.chars().all(|c| c.is_ascii_digit())
                {
                    ext_str.parse::<i128>().ok()
                } else {
                    None
                };
                if acked
                    && floor.is_some()
                    && newest.is_some()
                    && ext_num.is_some()
                    && i128::from(floor.unwrap()) <= ext_num.unwrap()
                    && ext_num.unwrap() < newest.unwrap()
                {
                    aobj.insert("state".into(), json!("failed"));
                    aobj.insert("error".into(), json!(NOT_DELIVERED));
                    changed = true;
                } else if confirming
                    && acked
                    && aobj.get("error").and_then(Value::as_str) != Some(NEEDS_OWNER)
                {
                    aobj.insert("error".into(), json!(NEEDS_OWNER));
                    changed = true;
                }
            }
        }
    }

    Ok(json!({
        "changed": changed,
        "record": Value::Object(rec),
        "found_echoes": found_echoes,
        "robot_echoes": robot_echoes,
    }))
}

fn op_transition_confirmation_read_failed(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "changed": false }));
    }
    let mut marked = false;
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for att in atts.iter_mut() {
            if let Some(aobj) = att.as_object_mut() {
                let err = aobj.get("error").and_then(Value::as_str).unwrap_or("");
                if aobj.get("state").and_then(Value::as_str) == Some("pending")
                    && aobj.get("acked").map(is_py_truthy).unwrap_or(false)
                    && !UNCONFIRMED.contains(&err)
                {
                    aobj.insert("error".into(), json!(HISTORY_FAILED));
                    marked = true;
                }
            }
        }
    }
    Ok(json!({ "changed": marked, "record": Value::Object(rec) }))
}

fn op_transition_refuse_unsubmitted(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    if !rec.contains_key("textPart") {
        rec.insert("textPart".into(), json!({ "state": "pending" }));
    }
    if let Some(tp) = rec.get_mut("textPart") {
        if part_unsent(tp) && !tp.get("submission").map(is_py_truthy).unwrap_or(false) {
            if let Some(obj) = tp.as_object_mut() {
                obj.insert("state".into(), json!("failed"));
                obj.insert("error".into(), json!("unsupported_target"));
            }
        }
    }
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for att in atts.iter_mut() {
            if part_unsent(att) && !att.get("submission").map(is_py_truthy).unwrap_or(false) {
                if let Some(obj) = att.as_object_mut() {
                    obj.insert("state".into(), json!("failed"));
                    obj.insert("error".into(), json!("unsupported_target"));
                }
            }
        }
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_wechat_reconcile_decision(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    if !matches!(state, "sending" | "unknown") {
        return Ok(json!({ "action": "noop", "echoes": [] }));
    }
    if !rec
        .get("trackPartSubmission")
        .map(is_py_truthy)
        .unwrap_or(false)
    {
        return Ok(json!({
            "action": if state == "sending" { "settle" } else { "noop" },
            "echoes": [],
        }));
    }
    let item_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
    let parts = item_parts(rec);
    let mut echoes: Vec<Value> = Vec::new();
    let mut pending_count = 0usize;
    let mut any_submitted_or_attempted = false;
    for (i, part) in parts.iter().enumerate() {
        let index = (i as i64) + TEXT_INDEX;
        if part.get("state").and_then(Value::as_str) == Some("sent") {
            let marker = if index == TEXT_INDEX {
                item_id.to_string()
            } else {
                part_marker(item_id, index)
            };
            echoes.push(json!({
                "marker": marker,
                "external_id": part.get("externalId").cloned().unwrap_or(Value::Null),
                "client_id": part.get("clientId").cloned().unwrap_or(Value::Null),
            }));
        }
        if part_unsent(part) {
            pending_count += 1;
            if part.get("submission").map(is_py_truthy).unwrap_or(false)
                || part.get("attempted").map(is_py_truthy).unwrap_or(false)
            {
                any_submitted_or_attempted = true;
            }
        }
    }
    if pending_count == 0 || any_submitted_or_attempted {
        return Ok(json!({
            "action": if state == "sending" { "settle" } else { "noop" },
            "echoes": echoes,
        }));
    }
    Ok(json!({ "action": "resume", "echoes": echoes }))
}

fn op_prepare_first_plan(payload: &Value) -> Result<Value, RpcError> {
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value("records required"))?;
    let files_map = payload
        .get("files")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let previews_map = payload
        .get("previews")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let is_robot_thread = payload
        .get("is_robot_thread")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let limit = size_below_bytes();
    let lim_txt = limits_text();
    let mut planned: Vec<Value> = Vec::new();
    let mut placed = Map::new();
    let mut notes: Vec<String> = Vec::new();

    for (index, record) in records.iter().enumerate() {
        let idx_key = index.to_string();
        let original = planned.len();
        if let Some(path) = files_map.get(&idx_key).and_then(Value::as_str) {
            if !path.is_empty() {
                placed.insert(original.to_string(), json!(path));
            }
        }
        planned.push(record.clone());
        if let Some(preview) = previews_map.get(&idx_key).and_then(Value::as_object) {
            let pfiles = preview
                .get("files")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let rec_name = record.get("name").and_then(Value::as_str).unwrap_or("");
            if pfiles.is_empty() {
                let reason = preview.get("reason").and_then(Value::as_str).unwrap_or("");
                notes.push(format!("（{rec_name} 未附预览副本：{reason}。）"));
            }
            for copy in pfiles {
                let size = py_int_or_zero(copy.get("size"));
                let cname = copy.get("name").and_then(Value::as_str).unwrap_or("");
                if size >= limit {
                    notes.push(format!("（{cname} 未发送：{lim_txt}。）"));
                    continue;
                }
                let copy_idx = planned.len();
                if let Some(cpath) = copy.get("path").and_then(Value::as_str) {
                    placed.insert(copy_idx.to_string(), json!(cpath));
                }
                planned.push(json!({
                    "name": cname,
                    "type": copy.get("type").and_then(Value::as_str).unwrap_or(""),
                    "size": size,
                    "sha256": copy.get("sha256").and_then(Value::as_str).unwrap_or(""),
                    "kind": copy.get("kind").and_then(Value::as_str).unwrap_or(""),
                    "renditionOf": original,
                    "source": { "rendition": rec_name },
                    "state": "pending",
                    "error": Value::Null,
                }));
            }
        }
    }

    let mut order: Vec<i64> = Vec::with_capacity(planned.len() + 1);
    if is_robot_thread {
        for i in 0..planned.len() {
            order.push(i as i64);
        }
        order.push(TEXT_INDEX);
    } else {
        order.push(TEXT_INDEX);
        for i in 0..planned.len() {
            order.push(i as i64);
        }
    }

    Ok(json!({
        "records": planned,
        "files": Value::Object(placed),
        "order": order,
        "notes": notes,
    }))
}

fn op_prepare_retry_updates(payload: &Value) -> Result<Value, RpcError> {
    let records = payload
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value("records required"))?;
    let previews_map = payload
        .get("previews")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut updates = Map::new();
    let mut extra_files = Map::new();
    for (index, record) in records.iter().enumerate() {
        let Some(source_idx) = record.get("renditionOf").and_then(Value::as_i64) else {
            continue;
        };
        if !part_unsent(record) {
            continue;
        }
        let rec_name = record.get("name").and_then(Value::as_str).unwrap_or("");
        let found_copy = previews_map
            .get(&source_idx.to_string())
            .and_then(|p| p.get("files"))
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|c| c.get("name").and_then(Value::as_str) == Some(rec_name))
            });
        match found_copy {
            None => {
                updates.insert(
                    index.to_string(),
                    json!({ "state": "failed", "error": "preview_unavailable" }),
                );
            }
            Some(copy) => {
                if let Some(cpath) = copy.get("path").and_then(Value::as_str) {
                    extra_files.insert(index.to_string(), json!(cpath));
                }
                updates.insert(
                    index.to_string(),
                    json!({
                        "size": py_int_or_zero(copy.get("size")),
                        "sha256": copy.get("sha256").and_then(Value::as_str).unwrap_or(""),
                    }),
                );
            }
        }
    }
    Ok(json!({
        "updates": Value::Object(updates),
        "files": Value::Object(extra_files),
    }))
}

fn op_acknowledged_wechat_part(payload: &Value) -> Result<Value, RpcError> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let message_id = payload
        .get("message_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    for item in items {
        let Some(rec) = item.as_object() else {
            continue;
        };
        if !rec
            .get("trackPartSubmission")
            .map(is_py_truthy)
            .unwrap_or(false)
        {
            continue;
        }
        let item_id = rec.get("id").and_then(Value::as_str).unwrap_or("");
        for (i, part) in item_parts(rec).iter().enumerate() {
            let index = (i as i64) + TEXT_INDEX;
            if part.get("state").and_then(Value::as_str) == Some("sent")
                && part.get("externalId").and_then(Value::as_str) == Some(message_id)
            {
                let marker = if index == TEXT_INDEX {
                    item_id.to_string()
                } else {
                    part_marker(item_id, index)
                };
                return Ok(json!({ "marker": marker }));
            }
        }
    }
    Ok(json!({ "marker": Value::Null }))
}

fn op_transition_robot_texts(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let values: Vec<Value> = payload
        .get("texts")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| json!(py_str(v))).collect())
        .unwrap_or_default();
    if values.is_empty() {
        rec.remove("robotTexts");
    } else {
        rec.insert("robotTexts".into(), Value::Array(values));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_robot_posted(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let values: Vec<Value> = payload
        .get("message_ids")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(|v| json!(py_str(v))).collect())
        .unwrap_or_default();
    rec.insert("robotPosted".into(), Value::Array(values));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_robot_echo_match(payload: &Value) -> Result<Value, RpcError> {
    let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let matched = items.iter().any(|item| {
        item.get("robotTexts")
            .and_then(Value::as_array)
            .is_some_and(|arr| arr.iter().any(|v| v.as_str() == Some(text)))
    });
    Ok(json!({ "matched": matched }))
}

fn op_delivery_text_check(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let kind = rec
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let ready = rec
        .get("deliveryTextReady")
        .map(is_py_truthy)
        .unwrap_or(false);
    let translate = matches!(
        kind,
        "router_receipt" | "router_content" | "router_progress" | "router_reply" | "router_status"
    ) && !ready;
    let item_text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let authored = py_str_or_empty(rec.get("authoredText"));
    let authored = if authored.is_empty() {
        item_text.to_string()
    } else {
        authored
    };
    let conv_id = rec
        .get("origin")
        .and_then(|o| o.get("conversationId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Ok(json!({
        "translate": translate,
        "authored": authored,
        "conversation_id": conv_id,
    }))
}

fn op_transition_apply_delivery_text(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let item_text = rec.get("text").and_then(Value::as_str).unwrap_or("");
    let authored = payload
        .get("authored")
        .and_then(Value::as_str)
        .unwrap_or(item_text);
    let translated = payload.get("translated").and_then(Value::as_str);
    let merged = merge_translated_text(item_text, authored, translated);
    rec.insert("text".into(), json!(merged));
    rec.insert("deliveryTextReady".into(), json!(true));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_unbound_file_check(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    if !thread.starts_with("wechat:") {
        return Ok(json!({ "unbound": false, "draft_source_id": Value::Null }));
    }
    let kind = rec
        .get("origin")
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if rec
        .get("degradedAttachments")
        .map(is_py_truthy)
        .unwrap_or(false)
        || kind == "attachment_notice"
    {
        return Ok(json!({ "unbound": true, "draft_source_id": Value::Null }));
    }
    if kind == "draft_notice" {
        if payload.get("has_source").and_then(Value::as_bool) == Some(true) {
            let source = payload.get("source_record").filter(|v| !v.is_null());
            let unbound = match source {
                None => true,
                Some(s) => {
                    s.get("attachments").map(is_py_truthy).unwrap_or(false)
                        || s.get("degradedAttachments")
                            .map(is_py_truthy)
                            .unwrap_or(false)
                }
            };
            return Ok(json!({ "unbound": unbound, "draft_source_id": Value::Null }));
        }
        let ik = rec
            .get("idempotencyKey")
            .and_then(Value::as_str)
            .unwrap_or("");
        let src_id = ik.strip_prefix("draft-notice:").unwrap_or(ik);
        return Ok(json!({ "unbound": false, "draft_source_id": src_id }));
    }
    Ok(json!({ "unbound": false, "draft_source_id": Value::Null }))
}

fn op_transition_refuse_unbound_wechat(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("queued") {
        return Ok(json!({ "changed": false }));
    }
    rec.insert("state".into(), json!("failed"));
    rec.insert("error".into(), json!("unsupported_target"));
    rec.insert(
        "errorDetail".into(),
        json!("微信 needs a new inbound message before this file can be sent"),
    );
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_with_notes(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending")
        || rec
            .get("attachmentNotesAdded")
            .map(is_py_truthy)
            .unwrap_or(false)
    {
        return Ok(json!({ "changed": false }));
    }
    let notes: Vec<String> = rec
        .get("attachmentNotes")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    if notes.is_empty() {
        return Ok(json!({ "changed": false }));
    }
    let base_text = payload
        .get("text")
        .and_then(Value::as_str)
        .or_else(|| rec.get("text").and_then(Value::as_str))
        .unwrap_or("");
    rec.insert(
        "text".into(),
        json!(format!("{}\n\n{}", base_text.trim_end(), notes.join("\n"))),
    );
    rec.insert("attachmentNotesAdded".into(), json!(true));
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_begin_part_submission(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let claim = payload.get("claim").and_then(Value::as_str);
    let index = py_int_or_zero(payload.get("index"));
    let nonce = payload.get("nonce").and_then(Value::as_str).unwrap_or("");
    if rec.get("state").and_then(Value::as_str) != Some("sending")
        || rec.get("partClaim").and_then(Value::as_str) != claim
    {
        return Ok(json!({ "changed": false }));
    }
    if index == TEXT_INDEX {
        let mut tp = rec
            .get("textPart")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_else(|| {
                let mut m = Map::new();
                m.insert("state".into(), json!("pending"));
                m
            });
        let tp_val = Value::Object(tp.clone());
        if !part_unsent(&tp_val) || tp.get("submission").map(is_py_truthy).unwrap_or(false) {
            return Ok(json!({ "changed": false }));
        }
        tp.insert("submission".into(), json!(nonce));
        rec.insert("textPart".into(), Value::Object(tp));
    } else if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        let Some(part) = atts.get_mut(index as usize) else {
            return Ok(json!({ "changed": false }));
        };
        if !part_unsent(part) || part.get("submission").map(is_py_truthy).unwrap_or(false) {
            return Ok(json!({ "changed": false }));
        }
        if let Some(pobj) = part.as_object_mut() {
            pobj.insert("submission".into(), json!(nonce));
        }
    } else {
        return Ok(json!({ "changed": false }));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_apply_prepare(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    if rec.get("state").and_then(Value::as_str) != Some("sending") {
        return Ok(json!({ "changed": false }));
    }
    let first = payload
        .get("first")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if first {
        if rec.contains_key("partOrder") {
            return Ok(json!({ "changed": false }));
        }
        rec.insert(
            "attachments".into(),
            payload.get("records").cloned().unwrap_or_else(|| json!([])),
        );
        rec.insert(
            "partOrder".into(),
            payload.get("order").cloned().unwrap_or_else(|| json!([])),
        );
        rec.insert(
            "attachmentNotes".into(),
            payload.get("notes").cloned().unwrap_or_else(|| json!([])),
        );
        return Ok(json!({ "changed": true, "record": Value::Object(rec) }));
    }
    let updates = payload
        .get("updates")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let mut changed = false;
    if let Some(atts) = rec.get_mut("attachments").and_then(Value::as_array_mut) {
        for (k, fields) in updates {
            let Ok(idx) = k.parse::<usize>() else {
                continue;
            };
            if let Some(part) = atts.get_mut(idx) {
                if part_unsent(part) {
                    if let (Some(pobj), Some(fobj)) = (part.as_object_mut(), fields.as_object()) {
                        for (fk, fv) in fobj {
                            pobj.insert(fk.clone(), fv.clone());
                        }
                        changed = true;
                    }
                }
            }
        }
    }
    if changed {
        Ok(json!({ "changed": true, "record": Value::Object(rec) }))
    } else {
        Ok(json!({ "changed": false }))
    }
}

fn op_plan_prepare_inputs(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let first = !rec.contains_key("partOrder");
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let channel = ThreadKey::parse(thread)?.channel;
    let records = rec
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let rendition_sources: HashSet<String> = channels_contract()["x-dxAttachments"]
        ["renditionSources"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let mut pending_copies: HashSet<usize> = HashSet::new();
    for r in records {
        if let Some(ro) = r.get("renditionOf").and_then(Value::as_u64) {
            if part_unsent(r) {
                pending_copies.insert(ro as usize);
            }
        }
    }
    let mut tasks = Vec::new();
    for (idx, r) in records.iter().enumerate() {
        if r.get("renditionOf").is_some_and(|v| !v.is_null()) {
            continue;
        }
        let name = r.get("name").and_then(Value::as_str).unwrap_or("");
        let ext = name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default();
        let wants_copies = (channel == "dx" && first && rendition_sources.contains(&ext))
            || pending_copies.contains(&idx);
        let unsent = part_unsent(r);
        if unsent || wants_copies {
            tasks.push(json!({
                "index": idx,
                "unsent": unsent,
                "wants_copies": wants_copies,
            }));
        }
    }
    Ok(json!({ "first": first, "channel": channel, "tasks": tasks }))
}

fn op_pick_history_query(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let atts = rec
        .get("attachments")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut min_accepted: Option<i64> = None;
    for r in atts {
        if r.get("acked").map(is_py_truthy).unwrap_or(false)
            && r.get("state").and_then(Value::as_str) == Some("pending")
        {
            let ext = py_str_or_empty(r.get("externalId"));
            if !ext.is_empty() && ext.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(v) = ext.parse::<i64>() {
                    min_accepted = Some(min_accepted.map_or(v, |m| m.min(v)));
                }
            }
        }
    }
    if let Some(floor) = min_accepted {
        Ok(json!({ "kind": "from", "external_id": floor.to_string(), "floor": floor }))
    } else {
        Ok(json!({
            "kind": "since",
            "since_ms": py_int_or_zero(rec.get("attemptAtMs")),
            "floor": Value::Null,
        }))
    }
}

fn op_transition_resume_wechat(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let expected_claim = payload.get("expected_claim").and_then(Value::as_str);
    let now = py_int_or_zero(payload.get("now_ms"));
    if !matches!(state, "sending" | "unknown")
        || rec.get("partClaim").and_then(Value::as_str) != expected_claim
    {
        return Ok(json!({ "changed": false }));
    }
    for p in item_parts(&rec) {
        if part_unsent(&p)
            && (p.get("submission").map(is_py_truthy).unwrap_or(false)
                || p.get("attempted").map(is_py_truthy).unwrap_or(false))
        {
            return Ok(json!({ "changed": false }));
        }
    }
    rec.insert("state".into(), json!("queued"));
    rec.insert("error".into(), Value::Null);
    rec.remove("partClaim");
    if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
        rec.insert("queuedAtMs".into(), json!(now));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_transition_resume_parts(payload: &Value) -> Result<Value, RpcError> {
    let mut rec = payload
        .get("record")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| RpcError::value("record required"))?;
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let now = py_int_or_zero(payload.get("now_ms"));
    if !matches!(state, "sending" | "unknown") || !item_blocks(&rec) {
        return Ok(json!({ "changed": false }));
    }
    rec.insert("state".into(), json!("queued"));
    if py_int_or_zero(rec.get("queuedAtMs")) == 0 {
        rec.insert("queuedAtMs".into(), json!(now));
    }
    Ok(json!({ "changed": true, "record": Value::Object(rec) }))
}

fn op_plan_execute_pass(payload: &Value) -> Result<Value, RpcError> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut order: Vec<String> = Vec::new();
    let mut by_thread: HashMap<String, Vec<(i64, String, usize)>> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        let thread = item
            .get("thread")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let seq = py_int_or_zero(item.get("queueSeq"));
        if !by_thread.contains_key(&thread) {
            order.push(thread.clone());
        }
        by_thread.entry(thread).or_default().push((seq, id, idx));
    }
    let mut groups: Vec<Value> = Vec::new();
    for thread in order {
        let mut entries = by_thread.remove(&thread).unwrap_or_default();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let indices: Vec<usize> = entries
            .into_iter()
            .filter(|(_, _, idx)| {
                let st = items[*idx]
                    .get("state")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                !matches!(st, "draft" | "failed")
            })
            .map(|(_, _, idx)| idx)
            .collect();
        if !indices.is_empty() {
            groups.push(json!(indices));
        }
    }
    Ok(json!({ "groups": groups }))
}

fn op_announce_draft_plan(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let command_chat = payload
        .get("command_chat")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread_title = payload
        .get("thread_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let channel = ThreadKey::parse(thread)?.channel;
    let binding = rec.get("attachmentBinding").filter(|v| !v.is_null());
    let has_atts = rec.get("attachments").map(is_py_truthy).unwrap_or(false);
    if command_chat.is_empty()
        || (channel == "wechat" && has_atts && binding.is_none())
        || (binding.is_some() && ThreadKey::parse(command_chat)?.channel != channel)
    {
        return Ok(json!({ "enqueue": false }));
    }
    let id = rec.get("id").and_then(Value::as_str).unwrap_or("");
    let text =
        crate::channels::delivery::draft_notice_text(&Value::Object(rec.clone()), thread_title);
    let origin = rec.get("origin");
    Ok(json!({
        "enqueue": true,
        "target": command_chat,
        "text": text,
        "idempotency_key": format!("draft-notice:{id}"),
        "required_binding": binding.cloned().unwrap_or(Value::Null),
        "origin": {
            "kind": "draft_notice",
            "conversationId": py_str_or_empty(origin.and_then(|o| o.get("conversationId"))),
            "turnId": py_str_or_empty(origin.and_then(|o| o.get("turnId"))),
        },
    }))
}

fn op_announce_failure_plan(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let has_failed = rec
        .get("attachments")
        .and_then(Value::as_array)
        .is_some_and(|atts| {
            atts.iter()
                .any(|r| r.get("state").and_then(Value::as_str) == Some("failed"))
        });
    if !has_failed {
        return Ok(json!({ "enqueue": false }));
    }
    let thread = rec.get("thread").and_then(Value::as_str).unwrap_or("");
    let tk = ThreadKey::parse(thread)?;
    let account = payload.get("account").filter(|v| !v.is_null());
    let binding = rec.get("attachmentBinding").filter(|v| !v.is_null());
    if tk.channel == "wechat" {
        let has_login = account
            .and_then(|a| a.get("login"))
            .map(is_py_truthy)
            .unwrap_or(false);
        if binding.is_none()
            || has_login
            || !attachment_binding_matches(account, &Value::Object(rec.clone()))
        {
            return Ok(json!({ "enqueue": false }));
        }
    }
    let fallback_chat = payload
        .get("notice_command_chat")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target = if is_command_chat(thread, account) {
        thread.to_string()
    } else {
        fallback_chat.to_string()
    };
    if target.is_empty()
        || (tk.channel == "wechat" && ThreadKey::parse(&target)?.channel != "wechat")
    {
        return Ok(json!({ "enqueue": false }));
    }
    let title = payload
        .get("thread_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let id = rec.get("id").and_then(Value::as_str).unwrap_or("");
    let origin = rec.get("origin");
    Ok(json!({
        "enqueue": true,
        "target": target,
        "text": attachment_failure_text(rec, title),
        "idempotency_key": format!("attachment-notice:{id}"),
        "required_binding": if tk.channel == "wechat" {
            binding.cloned().unwrap_or(Value::Null)
        } else {
            Value::Null
        },
        "origin": {
            "kind": "attachment_notice",
            "conversationId": py_str_or_empty(origin.and_then(|o| o.get("conversationId"))),
            "turnId": py_str_or_empty(origin.and_then(|o| o.get("turnId"))),
        },
    }))
}

fn op_settle_flags(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let moved = payload
        .get("changed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let err = rec.get("error").and_then(Value::as_str).unwrap_or("");
    let unconfirmed = moved && state == "unknown" && UNCONFIRMED.contains(&err);
    let announce_failure = moved && state == "failed";
    let report_fault = state == "failed"
        || (state == "unknown" && item_blocks(rec))
        || unconfirmed
        || (moved && err == "delivery_unconfirmed");
    Ok(json!({
        "unconfirmed": unconfirmed,
        "announce_failure": announce_failure,
        "report_fault": report_fault,
    }))
}

fn op_part_send_action(payload: &Value) -> Result<Value, RpcError> {
    let rec = payload
        .get("record")
        .and_then(Value::as_object)
        .ok_or_else(|| RpcError::value("record required"))?;
    let index = py_int_or_zero(payload.get("index"));
    let claim = payload.get("claim").and_then(Value::as_str);
    let result = payload.get("result");
    let rec_state = rec.get("state").and_then(Value::as_str).unwrap_or("");
    let rec_claim = rec.get("partClaim").and_then(Value::as_str);
    let parts = item_parts(rec);
    let saved = parts.get((index + 1) as usize);
    let mut remember_echo = Value::Null;
    if let Some(res) = result {
        let ext = py_str_or_empty(res.get("externalId"));
        let cid = py_str_or_empty(res.get("clientId"));
        if res.get("ok").map(is_py_truthy).unwrap_or(false) {
            if let Some(sp) = saved {
                let saved_ext = sp.get("externalId").and_then(Value::as_str).unwrap_or("");
                let expected_ext = if ext.is_empty() {
                    None
                } else {
                    Some(ext.as_str())
                };
                let saved_ext_opt = if saved_ext.is_empty() {
                    None
                } else {
                    Some(saved_ext)
                };
                if saved_ext_opt == expected_ext
                    && (sp.get("state").and_then(Value::as_str) == Some("sent")
                        || sp.get("acked").map(is_py_truthy).unwrap_or(false))
                {
                    let id = rec.get("id").and_then(Value::as_str).unwrap_or("");
                    let marker = if index == TEXT_INDEX {
                        id.to_string()
                    } else {
                        part_marker(id, index)
                    };
                    let channel =
                        ThreadKey::parse(rec.get("thread").and_then(Value::as_str).unwrap_or(""))?
                            .channel;
                    remember_echo = json!({
                        "channel": channel,
                        "marker": marker,
                        "external_id": if ext.is_empty() { Value::Null } else { json!(ext) },
                        "client_id": if cid.is_empty() { Value::Null } else { json!(cid) },
                    });
                }
            }
        }
    }
    if index == TEXT_INDEX && rec_state == "sending" && rec_claim != claim {
        return Ok(json!({ "remember_echo": remember_echo, "next": "return" }));
    }
    if let Some(res) = result {
        if let Some((code, retry)) = deferral_of(res) {
            return Ok(json!({
                "remember_echo": remember_echo,
                "next": if claim.is_some() { "return" } else { "defer" },
                "defer_code": code,
                "retry_after_ms": retry,
            }));
        }
    }
    if index == TEXT_INDEX {
        let st = saved
            .and_then(|s| s.get("state"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let next = if st == "failed" {
            "abandon_break"
        } else if st != "sent" {
            "break"
        } else {
            "continue"
        };
        return Ok(json!({ "remember_echo": remember_echo, "next": next }));
    }
    let next = if saved.is_some_and(part_unsent) {
        "break"
    } else {
        "continue"
    };
    Ok(json!({ "remember_echo": remember_echo, "next": next }))
}
