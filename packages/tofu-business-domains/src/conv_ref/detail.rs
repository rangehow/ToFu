//! Pure-Rust conversation detail rendering, digest building, raw window fitting,
//! field clamping, and full transcript export (`_detail` & `_export`).

use serde_json::{json, Map, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::as_strict_i64;

const CURRENT_CONVERSATION_NOTE: &str = "Current conversation: durable transcript, which may include Turns outside your current working view (page older Turns with before=N).";

fn format_commas(n: usize) -> String {
    let s = n.to_string();
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (i, &b) in bytes.iter().enumerate() {
        if i > 0 && (bytes.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(b as char);
    }
    out
}

fn char_len(s: &str) -> usize {
    s.chars().count()
}

fn take_chars(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

fn take_tail_chars(s: &str, n: usize) -> String {
    let len = s.chars().count();
    if n >= len {
        return s.to_owned();
    }
    s.chars().skip(len - n).collect()
}

use tofu_contracts::py_compat::{py_str_scalar as py_str, py_truthy};

pub fn extract_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => {
            let mut texts = Vec::new();
            for part in parts {
                if let Some(obj) = part.as_object() {
                    match obj.get("type").and_then(Value::as_str) {
                        Some("text") => {
                            texts.push(
                                obj.get("text")
                                    .and_then(Value::as_str)
                                    .unwrap_or("")
                                    .to_owned(),
                            );
                        }
                        Some("image_url") => texts.push("[image]".to_owned()),
                        _ => {}
                    }
                } else if let Some(s) = part.as_str() {
                    texts.push(s.to_owned());
                }
            }
            texts.join("\n")
        }
        other if py_truthy(other) => py_str(other),
        _ => String::new(),
    }
}

pub fn truncate(text: &str, max_len: usize) -> String {
    let cleaned = text.replace('\n', " ");
    let trimmed = cleaned.trim();
    if char_len(trimmed) > max_len {
        format!("{}...", take_chars(trimmed, max_len))
    } else {
        trimmed.to_owned()
    }
}

pub fn extract_result_text(result: &Value) -> String {
    match result {
        Value::String(s) => s.clone(),
        Value::Object(obj) => {
            if let Some(t) = obj.get("text") {
                return match t {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => py_str(other),
                };
            }
            if let Some(c) = obj.get("content") {
                return match c {
                    Value::String(s) => s.clone(),
                    Value::Null => String::new(),
                    other => py_str(other),
                };
            }
            if let (Some(title), Some(snippet)) = (obj.get("title"), obj.get("snippet")) {
                return format!("{}: {}", py_str(title), py_str(snippet));
            }
            if let (Some(title), Some(url)) = (obj.get("title"), obj.get("url")) {
                return format!("{} — {}", py_str(title), py_str(url));
            }
            let raw = serde_json::to_string(result).unwrap_or_default();
            take_chars(&raw, 2000)
        }
        other if py_truthy(other) => take_chars(&py_str(other), 2000),
        _ => String::new(),
    }
}

pub fn format_tool_rounds(rounds: &[Value], include_details: bool) -> String {
    if rounds.is_empty() {
        return String::new();
    }
    let mut parts = vec!["\n  Tool Calls:".to_owned()];
    for (j, rnd) in rounds.iter().enumerate() {
        let tool_name = rnd
            .get("toolName")
            .or_else(|| rnd.get("tool_name"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let status = rnd.get("status").and_then(Value::as_str).unwrap_or("done");
        let mut call_desc = format!("    {}. {tool_name}", j + 1);
        if let Some(query) = rnd.get("query").filter(|v| py_truthy(v)) {
            call_desc.push_str(&format!("({})", truncate(&py_str(query), 120)));
        }
        call_desc.push_str(&format!("  [{status}]"));
        parts.push(call_desc);

        if include_details {
            let args = rnd.get("args").or_else(|| rnd.get("arguments"));
            if let Some(Value::Object(map)) = args {
                for (key, val) in map {
                    let mut val_str = py_str(val);
                    if char_len(&val_str) > 500 {
                        val_str = format!("{}...", take_chars(&val_str, 500));
                    }
                    parts.push(format!("       {key}: {val_str}"));
                }
            }
            let results = rnd.get("results").or_else(|| rnd.get("result"));
            if let Some(res_val) = results.filter(|v| py_truthy(v)) {
                if let Some(arr) = res_val.as_array() {
                    for res in arr {
                        let mut res_text = extract_result_text(res);
                        if !res_text.is_empty() {
                            let clen = char_len(&res_text);
                            if clen > 3000 {
                                res_text = format!(
                                    "{}\n       ... [result truncated, {clen} chars total]",
                                    take_chars(&res_text, 3000)
                                );
                            }
                            parts.push(format!("       → {res_text}"));
                        }
                    }
                } else if let Some(s) = res_val.as_str() {
                    let out = if char_len(s) > 3000 {
                        format!("{}\n       ... [result truncated]", take_chars(s, 3000))
                    } else {
                        s.to_owned()
                    };
                    parts.push(format!("       → {out}"));
                }
            }
        }
    }
    parts.join("\n")
}

pub fn digest_tool_desc(rnd: &Value) -> Option<Value> {
    let obj = rnd.as_object()?;
    let name = obj
        .get("toolName")
        .or_else(|| obj.get("tool_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if name.is_empty() {
        return None;
    }
    let mut arg_val: Option<&Value> = obj.get("query").filter(|v| py_truthy(v));
    if arg_val.is_none() {
        if let Some(args) = obj
            .get("args")
            .or_else(|| obj.get("arguments"))
            .and_then(Value::as_object)
        {
            for key in [
                "path",
                "file_path",
                "command",
                "pattern",
                "url",
                "query",
                "conversation_id",
                "title",
            ] {
                if let Some(v) = args.get(key).filter(|v| py_truthy(v)) {
                    arg_val = Some(v);
                    break;
                }
            }
            if arg_val.is_none() {
                for val in args.values() {
                    if matches!(val, Value::String(_) | Value::Number(_))
                        && !py_str(val).trim().is_empty()
                    {
                        arg_val = Some(val);
                        break;
                    }
                }
            }
        }
    }
    let arg = arg_val
        .map(|v| truncate(&py_str(v), 90))
        .unwrap_or_default();
    let status = obj.get("status").cloned().unwrap_or(json!("done"));
    Some(json!({"name": name, "arg": arg, "status": status}))
}

pub fn msg_fallback_text(msg: &Value) -> String {
    let Some(obj) = msg.as_object() else {
        return String::new();
    };
    if let Some(thinking) = obj.get("thinking").and_then(Value::as_str) {
        if !thinking.trim().is_empty() {
            return thinking.trim().to_owned();
        }
    }
    let mut parts = Vec::new();
    if let Some(rounds) = obj.get("toolRounds").and_then(Value::as_array) {
        for r in rounds {
            if let Some(d) = digest_tool_desc(r) {
                let n = d["name"].as_str().unwrap_or("");
                let a = d["arg"].as_str().unwrap_or("");
                if a.is_empty() {
                    parts.push(n.to_owned());
                } else {
                    parts.push(format!("{n} {a}"));
                }
            }
        }
    }
    parts.join(", ")
}

pub fn is_digest_anchor_worthy(msg: &Value) -> bool {
    let Some(obj) = msg.as_object() else {
        return false;
    };
    if !extract_text(obj.get("content").unwrap_or(&Value::String(String::new())))
        .trim()
        .is_empty()
    {
        return true;
    }
    obj.get("thinking")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

pub fn prose_message_lines(i: usize, msg: &Value, include_tool_details: bool) -> Vec<String> {
    let mut parts = Vec::new();
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("unknown");
    let content = msg.get("content").unwrap_or(&Value::Null);

    if role == "user" {
        parts.push(format!("── User Message #{} {}", i + 1, "─".repeat(40)));
        let text = extract_text(content);
        if !text.is_empty() {
            parts.push(text);
        }
        if let Some(imgs) = msg
            .get("images")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            parts.push(format!("  [Contains {} image(s)]", imgs.len()));
        }
        if let Some(atts) = msg.get("attachments").and_then(Value::as_array) {
            for att in atts {
                if let Some(obj) = att.as_object() {
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or("unknown");
                    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("media");
                    let status = obj
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    parts.push(format!("  [Attachment: {name} ({kind}, {status})]"));
                }
            }
        }
        if let Some(pdfs) = msg.get("pdfTexts").and_then(Value::as_array) {
            for pdf in pdfs {
                let name = pdf.get("name").and_then(Value::as_str).unwrap_or("unknown");
                if pdf.get("kind").and_then(Value::as_str) == Some("archive") {
                    parts.push(format!("  [Archive: {name}]"));
                    continue;
                }
                let pages = pdf
                    .get("pages")
                    .map(py_str)
                    .unwrap_or_else(|| "?".to_owned());
                parts.push(format!("  [PDF: {name} — {pages} pages]"));
                if include_tool_details {
                    if let Some(pdf_text) = pdf
                        .get("text")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        let clen = char_len(pdf_text);
                        let shown = if clen > 5000 {
                            format!(
                                "{}\n... [truncated, {clen} chars total]",
                                take_chars(pdf_text, 5000)
                            )
                        } else {
                            pdf_text.to_owned()
                        };
                        parts.push(format!("  PDF Content:\n{shown}"));
                    }
                }
            }
        }
    } else if role == "assistant" {
        parts.push(format!(
            "── Assistant Response #{} {}",
            i + 1,
            "─".repeat(36)
        ));
        if py_truthy(content) {
            parts.push(py_str(content));
        }
        if include_tool_details {
            if let Some(thinking) = msg
                .get("thinking")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let clen = char_len(thinking);
                let shown = if clen > 3000 {
                    format!(
                        "{}\n... [thinking truncated, {clen} chars total]",
                        take_chars(thinking, 3000)
                    )
                } else {
                    thinking.to_owned()
                };
                parts.push(format!("\n  [Thinking]: {shown}"));
            }
        }
        if let Some(rounds) = msg
            .get("toolRounds")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            parts.push(format_tool_rounds(rounds, include_tool_details));
        }
    }
    parts.push(String::new());
    parts
}

pub fn clamp_prose(result: &str, max_chars: usize) -> String {
    let clen = char_len(result);
    if clen > max_chars {
        let head_budget = ((max_chars as f64) * 0.6) as usize;
        let tail_budget = ((max_chars as f64) * 0.35) as usize;
        let elided = clen - head_budget - tail_budget;
        format!(
            "{}\n\n... [{} chars elided from the middle of an oversized message \u{2014} this conversation's individual messages are too large to render in full] ...\n\n{}",
            take_chars(result, head_budget),
            format_commas(elided),
            take_tail_chars(result, tail_budget)
        )
    } else {
        result.to_owned()
    }
}

pub fn turn_paging_hint(
    conversation_id: &str,
    first: usize,
    last: usize,
    total: usize,
    page: usize,
) -> String {
    let mut hints = Vec::new();
    if first > 1 {
        hints.push(format!(
            "older: get_conversation(conversation_id=\"{conversation_id}\", before={first})"
        ));
    }
    if last < total {
        let newer_end = last + page;
        if newer_end < total {
            hints.push(format!(
                "newer: get_conversation(conversation_id=\"{conversation_id}\", before={})",
                newer_end + 1
            ));
        } else {
            hints.push(format!(
                "newer: get_conversation(conversation_id=\"{conversation_id}\") (latest)"
            ));
        }
    }
    hints.join("; ")
}

fn grow_around<F>(count: usize, anchor: usize, mut fits: F, cap: Option<usize>) -> (usize, usize)
where
    F: FnMut(usize, usize) -> bool,
{
    if count == 0 {
        return (0, 0);
    }
    let clamped_anchor = anchor.min(count - 1);
    let mut lo = clamped_anchor;
    let mut hi = clamped_anchor + 1;
    let mut open_newer = true;
    let mut open_older = true;
    while (open_newer || open_older) && cap.is_none_or(|c| hi - lo < c) {
        if open_newer {
            if cap.is_some_and(|c| hi - lo >= c) {
                break;
            }
            if hi + 1 > count || !fits(lo, hi + 1) {
                open_newer = false;
            } else {
                hi += 1;
            }
        }
        if open_older {
            if cap.is_some_and(|c| hi - lo >= c) {
                break;
            }
            if lo == 0 || !fits(lo - 1, hi) {
                open_older = false;
            } else {
                lo -= 1;
            }
        }
    }
    (lo, hi)
}

fn clamp_value(v: &Value, budget: usize, max_items: Option<usize>) -> Value {
    match v {
        Value::String(s) => {
            let clen = char_len(s);
            if clen > budget {
                let head = ((budget as f64) * 0.6) as usize;
                let tail = ((budget as f64) * 0.3) as usize;
                let clamped = clen - head - tail;
                Value::String(format!(
                    "{}\n… [{} chars clamped] …\n{}",
                    take_chars(s, head),
                    format_commas(clamped),
                    take_tail_chars(s, tail)
                ))
            } else {
                v.clone()
            }
        }
        Value::Array(arr) => {
            if let Some(mi) = max_items {
                if arr.len() > mi {
                    if mi == 0 {
                        return Value::Array(vec![json!({"omittedItems": arr.len()})]);
                    }
                    let keep_head = (mi / 2).max(1).min(mi);
                    let keep_tail = mi.saturating_sub(keep_head);
                    let omitted = arr
                        .len()
                        .saturating_sub(keep_head)
                        .saturating_sub(keep_tail);
                    let mut out = Vec::with_capacity(keep_head + 1 + keep_tail);
                    for x in &arr[..keep_head] {
                        out.push(clamp_value(x, budget, max_items));
                    }
                    out.push(json!({"omittedItems": omitted}));
                    if keep_tail > 0 {
                        for x in &arr[arr.len() - keep_tail..] {
                            out.push(clamp_value(x, budget, max_items));
                        }
                    }
                    return Value::Array(out);
                }
            }
            Value::Array(
                arr.iter()
                    .map(|x| clamp_value(x, budget, max_items))
                    .collect(),
            )
        }
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, val) in map {
                out.insert(k.clone(), clamp_value(val, budget, max_items));
            }
            Value::Object(out)
        }
        _ => v.clone(),
    }
}

fn parse_pairs(arr: &[Value]) -> Vec<(usize, Value)> {
    arr.iter()
        .filter_map(|item| {
            let pair = item.as_array()?;
            if pair.len() < 2 {
                return None;
            }
            let idx = pair[0].as_u64()? as usize;
            Some((idx, pair[1].clone()))
        })
        .collect()
}

fn render_raw(payload: &Value) -> RpcResult<Value> {
    let row = payload.get("row").unwrap_or(&Value::Null);
    let settings = payload.get("settings").cloned().unwrap_or(json!({}));
    let conversation_id = payload
        .get("conversation_id")
        .and_then(Value::as_str)
        .unwrap_or("");
    let limit = payload
        .get("limit")
        .and_then(as_strict_i64)
        .map(|v| v.max(1) as usize);
    let before = payload.get("before").and_then(as_strict_i64);
    let is_current = payload
        .get("is_current")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_chars = payload
        .get("max_chars")
        .and_then(Value::as_u64)
        .unwrap_or(80000) as usize;
    let transcript_head = payload
        .get("transcript_head")
        .and_then(Value::as_u64)
        .unwrap_or(3) as usize;

    let msg_win = payload.get("message_window").filter(|v| !v.is_null());
    let anchor = payload
        .get("anchor")
        .and_then(Value::as_array)
        .and_then(|a| {
            if a.len() == 2 {
                Some((a[0].as_u64()? as usize, a[1].as_str()?.to_owned()))
            } else {
                None
            }
        });

    let all_msgs: Vec<Value> = payload
        .get("messages")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total = msg_win
        .and_then(|w| w.get("total"))
        .and_then(Value::as_u64)
        .map(|v| v as usize)
        .unwrap_or(all_msgs.len());

    if total == 0 {
        let title = row
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or("(untitled)");
        let msg_count = row
            .get("msg_count")
            .map(py_str)
            .unwrap_or_else(|| "0".into());
        let rev = row.get("rev").map(py_str).unwrap_or_else(|| "0".into());
        return Ok(json!({
            "status": "ok",
            "text": format!("Conversation \"{title}\" [{conversation_id}] exists but has no messages (msg_count column: {msg_count}, rev: {rev}). The record is empty — nothing to page or dump."),
        }));
    }

    let (end, head_block, tail_candidates, reaches_head) = if let Some(mw) = msg_win {
        let end = mw.get("end").and_then(Value::as_u64).unwrap_or(0) as usize;
        let hb = parse_pairs(
            mw.get("head")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        );
        let tc = parse_pairs(
            mw.get("tail")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]),
        );
        let rh = mw
            .get("reaches_head")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        (end, hb, tc, rh)
    } else {
        let end = match before {
            None => total,
            Some(b) => b.saturating_sub(1).clamp(0, total as i64) as usize,
        };
        let head_n = transcript_head.min(end);
        let hb: Vec<(usize, Value)> = (0..head_n).map(|i| (i, all_msgs[i].clone())).collect();
        let tc: Vec<(usize, Value)> = (head_n..end).map(|i| (i, all_msgs[i].clone())).collect();
        (end, hb, tc, true)
    };
    let head_n = head_block.len();

    let title = row
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("(untitled)");

    let make_record = |kept_pairs: &[(usize, Value)],
                       omitted: usize|
     -> (Map<String, Value>, String) {
        let mut rec = Map::new();
        rec.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
        rec.insert(
            "user_id".into(),
            row.get("user_id").cloned().unwrap_or(Value::Null),
        );
        rec.insert("title".into(), Value::String(title.to_owned()));
        rec.insert(
            "created_at".into(),
            row.get("created_at").cloned().unwrap_or(Value::Null),
        );
        rec.insert(
            "updated_at".into(),
            row.get("updated_at").cloned().unwrap_or(Value::Null),
        );
        rec.insert(
            "msg_count".into(),
            row.get("msg_count").cloned().unwrap_or(Value::Null),
        );
        rec.insert("rev".into(), row.get("rev").cloned().unwrap_or(Value::Null));
        rec.insert("messageCount".into(), json!(total));
        rec.insert("truncated".into(), Value::Bool(omitted > 0));
        rec.insert("omitted".into(), json!(omitted));
        rec.insert(
            "messageIndices".into(),
            Value::Array(kept_pairs.iter().map(|(i, _)| json!(i + 1)).collect()),
        );
        rec.insert(
            "messages".into(),
            Value::Array(kept_pairs.iter().map(|(_, m)| m.clone()).collect()),
        );
        rec.insert("settings".into(), settings.clone());
        let dump = serde_json::to_string_pretty(&Value::Object(rec.clone())).unwrap_or_default();
        (rec, dump)
    };

    let budget = max_chars.saturating_sub(2048);
    let mut tail_cap = end.saturating_sub(head_n);
    if let Some(lim) = limit {
        tail_cap = tail_cap.min(lim);
    }
    let mut tail: Vec<(usize, Value)> = Vec::new();
    let mut record_opt: Option<(Map<String, Value>, String)> = None;
    let mut stopped_for_budget = false;

    if let Some((anchor_seq, _)) = &anchor {
        if let Some(pos) = tail_candidates.iter().position(|(i, _)| i == anchor_seq) {
            let mut last_fitted: Option<(usize, usize, Map<String, Value>, String)> = None;
            let (low, high) = grow_around(
                tail_candidates.len(),
                pos,
                |lo, hi| {
                    let slice = &tail_candidates[lo..hi];
                    let (rec, d) = make_record(slice, total.saturating_sub(hi - lo));
                    let ok = char_len(&d) <= budget;
                    if ok {
                        last_fitted = Some((lo, hi, rec, d));
                    }
                    ok
                },
                limit,
            );
            tail = tail_candidates[low..high].to_vec();
            if let Some((fl, fh, rec, d)) = last_fitted {
                if fl == low && fh == high {
                    record_opt = Some((rec, d));
                }
            }
            if record_opt.is_none() {
                record_opt = Some(make_record(&tail, total.saturating_sub(tail.len())));
            }
        }
    } else {
        for (i, message) in tail_candidates.iter().rev() {
            if tail.len() >= tail_cap {
                break;
            }
            let mut cand = Vec::with_capacity(tail.len() + 1);
            cand.push((*i, message.clone()));
            cand.extend(tail.iter().cloned());
            let mut combined = Vec::with_capacity(head_block.len() + cand.len());
            combined.extend(head_block.iter().cloned());
            combined.extend(cand.iter().cloned());
            let omitted_cand = end.saturating_sub(head_n).saturating_sub(cand.len());
            let (rec, d) = make_record(&combined, omitted_cand);
            if char_len(&d) > budget && !tail.is_empty() {
                stopped_for_budget = true;
                break;
            }
            tail = cand;
            record_opt = Some((rec, d));
        }
    }

    let (mut record, mut dump) = record_opt.unwrap_or_else(|| {
        tail.clear();
        make_record(&head_block, 0)
    });
    let omitted = end.saturating_sub(head_n).saturating_sub(tail.len());
    if msg_win.is_some()
        && limit.is_none()
        && !reaches_head
        && !stopped_for_budget
        && char_len(&dump) <= budget
    {
        return Ok(json!({"status": "needs_full"}));
    }

    let msg_count_str = row
        .get("msg_count")
        .map(py_str)
        .unwrap_or_else(|| "0".into());
    let rev_str = row.get("rev").map(py_str).unwrap_or_else(|| "0".into());
    let delivered_len = record
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    let mut header_lines = vec![
        "═".repeat(60),
        format!("Raw Conversation Record: \"{title}\""),
        format!("   ID: {conversation_id}"),
    ];
    if is_current {
        header_lines.push(format!("   {CURRENT_CONVERSATION_NOTE}"));
    }
    header_lines.push(format!(
        "   DELIVERED {delivered_len} of {total} messages  (msg_count column: {msg_count_str}, rev: {rev_str})"
    ));
    if let Some((anchor_seq, anchor_tid)) = &anchor {
        if !tail.is_empty() {
            let first = tail[0].0 + 1;
            let last = tail[tail.len() - 1].0 + 1;
            header_lines.push(format!(
                "   AROUND Turn {anchor_tid} (message #{}): delivered #{first}–#{last}",
                anchor_seq + 1
            ));
            let hint = turn_paging_hint(conversation_id, first, last, total, tail.len());
            if !hint.is_empty() {
                header_lines.push(format!("   … neighbouring pages — {hint}"));
            }
        }
    } else if omitted > 0 {
        let oldest_tail_1based = end.saturating_sub(tail.len()) + 1;
        header_lines.push(format!(
            "   … {omitted} earlier message(s) not delivered — page back with before={oldest_tail_1based}; widen the window with limit=N"
        ));
    }
    header_lines.push("═".repeat(60));
    let mut header = format!("{}\n", header_lines.join("\n"));

    if char_len(&dump) > max_chars {
        let full_record_dump = dump.clone();
        let original = record
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut clamp_budget = 1000.max((max_chars / original.len().max(1)) / 2);
        let mut items_cap = 12usize;
        let mut fitted_clamped = false;
        for _ in 0..8 {
            let clamped_msgs: Vec<Value> = original
                .iter()
                .map(|m| clamp_value(m, clamp_budget, Some(items_cap)))
                .collect();
            record.insert("messages".into(), Value::Array(clamped_msgs));
            record.insert("truncated".into(), Value::Bool(true));
            record.insert("fieldsClamped".into(), Value::Bool(true));
            dump = serde_json::to_string_pretty(&Value::Object(record.clone())).unwrap_or_default();
            if char_len(&dump) <= max_chars {
                fitted_clamped = true;
                break;
            }
            clamp_budget = 200.max(clamp_budget / 2);
            items_cap = 2.max(items_cap / 2);
        }
        let mut reduced_warn = false;
        if !fitted_clamped {
            reduced_warn = true;
            let final_msgs = match original.last() {
                Some(m) => vec![clamp_value(m, 400, Some(2))],
                None => Vec::new(),
            };
            let new_len = final_msgs.len();
            record.insert("messages".into(), Value::Array(final_msgs));
            if let Some(Value::Array(indices)) = record.get("messageIndices").cloned() {
                let tail_idx = indices.last().cloned().into_iter().collect();
                record.insert("messageIndices".into(), Value::Array(tail_idx));
            }
            record.insert("omitted".into(), json!(total.saturating_sub(new_len)));
            record.insert("reducedToFinalMessage".into(), Value::Bool(true));
            dump = serde_json::to_string_pretty(&Value::Object(record.clone())).unwrap_or_default();
            if char_len(&dump) > max_chars {
                record.insert("messages".into(), Value::Array(Vec::new()));
                record.insert("messagesDropped".into(), Value::Bool(true));
                dump = serde_json::to_string_pretty(&Value::Object(record.clone()))
                    .unwrap_or_default();
            }
        }
        if record.get("fieldsClamped") == Some(&Value::Bool(true))
            || record.get("reducedToFinalMessage") == Some(&Value::Bool(true))
        {
            let border = format!("{}\n", "═".repeat(60));
            let note = "   CLAMPED: fields were cut to fit the budget (see fieldsClamped/reducedToFinalMessage)\n";
            if let Some(idx) = header.rfind(&border) {
                header = format!("{}{note}{}", &header[..idx], &header[idx..]);
            } else {
                header.push_str(note);
            }
        }
        let model_text = format!("{header}```json\n{dump}\n```");
        let canonical_text = format!("{header}```json\n{full_record_dump}\n```");
        return Ok(json!({
            "status": "clamped",
            "text": model_text,
            "canonical_text": canonical_text,
            "reduced_warn": reduced_warn,
            "dump_len": char_len(&dump),
        }));
    }

    Ok(json!({
        "status": "ok",
        "text": format!("{header}```json\n{dump}\n```"),
    }))
}

fn export_message_markdown(
    index: usize,
    message: &Value,
    include_tool_details: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    let role = message
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let content = message.get("content").unwrap_or(&Value::Null);

    if role == "user" {
        lines.push(format!("## User Message #{}", index + 1));
        lines.push(String::new());
        let text = extract_text(content);
        if !text.is_empty() {
            lines.push(text);
            lines.push(String::new());
        }
        if let Some(imgs) = message
            .get("images")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            lines.push(format!("_[Contains {} image(s)]_", imgs.len()));
            lines.push(String::new());
        }
        if let Some(atts) = message.get("attachments").and_then(Value::as_array) {
            for att in atts {
                if let Some(obj) = att.as_object() {
                    let name = obj.get("name").and_then(Value::as_str).unwrap_or("unknown");
                    let kind = obj.get("kind").and_then(Value::as_str).unwrap_or("media");
                    let status = obj
                        .get("status")
                        .and_then(Value::as_str)
                        .unwrap_or("unknown");
                    lines.push(format!("_[Attachment: {name} ({kind}, {status})]_"));
                    lines.push(String::new());
                }
            }
        }
        if let Some(pdfs) = message.get("pdfTexts").and_then(Value::as_array) {
            for pdf in pdfs {
                let name = pdf.get("name").and_then(Value::as_str).unwrap_or("unknown");
                if pdf.get("kind").and_then(Value::as_str) == Some("archive") {
                    lines.push(format!("_[Archive: {name}]_"));
                    lines.push(String::new());
                    continue;
                }
                let pages = pdf
                    .get("pages")
                    .map(py_str)
                    .unwrap_or_else(|| "?".to_owned());
                lines.push(format!("_[PDF: {name} — {pages} pages]_"));
                lines.push(String::new());
                if include_tool_details {
                    if let Some(t) = pdf.get("text").filter(|v| py_truthy(v)) {
                        lines.push("```text".to_owned());
                        lines.push(py_str(t));
                        lines.push("```".to_owned());
                        lines.push(String::new());
                    }
                }
            }
        }
        return lines;
    }

    if role == "assistant" {
        lines.push(format!("## Assistant Response #{}", index + 1));
        lines.push(String::new());
        if py_truthy(content) {
            lines.push(py_str(content));
            lines.push(String::new());
        }
        if include_tool_details {
            if let Some(t) = message.get("thinking").filter(|v| py_truthy(v)) {
                lines.push("<details><summary>Thinking</summary>".to_owned());
                lines.push(String::new());
                lines.push(py_str(t));
                lines.push(String::new());
                lines.push("</details>".to_owned());
                lines.push(String::new());
            }
        }
        if let Some(rounds) = message
            .get("toolRounds")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
        {
            lines.push(format_tool_rounds(rounds, include_tool_details));
            lines.push(String::new());
        }
        return lines;
    }

    let mut role_chars = role.chars();
    let titled = match role_chars.next() {
        Some(first) => format!(
            "{}{}",
            first.to_uppercase(),
            role_chars.as_str().to_lowercase()
        ),
        None => String::new(),
    };
    lines.push(format!("## {titled} Message #{}", index + 1));
    lines.push(String::new());
    let text = extract_text(content);
    if !text.is_empty() {
        lines.push(text);
        lines.push(String::new());
    }
    lines
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "convref_extract_text" => Ok(Value::String(extract_text(
            payload.get("content").unwrap_or(&Value::Null),
        ))),
        "convref_truncate" => {
            let text = py_str(payload.get("text").unwrap_or(&Value::String(String::new())));
            let max_len = payload
                .get("max_len")
                .and_then(Value::as_u64)
                .unwrap_or(120) as usize;
            Ok(Value::String(truncate(&text, max_len)))
        }
        "convref_extract_result_text" => Ok(Value::String(extract_result_text(
            payload.get("result").unwrap_or(&Value::Null),
        ))),
        "convref_format_tool_rounds" => {
            let rounds = payload
                .get("rounds")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let inc = payload
                .get("include_details")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(Value::String(format_tool_rounds(rounds, inc)))
        }
        "convref_digest_tool_desc" => {
            Ok(digest_tool_desc(payload.get("rnd").unwrap_or(&Value::Null)).unwrap_or(Value::Null))
        }
        "convref_msg_fallback_text" => Ok(Value::String(msg_fallback_text(
            payload.get("msg").unwrap_or(&Value::Null),
        ))),
        "convref_is_digest_anchor_worthy" => Ok(Value::Bool(is_digest_anchor_worthy(
            payload.get("message").unwrap_or(&Value::Null),
        ))),
        "convref_select_message_window" => {
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let head = payload.get("head").and_then(Value::as_u64).unwrap_or(3) as usize;
            let tail = payload.get("tail").and_then(Value::as_u64).unwrap_or(60) as usize;
            let before = payload.get("before").and_then(as_strict_i64);
            let total = messages.len();
            let end = match before {
                None => total,
                Some(b) => b.clamp(0, total as i64) as usize,
            };
            if end <= head.saturating_add(tail) {
                let kept: Vec<Value> = (0..end).map(|i| json!([i, messages[i]])).collect();
                return Ok(json!({"kept": kept, "omitted": 0, "total": total}));
            }
            let tail_start = end - tail;
            let mut kept: Vec<Value> = (0..head).map(|i| json!([i, messages[i]])).collect();
            for (i, m) in messages.iter().enumerate().take(end).skip(tail_start) {
                kept.push(json!([i, m]));
            }
            Ok(json!({
                "kept": kept,
                "omitted": tail_start - head,
                "total": total,
            }))
        }
        "convref_select_digest_message_window" => {
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let head = payload.get("head").and_then(Value::as_u64).unwrap_or(3) as usize;
            let tail = payload.get("tail").and_then(Value::as_u64).unwrap_or(100) as usize;
            let total = messages.len();
            let last_content = (0..total)
                .rev()
                .find(|&i| is_digest_anchor_worthy(&messages[i]));
            let tail_end_i: i64 = match last_content {
                Some(idx) => idx as i64,
                None => (total as i64) - 1,
            };
            let trailing_dropped = ((total as i64) - 1) - tail_end_i;
            let (kept, omitted) = if tail_end_i < 0 {
                (Vec::new(), 0usize)
            } else {
                let tail_end = tail_end_i as usize;
                if tail_end < head.saturating_add(tail) {
                    let k = (0..=tail_end).map(|i| json!([i, messages[i]])).collect();
                    (k, 0)
                } else {
                    let tail_start = tail_end + 1 - tail;
                    let mut k: Vec<Value> = (0..head).map(|i| json!([i, messages[i]])).collect();
                    for (i, m) in messages
                        .iter()
                        .enumerate()
                        .take(tail_end + 1)
                        .skip(tail_start)
                    {
                        k.push(json!([i, m]));
                    }
                    (k, tail_start - head)
                }
            };
            Ok(json!({
                "kept": kept,
                "total": total,
                "omitted": omitted,
                "trailing_dropped": trailing_dropped,
            }))
        }
        "convref_prose_message_lines" => {
            let i = payload.get("i").and_then(Value::as_u64).unwrap_or(0) as usize;
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            let inc = payload
                .get("include_tool_details")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            Ok(json!(prose_message_lines(i, msg, inc)))
        }
        "convref_clamp_prose" => {
            let res = payload.get("result").and_then(Value::as_str).unwrap_or("");
            let max_chars = payload
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(80000) as usize;
            Ok(Value::String(clamp_prose(res, max_chars)))
        }
        "convref_render_prose" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("(untitled)");
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_current = payload
                .get("is_current")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let preset = payload
                .get("settings")
                .and_then(Value::as_object)
                .and_then(|s| s.get("preset"))
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty());
            let kept = parse_pairs(
                payload
                    .get("kept")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let omitted = payload.get("omitted").and_then(Value::as_u64).unwrap_or(0) as usize;
            let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
            let inc = payload
                .get("include_tool_details")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let max_chars = payload
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(80000) as usize;
            let transcript_head = payload
                .get("transcript_head")
                .and_then(Value::as_u64)
                .unwrap_or(3) as usize;

            if total == 0 {
                return Ok(Value::String(format!(
                    "Conversation '{title}' [{conv_id}] exists but has no messages."
                )));
            }
            let mut parts = vec![
                "═".repeat(60),
                format!("Referenced Conversation: \"{title}\""),
                format!("   ID: {conv_id}"),
            ];
            if is_current {
                parts.push(format!("   {CURRENT_CONVERSATION_NOTE}"));
            }
            if let Some(p) = preset {
                parts.push(format!("   Model preset: {p}"));
            }
            parts.push(format!("   Messages: {total}"));
            if omitted > 0 || kept.len() < total {
                let mut shown_nums = Vec::new();
                if let Some((first_i, _)) = kept.first() {
                    shown_nums.push((first_i + 1).to_string());
                }
                if let Some((last_i, _)) = kept.last() {
                    shown_nums.push((last_i + 1).to_string());
                }
                parts.push(format!(
                    "   Showing {} of {total} (around #{})",
                    kept.len(),
                    shown_nums.join(", ")
                ));
            }
            parts.push("═".repeat(60));
            parts.push(String::new());

            let mut prev_idx: Option<usize> = None;
            for (i, msg) in &kept {
                if let Some(p) = prev_idx {
                    if *i > p + 1 {
                        parts.push(format!(
                            "… [{} message(s) omitted — re-read with before={} to see them] …",
                            i - p - 1,
                            i + 1
                        ));
                        parts.push(String::new());
                    }
                }
                prev_idx = Some(*i);
                parts.extend(prose_message_lines(*i, msg, inc));
            }
            if let Some((last_idx, _)) = kept.last().filter(|_| omitted > 0) {
                let oldest_shown =
                    (*last_idx as i64) + 1 - (kept.len() as i64) + (transcript_head as i64);
                parts.push(String::new());
                parts.push(format!(
                    "[{omitted} earlier message(s) not shown. Re-read with before={} to page backwards.]",
                    oldest_shown.max(1)
                ));
            }
            let joined = parts.join("\n").trim_end().to_owned();
            Ok(Value::String(clamp_prose(&joined, max_chars)))
        }
        "convref_render_anchored_prose" => {
            let title = payload
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("(untitled)");
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let is_current = payload
                .get("is_current")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
            let anchor_seq = payload
                .get("anchor_sequence")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let anchor_pos = payload
                .get("anchor_pos")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
            let pairs = parse_pairs(
                payload
                    .get("pairs")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let limit = payload
                .get("limit")
                .and_then(as_strict_i64)
                .map(|v| v.max(1) as usize);
            let inc = payload
                .get("include_tool_details")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let max_chars = payload
                .get("max_chars")
                .and_then(Value::as_u64)
                .unwrap_or(80000) as usize;

            let blocks: Vec<String> = pairs
                .iter()
                .map(|(i, m)| prose_message_lines(*i, m, inc).join("\n"))
                .collect();
            let block_lens: Vec<usize> = blocks.iter().map(|b| char_len(b) + 1).collect();
            let budget = max_chars.saturating_sub(2048);
            let (lo, hi) = grow_around(
                blocks.len(),
                anchor_pos,
                |low, high| block_lens[low..high].iter().sum::<usize>() <= budget,
                limit,
            );
            let mut header = vec![
                "═".repeat(60),
                format!("Referenced Conversation: \"{title}\""),
                format!("   ID: {conv_id}"),
            ];
            if is_current {
                header.push(format!("   {CURRENT_CONVERSATION_NOTE}"));
            }
            header.push(format!("   Messages: {total}"));
            if pairs.is_empty() || lo >= hi {
                header.push(format!(
                    "   Showing 0 of {total} around Turn {turn_id} (message #{})",
                    anchor_seq + 1
                ));
                header.push("═".repeat(60));
                let result = header.join("\n").trim_end().to_owned();
                return Ok(Value::String(clamp_prose(&result, max_chars)));
            }
            let first = pairs[lo].0 + 1;
            let last = pairs[hi - 1].0 + 1;
            header.push(format!(
                "   Showing #{first}–#{last} of {total} around Turn {turn_id} (message #{})",
                anchor_seq + 1
            ));
            header.push("═".repeat(60));
            header.push(String::new());
            let mut combined = header;
            combined.extend(blocks[lo..hi].iter().cloned());
            let mut result = combined.join("\n").trim_end().to_owned();
            let hint = turn_paging_hint(conv_id, first, last, total, hi - lo);
            if !hint.is_empty() {
                result.push_str(&format!("\n\n[Neighbouring pages — {hint}.]"));
            }
            Ok(Value::String(clamp_prose(&result, max_chars)))
        }
        "convref_unanchored_turn_error" => {
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let turn_id = payload.get("turn_id").and_then(Value::as_str).unwrap_or("");
            let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0);
            let turn_status_tool = payload
                .get("turn_status_tool")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let status = if turn_status_tool {
                format!(
                    " Read its execution state with get_conversation_status(conversation_id=\"{conv_id}\", turn_id=\"{turn_id}\")."
                )
            } else {
                String::new()
            };
            if let Some(exc_type) = payload.get("exc_type").and_then(Value::as_str) {
                return Ok(Value::String(format!(
                    "Error: Turn '{turn_id}' has no message in the main transcript of conversation '{conv_id}' ({total} messages), and its record could not be read ({exc_type}).{status} Page the transcript with before=N."
                )));
            }
            let turn = payload.get("turn").unwrap_or(&Value::Null);
            if turn.is_null() {
                return Ok(Value::String(format!(
                    "Error: conversation '{conv_id}' has no Turn '{turn_id}' ({total} messages). The ID belongs to another conversation, or the Turn was deleted: a manual compaction deletes old Turns and folds their text into a summary, and regenerate deletes the later Turns of its lane. Page the transcript with before=N."
                )));
            }
            let lane = turn.get("laneId").and_then(Value::as_str).unwrap_or("");
            if lane != "main" {
                let lane_hint = if turn_status_tool {
                    format!(
                        " List that lane with get_conversation_status(conversation_id=\"{conv_id}\", lane_id=\"{lane}\")."
                    )
                } else {
                    String::new()
                };
                return Ok(Value::String(format!(
                    "Error: Turn '{turn_id}' of conversation '{conv_id}' is on lane '{lane}', not the main transcript, which is all get_conversation pages.{status}{lane_hint}"
                )));
            }
            let st_val = turn
                .get("status")
                .map(py_str)
                .unwrap_or_else(|| "None".into());
            let kd_val = turn
                .get("kind")
                .map(py_str)
                .unwrap_or_else(|| "None".into());
            Ok(Value::String(format!(
                "Error: Turn '{turn_id}' of conversation '{conv_id}' is a main-lane Turn (status {st_val}, kind {kd_val}) with no message of its own in the transcript: it has produced no output yet, or its output was not recorded as a message.{status} Page the transcript with before=N for its neighbours."
            )))
        }
        "convref_turn_paging_hint" => {
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let first = payload.get("first").and_then(Value::as_u64).unwrap_or(1) as usize;
            let last = payload.get("last").and_then(Value::as_u64).unwrap_or(1) as usize;
            let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
            let page = payload.get("page").and_then(Value::as_u64).unwrap_or(1) as usize;
            Ok(Value::String(turn_paging_hint(
                conv_id, first, last, total, page,
            )))
        }
        "convref_build_digest" => {
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let row = payload.get("row").unwrap_or(&Value::Null);
            let settings = payload.get("settings").unwrap_or(&Value::Null);
            let kept = parse_pairs(
                payload
                    .get("kept")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0);
            let omitted = payload.get("omitted").and_then(Value::as_u64).unwrap_or(0);
            let trailing_dropped = payload
                .get("trailing_dropped")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let raw = payload.get("raw").and_then(Value::as_bool).unwrap_or(false);
            let preview_cap = payload
                .get("preview_cap")
                .and_then(Value::as_u64)
                .unwrap_or(750) as usize;
            let full_cap = payload
                .get("full_cap")
                .and_then(Value::as_u64)
                .unwrap_or(8000) as usize;

            let mut rows = Vec::new();
            let mut inserted_marker = false;
            let mut prev_idx: Option<usize> = None;
            for (i, msg) in kept {
                let Some(obj) = msg.as_object() else {
                    continue;
                };
                if omitted > 0 && !inserted_marker {
                    if let Some(p) = prev_idx {
                        if i > p + 1 {
                            rows.push(json!({"omitted": omitted}));
                            inserted_marker = true;
                        }
                    }
                }
                let role = obj.get("role").and_then(Value::as_str).unwrap_or("unknown");
                let mut full_text =
                    extract_text(obj.get("content").unwrap_or(&Value::String(String::new())));
                let mut is_fallback = false;
                if full_text.trim().is_empty() {
                    let fb = msg_fallback_text(&msg);
                    if !fb.is_empty() {
                        full_text = fb;
                        is_fallback = true;
                    }
                }
                let collapsed = full_text.split_whitespace().collect::<Vec<_>>().join(" ");
                let preview = if char_len(&collapsed) > preview_cap {
                    format!("{}…", take_chars(&collapsed, preview_cap))
                } else {
                    collapsed
                };
                let mut entry = Map::new();
                entry.insert("index".into(), json!(i + 1));
                entry.insert("role".into(), Value::String(role.to_owned()));
                entry.insert("text".into(), Value::String(preview.clone()));
                if is_fallback {
                    entry.insert("textFallback".into(), Value::Bool(true));
                }
                let trimmed_full = full_text.trim();
                let full = if char_len(trimmed_full) > full_cap {
                    format!("{}…", take_chars(trimmed_full, full_cap))
                } else {
                    trimmed_full.to_owned()
                };
                if !full.is_empty() && full != preview {
                    entry.insert("full".into(), Value::String(full));
                }
                let ts_v = obj
                    .get("timestamp")
                    .filter(|v| py_truthy(v))
                    .or_else(|| obj.get("ts"));
                if let Some(Value::Number(n)) = ts_v {
                    if let Some(f) = n.as_f64() {
                        if f > 0.0 {
                            entry.insert("ts".into(), json!(f as i64));
                        }
                    }
                }
                if let Some(imgs) = obj
                    .get("images")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    entry.insert("images".into(), json!(imgs.len()));
                }
                if let Some(pdfs) = obj
                    .get("pdfTexts")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    entry.insert("pdfs".into(), json!(pdfs.len()));
                }
                if let Some(atts) = obj
                    .get("attachments")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
                {
                    entry.insert("attachments".into(), json!(atts.len()));
                }
                if role == "assistant" {
                    if let Some(rounds) = obj.get("toolRounds").and_then(Value::as_array) {
                        let tools: Vec<Value> =
                            rounds.iter().filter_map(digest_tool_desc).collect();
                        if !tools.is_empty() {
                            entry.insert("tools".into(), Value::Array(tools));
                        }
                    }
                }
                if raw {
                    if let Some(mdl) = obj
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        entry.insert("model".into(), Value::String(mdl.to_owned()));
                    }
                    let fr_direct = obj
                        .get("finishReason")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty());
                    let fr = fr_direct.or_else(|| {
                        obj.get("_turnSettlement")
                            .and_then(Value::as_object)
                            .and_then(|s| s.get("providerFinishReason"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    });
                    if let Some(f) = fr {
                        entry.insert("finishReason".into(), Value::String(f.to_owned()));
                    }
                    if let Some(tid) = obj
                        .get("_turnId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        entry.insert("turnId".into(), Value::String(tid.to_owned()));
                    }
                    if let Some(usage) = obj.get("usage").and_then(Value::as_object) {
                        let mut u = Map::new();
                        if let Some(Value::Number(n)) = usage.get("input_tokens") {
                            if let Some(f) = n.as_f64() {
                                u.insert("in".into(), json!(f as i64));
                            }
                        }
                        if let Some(Value::Number(n)) = usage.get("output_tokens") {
                            if let Some(f) = n.as_f64() {
                                u.insert("out".into(), json!(f as i64));
                            }
                        }
                        if !u.is_empty() {
                            entry.insert("usage".into(), Value::Object(u));
                        }
                    }
                }
                rows.push(Value::Object(entry));
                prev_idx = Some(i);
            }

            let title = row
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("(untitled)");
            let preset = settings.get("preset").and_then(Value::as_str).unwrap_or("");
            let created_at = row
                .get("created_at")
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or(json!(0));
            let updated_at = row
                .get("updated_at")
                .filter(|v| py_truthy(v))
                .cloned()
                .unwrap_or(json!(0));

            let mut out = Map::new();
            out.insert("convId".into(), Value::String(conv_id.to_owned()));
            out.insert("title".into(), Value::String(title.to_owned()));
            out.insert("preset".into(), Value::String(preset.to_owned()));
            out.insert("msgCount".into(), json!(total));
            out.insert("createdAt".into(), created_at);
            out.insert("updatedAt".into(), updated_at);
            out.insert("messages".into(), Value::Array(rows));
            out.insert(
                "truncated".into(),
                Value::Bool(omitted > 0 || trailing_dropped > 0),
            );
            out.insert("omitted".into(), json!(omitted));
            out.insert("trailingDropped".into(), json!(trailing_dropped));
            if raw {
                out.insert("raw".into(), Value::Bool(true));
                if let Some(Value::Number(n)) = row.get("rev") {
                    if let Some(f) = n.as_f64() {
                        out.insert("rev".into(), json!(f as i64));
                    }
                }
            }
            Ok(Value::Object(out))
        }
        "convref_clamp_message_fields" => {
            let msg = payload.get("msg").unwrap_or(&Value::Null);
            if !msg.is_object() {
                return Ok(msg.clone());
            }
            let budget = payload
                .get("budget")
                .and_then(Value::as_u64)
                .unwrap_or(1000) as usize;
            let max_items = payload
                .get("max_items")
                .and_then(Value::as_u64)
                .map(|v| v as usize);
            Ok(clamp_value(msg, budget, max_items))
        }
        "convref_render_raw" => render_raw(payload),
        "convref_validate_export_page" => {
            let snap = payload.get("snapshot").unwrap_or(&Value::Null);
            if snap.is_null() {
                return Err(RpcError::custom(
                    "TranscriptExportError",
                    "conversation_missing",
                ));
            }
            let page = snap
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    RpcError::custom("TranscriptExportError", "conversation_messages_malformed")
                })?;
            let page_rev = snap.get("rev").and_then(as_strict_i64).ok_or_else(|| {
                RpcError::custom("TranscriptExportError", "conversation_revision_malformed")
            })?;
            let page_total = snap
                .get("msg_count")
                .and_then(as_strict_i64)
                .ok_or_else(|| {
                    RpcError::custom("TranscriptExportError", "conversation_count_malformed")
                })?;
            let prev_rev = payload.get("revision").and_then(as_strict_i64);
            let prev_total = payload.get("total").and_then(as_strict_i64);
            let before = payload.get("before").and_then(as_strict_i64);
            let page_size = payload
                .get("page_size")
                .and_then(as_strict_i64)
                .unwrap_or(200);
            let max_messages = payload
                .get("max_messages")
                .and_then(as_strict_i64)
                .unwrap_or(100_000);

            let (revision, total) = if let (Some(pr), Some(pt)) = (prev_rev, prev_total) {
                if page_rev != pr || page_total != pt {
                    return Err(RpcError::custom(
                        "TranscriptExportError",
                        "conversation_changed_during_export",
                    ));
                }
                (pr, pt)
            } else {
                if page_total < 0 {
                    return Err(RpcError::custom(
                        "TranscriptExportError",
                        "conversation_count_malformed",
                    ));
                }
                if page_total > max_messages {
                    return Err(RpcError::custom(
                        "TranscriptExportError",
                        "conversation_too_large",
                    ));
                }
                (page_rev, page_total)
            };

            let remaining_before = before.unwrap_or(total);
            let expected = page_size.min(remaining_before);
            if (page.len() as i64) != expected {
                return Err(RpcError::custom(
                    "TranscriptExportError",
                    "conversation_export_incomplete",
                ));
            }
            let next_before = remaining_before - (page.len() as i64);
            let done = page.is_empty() || next_before <= 0;
            let title = snap.get("title").and_then(Value::as_str).unwrap_or("");
            Ok(json!({
                "revision": revision,
                "total": total,
                "title": title,
                "next_before": next_before,
                "done": done,
            }))
        }
        "convref_render_full_transcript" => {
            let conv_id = payload
                .get("conversation_id")
                .and_then(Value::as_str)
                .unwrap_or("");
            let messages = payload
                .get("messages")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    RpcError::custom("TranscriptExportError", "conversation_messages_malformed")
                })?;
            let inc = payload
                .get("include_tool_details")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let mut lines = vec![
                format!("# {conv_id}"),
                String::new(),
                format!(
                    "_Exported from Tofu · conversation `{conv_id}` · {} message(s)._",
                    messages.len()
                ),
                String::new(),
            ];
            for (index, message) in messages.iter().enumerate() {
                if !message.is_object() {
                    return Err(RpcError::custom(
                        "TranscriptExportError",
                        "conversation_message_malformed",
                    ));
                }
                lines.extend(export_message_markdown(index, message, inc));
                lines.push("---".to_owned());
                lines.push(String::new());
            }
            let text = format!("{}\n", lines.join("\n").trim_end());
            Ok(json!({"text": text, "count": messages.len()}))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown conv_ref detail op: {op}"
        ))),
    }
}
