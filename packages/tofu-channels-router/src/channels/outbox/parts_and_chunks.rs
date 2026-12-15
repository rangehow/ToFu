use std::collections::HashSet;

use serde_json::{json, Map, Value};

use crate::channels::contracts::channels_contract;
use crate::channels::model::ThreadKey;
use crate::error::RpcError;
use crate::util::{py_int_or_zero, py_str, py_str_or_empty};

pub const DEFERRED_SEND_CODES: &[&str] = &["not_connected", "rate_limited"];
pub const ROBOT_ECHO: &str = "-";
pub const TEXT_INDEX: i64 = -1;
pub(super) const NOT_SENT: &str = "not_sent";
pub(super) const NOT_DELIVERED: &str = "not_delivered";
pub(super) const AWAITING: &str = "awaiting_confirmation";
pub(super) const HISTORY_FAILED: &str = "history_failed";
pub(super) const NEEDS_OWNER: &str = "needs_owner_confirmation";
pub(super) const UNCONFIRMED: &[&str] = &[NEEDS_OWNER, HISTORY_FAILED];

pub(super) fn part_marker_template() -> &'static str {
    channels_contract()["x-dxAttachments"]["partMarker"]
        .as_str()
        .unwrap_or("{item}/{part}")
}

pub(super) fn part_separator() -> &'static str {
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

/// UTF-8 byte-bounded semantic chunk end offsets (in Unicode scalar char indices).
///
/// Preserves fenced code blocks (```` ``` ```` / `~~~` / `┌─ ... └─`), list items
/// (including indented continuations), leading title + core conclusion blocks,
/// and section headings with their first content line whenever each atomic
/// semantic unit fits within `limit` UTF-8 bytes. Falls back cleanly to line
/// boundaries and finally UTF-8 scalar boundaries only when an individual unit
/// exceeds `limit`. Concatenating all chunks reproduces `text` verbatim.
pub fn chunk_ends(text: &str, limit: usize) -> Result<Vec<usize>, RpcError> {
    semantic_chunk_ends(text, limit)
}

/// Semantic UTF-8 byte-bounded chunk end offsets (in Unicode scalar char indices).
pub fn semantic_chunk_ends(text: &str, limit: usize) -> Result<Vec<usize>, RpcError> {
    if text.is_empty() {
        return Ok(vec![0]);
    }
    let lines = splitlines_keepends(text);
    let units = group_semantic_units(&lines);

    let mut ends: Vec<usize> = Vec::new();
    let mut end: usize = 0;
    let mut size: usize = 0;

    for unit in units {
        let unit_bytes: usize = unit.iter().map(|l| l.len()).sum();
        if unit_bytes <= limit {
            if size > 0 && size + unit_bytes > limit {
                ends.push(end);
                size = 0;
            }
            for line in unit {
                end += line.chars().count();
                size += line.len();
            }
            continue;
        }

        // Single semantic unit exceeds `limit`: pack line-by-line, splitting
        // individual overlong lines strictly on UTF-8 character boundaries.
        for mut line in unit {
            let mut width = line.len();
            if size > 0 && size + width > limit {
                ends.push(end);
                size = 0;
            }
            while width > limit {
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
    }

    if size > 0 || ends.is_empty() {
        ends.push(end);
    }
    Ok(ends)
}

/// Split `text` into semantically intact UTF-8 chunks each `<= limit` bytes.
pub fn semantic_chunk_slices(text: &str, limit: usize) -> Result<Vec<String>, RpcError> {
    let ends = semantic_chunk_ends(text, limit)?;
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::with_capacity(ends.len());
    let mut start = 0usize;
    for end in ends {
        out.push(chars[start..end].iter().collect());
        start = end;
    }
    Ok(out)
}

fn line_body(line: &str) -> &str {
    line.trim_end_matches([
        '\n', '\r', '\u{000b}', '\u{000c}', '\u{001c}', '\u{001d}', '\u{001e}', '\u{0085}',
        '\u{2028}', '\u{2029}',
    ])
}

fn is_blank_line(line: &str) -> bool {
    line_body(line).trim().is_empty()
}

fn fence_delimiter(line: &str) -> Option<&'static str> {
    let trimmed = line_body(line).trim_start();
    if trimmed.starts_with("```") {
        Some("```")
    } else if trimmed.starts_with("~~~") {
        Some("~~~")
    } else if trimmed.starts_with("┌─") {
        Some("└─")
    } else {
        None
    }
}

fn is_heading_line(line: &str) -> bool {
    let trimmed = line_body(line).trim_start();
    trimmed.starts_with('#')
        || trimmed.starts_with('▍')
        || (trimmed.starts_with('【') && trimmed.contains('】'))
        || trimmed.starts_with("<b>")
}

fn is_divider_line(line: &str) -> bool {
    let trimmed = line_body(line).trim();
    trimmed == "---"
        || trimmed == "***"
        || trimmed == "___"
        || trimmed.starts_with("────────")
}

fn is_list_item_start(line: &str) -> bool {
    let trimmed = line_body(line).trim_start();
    if trimmed.starts_with("- ")
        || trimmed.starts_with("* ")
        || trimmed.starts_with("• ")
        || trimmed.starts_with("◦ ")
        || trimmed.starts_with("▪ ")
        || trimmed.starts_with("+ ")
    {
        return true;
    }
    let digits = trimmed
        .bytes()
        .take_while(|b| b.is_ascii_digit())
        .count();
    if digits > 0 {
        let rest = &trimmed[digits..];
        if rest.starts_with(". ") || rest.starts_with(") ") {
            return true;
        }
    }
    false
}

fn is_indented_continuation(line: &str) -> bool {
    let body = line_body(line);
    !body.trim().is_empty()
        && (body.starts_with("  ") || body.starts_with('\t'))
        && !is_list_item_start(line)
        && !is_heading_line(line)
        && fence_delimiter(line).is_none()
}

fn group_semantic_units<'a>(lines: &[&'a str]) -> Vec<Vec<&'a str>> {
    let mut units: Vec<Vec<&'a str>> = Vec::new();
    let mut i = 0usize;
    let n = lines.len();

    while i < n {
        // 1. Fenced code block or plain-structured code box (`┌─ ... └─`).
        if let Some(closing) = fence_delimiter(lines[i]) {
            let mut unit = vec![lines[i]];
            i += 1;
            while i < n {
                let cur = lines[i];
                unit.push(cur);
                i += 1;
                if line_body(cur).trim_start().starts_with(closing) {
                    break;
                }
            }
            units.push(unit);
            continue;
        }

        // 2. Leading title + core conclusion (keep the headline attached to its
        //    immediate summary paragraph so chunk 0 never delivers an orphan title).
        if i == 0 && is_heading_line(lines[0]) {
            let mut unit = vec![lines[0]];
            i += 1;
            while i < n
                && !is_blank_line(lines[i])
                && !is_divider_line(lines[i])
                && !is_heading_line(lines[i])
                && fence_delimiter(lines[i]).is_none()
            {
                unit.push(lines[i]);
                i += 1;
            }
            units.push(unit);
            continue;
        }

        // 3. Section heading + its first non-blank content line (or list item).
        if is_heading_line(lines[i]) {
            let mut unit = vec![lines[i]];
            i += 1;
            if i < n
                && !is_blank_line(lines[i])
                && !is_divider_line(lines[i])
                && !is_heading_line(lines[i])
                && fence_delimiter(lines[i]).is_none()
            {
                let first_is_list = is_list_item_start(lines[i]);
                unit.push(lines[i]);
                i += 1;
                if first_is_list {
                    while i < n && is_indented_continuation(lines[i]) {
                        unit.push(lines[i]);
                        i += 1;
                    }
                }
            }
            units.push(unit);
            continue;
        }

        // 4. List item + indented continuation lines.
        if is_list_item_start(lines[i]) {
            let mut unit = vec![lines[i]];
            i += 1;
            while i < n && is_indented_continuation(lines[i]) {
                unit.push(lines[i]);
                i += 1;
            }
            units.push(unit);
            continue;
        }

        // 5. Ordinary line.
        units.push(vec![lines[i]]);
        i += 1;
    }

    units
}

pub(super) fn splitlines_keepends(text: &str) -> Vec<&str> {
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

pub(super) fn is_py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() != Some(0) && n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

pub(super) fn item_parts(record: &Map<String, Value>) -> Vec<Value> {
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

pub(super) fn part_unsent(part: &Value) -> bool {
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

pub(super) fn part_failure_reason(code: &str, is_wechat: bool) -> Option<String> {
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

pub(super) fn error_detail_str(result: &Value) -> Option<String> {
    let detail = py_str_or_empty(result.get("error").and_then(|e| e.get("message")));
    if detail.is_empty() {
        None
    } else {
        Some(detail)
    }
}

pub(super) fn copy_error_detail(record: &mut Map<String, Value>, part: Option<&Value>) {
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

pub(super) fn merge_translated_text(
    item_text: &str,
    authored: &str,
    translated: Option<&str>,
) -> String {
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
