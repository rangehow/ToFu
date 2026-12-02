//! Conversation transcript extraction, single-pass day summarization,
//! LLM digest prompt construction, and stream/todo post-processing.

use crate::daily_report::llm::pick_persona;
use crate::daily_report::prompts::{apply_todo_tool_override, todo_tool_defaults_map, QUOTES};
use crate::daily_report::todos::{fuzzy_todo_match, is_truthy};
use crate::error::StudioResult;
use crate::util::char_prefix;
use indexmap::IndexSet;
use serde_json::{json, Map, Value};
use uuid::Uuid;

pub const TRANSCRIPT_CHARACTER_BUDGET: usize = 800;
pub const TRANSCRIPT_PREFIX_TURN_LIMIT: usize = 128;

fn short_id(prefix: &str, n: usize) -> String {
    let hex = Uuid::new_v4().simple().to_string();
    let take = n.min(hex.len());
    format!("{prefix}{}", &hex[..take])
}

fn pick_quote() -> &'static str {
    let idx = (Uuid::new_v4().as_bytes()[0] as usize) % QUOTES.len();
    QUOTES[idx]
}

/// Safely coerce a JSON timestamp value (int/float/numeric str/bool/null) to i64.
pub fn safe_int_ts(value: Option<&Value>, fallback: i64) -> i64 {
    match value {
        None | Some(Value::Null) => fallback,
        Some(Value::Bool(b)) => {
            if *b {
                1
            } else {
                0
            }
        }
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(fallback)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    fallback
                }
            } else {
                fallback
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(fallback),
        _ => fallback,
    }
}

fn value_to_py_str(val: Option<&Value>) -> String {
    match val {
        None => String::new(),
        Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(other) => other.to_string(),
    }
}

fn message_text(message: &Map<String, Value>) -> String {
    match message.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => {
            let mut out = String::new();
            for (idx, part) in parts.iter().enumerate() {
                if idx > 0 {
                    out.push(' ');
                }
                match part {
                    Value::String(s) => out.push_str(s),
                    Value::Object(m) => {
                        if let Some(t) = m.get("text").and_then(Value::as_str) {
                            out.push_str(t);
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => String::new(),
    }
}

fn message_tool_names(message: &Map<String, Value>) -> Vec<String> {
    let mut tool_names = Vec::new();
    let Some(Value::Array(tool_rounds)) = message.get("toolRounds") else {
        return tool_names;
    };
    for tr in tool_rounds {
        let Some(tr_obj) = tr.as_object() else {
            continue;
        };
        let calls = tr_obj
            .get("calls")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .or_else(|| {
                tr_obj
                    .get("toolCalls")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty())
            });
        let Some(calls) = calls else {
            continue;
        };
        for call in calls {
            let Some(call_obj) = call.as_object() else {
                continue;
            };
            let mut tool_name = call_obj
                .get("function")
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if tool_name.is_empty() {
                tool_name = call_obj.get("name").and_then(Value::as_str).unwrap_or("");
            }
            if !tool_name.is_empty() {
                tool_names.push(tool_name.to_owned());
            }
        }
    }
    tool_names
}

fn transcript_turn(message: &Map<String, Value>, tool_names: Option<&[String]>) -> Option<Value> {
    let role = message.get("role").and_then(Value::as_str).unwrap_or("");
    let content = message_text(message);
    if role == "user" && !content.trim().is_empty() {
        return Some(json!({
            "role": "USER",
            "text": content,
        }));
    }
    if role == "assistant" {
        let tools: Vec<String> = match tool_names {
            Some(ts) => ts.iter().take(6).cloned().collect(),
            None => message_tool_names(message).into_iter().take(6).collect(),
        };
        return Some(json!({
            "role": "ASSISTANT",
            "text": content,
            "tools": tools,
        }));
    }
    None
}

fn collapse_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_nl = false;
    for ch in s.chars() {
        if ch == '\n' {
            if !in_nl {
                out.push(' ');
                in_nl = true;
            }
        } else {
            in_nl = false;
            out.push(ch);
        }
    }
    out
}

pub fn render_transcript_turns(turns: &[Value], total_turn_count: Option<usize>) -> String {
    if turns.is_empty() {
        return String::new();
    }
    let total = total_turn_count.unwrap_or(turns.len());
    let recent_threshold = total.saturating_sub(3);
    let mut result = String::new();
    let mut result_chars = 0usize;

    for (index, turn) in turns.iter().enumerate() {
        let Some(turn_obj) = turn.as_object() else {
            continue;
        };
        let is_first = index == 0;
        let is_recent_edge = index >= recent_threshold;
        let limit = if is_first || is_recent_edge { 250 } else { 60 };

        let text = turn_obj.get("text").and_then(Value::as_str).unwrap_or("");
        let role = turn_obj.get("role").and_then(Value::as_str).unwrap_or("");
        let collapsed = collapse_newlines(text);
        let snippet = char_prefix(&collapsed, limit);
        let ellipsis = if text.chars().count() > limit {
            "…"
        } else {
            ""
        };
        let line = format!("{role}: {snippet}{ellipsis}\n");
        result_chars += line.chars().count();
        result.push_str(&line);

        if let Some(Value::Array(tools)) = turn_obj.get("tools") {
            if !tools.is_empty() {
                let joined: Vec<&str> = tools.iter().take(6).filter_map(Value::as_str).collect();
                let tline = format!("[tools: {}]\n", joined.join(", "));
                result_chars += tline.chars().count();
                result.push_str(&tline);
            }
        }

        if result_chars > TRANSCRIPT_CHARACTER_BUDGET {
            break;
        }
    }
    result.trim().to_owned()
}

pub fn collect_transcript_turns(
    msgs: &[Value],
    day_start_ms: i64,
    day_end_ms: i64,
) -> (Vec<Value>, usize) {
    let mut turns = Vec::new();
    let mut total_turn_count = 0usize;
    for message in msgs {
        let Some(msg_obj) = message.as_object() else {
            continue;
        };
        let timestamp_ms = safe_int_ts(msg_obj.get("timestamp"), 0);
        if timestamp_ms != 0 && !(day_start_ms <= timestamp_ms && timestamp_ms < day_end_ms) {
            continue;
        }
        if let Some(turn) = transcript_turn(msg_obj, None) {
            total_turn_count += 1;
            if turns.len() < TRANSCRIPT_PREFIX_TURN_LIMIT {
                turns.push(turn);
            }
        }
    }
    (turns, total_turn_count)
}

pub fn summarize_messages_for_day(
    messages: &[Value],
    day_start_ms: i64,
    day_end_ms: i64,
    fallback_timestamp_ms: i64,
) -> (bool, usize, Vec<String>, String) {
    let mut has_activity = false;
    let mut rounds = 0usize;
    let mut tools_used: IndexSet<String> = IndexSet::new();
    let mut transcript_turns = Vec::new();
    let mut transcript_turn_count = 0usize;

    for message in messages {
        let Some(msg_obj) = message.as_object() else {
            continue;
        };
        let raw_timestamp_ms = safe_int_ts(msg_obj.get("timestamp"), 0);
        let activity_timestamp_ms = if raw_timestamp_ms != 0 {
            raw_timestamp_ms
        } else {
            fallback_timestamp_ms
        };
        let is_activity =
            day_start_ms <= activity_timestamp_ms && activity_timestamp_ms < day_end_ms;
        let is_transcript = raw_timestamp_ms == 0
            || (day_start_ms <= raw_timestamp_ms && raw_timestamp_ms < day_end_ms);
        let role = msg_obj.get("role").and_then(Value::as_str).unwrap_or("");
        let tool_names = if role == "assistant" && (is_activity || is_transcript) {
            message_tool_names(msg_obj)
        } else {
            Vec::new()
        };
        if is_activity {
            has_activity = true;
            if role == "user" {
                rounds += 1;
            } else if role == "assistant" {
                for t in &tool_names {
                    tools_used.insert(t.clone());
                }
            }
        }
        if is_transcript {
            if let Some(turn) = transcript_turn(msg_obj, Some(&tool_names)) {
                transcript_turn_count += 1;
                if transcript_turns.len() < TRANSCRIPT_PREFIX_TURN_LIMIT {
                    transcript_turns.push(turn);
                }
            }
        }
    }
    let transcript = if has_activity {
        render_transcript_turns(&transcript_turns, Some(transcript_turn_count))
    } else {
        String::new()
    };
    (
        has_activity,
        rounds,
        tools_used.into_iter().collect(),
        transcript,
    )
}

pub fn build_empty_analysis(carryover: &[Value], stats: &Value) -> Value {
    let tomorrow_items: Vec<Value> = carryover
        .iter()
        .take(12)
        .filter(|t| is_truthy(Some(t)))
        .map(|t| {
            json!({
                "id": short_id("todo-", 8),
                "text": t,
                "done": false,
            })
        })
        .collect();
    json!({
        "ok": true,
        "streams": [],
        "tomorrow": tomorrow_items,
        "carryover": carryover,
        "tasks": [],
        "quote": pick_quote(),
        "persona": pick_persona(stats),
        "stats": stats,
    })
}

pub fn build_analysis_prompt(
    convs: &[Value],
    target_date: &str,
    carryover: &[Value],
    todo_status: &[Value],
) -> (Vec<Value>, String, Value, i64) {
    let mut normalized_convs: Vec<Value> = Vec::with_capacity(convs.len());
    let mut total_rounds: i64 = 0;

    for c in convs {
        let mut cloned = c.clone();
        if let Some(obj) = cloned.as_object_mut() {
            if obj.contains_key("conv_id") && !obj.contains_key("id") {
                if let Some(cid) = obj.get("conv_id").cloned() {
                    obj.insert("id".into(), cid);
                }
            }
            if obj.contains_key("tools") && !obj.contains_key("toolsUsed") {
                if let Some(tools) = obj.get("tools").cloned() {
                    obj.insert("toolsUsed".into(), tools);
                }
            }
            total_rounds += obj.get("rounds").and_then(Value::as_i64).unwrap_or(0);
        }
        normalized_convs.push(cloned);
    }

    let stats = json!({
        "totalConversations": normalized_convs.len(),
        "totalMessages": total_rounds * 2,
    });

    let mut digest_lines: Vec<String> = Vec::new();
    for (i, c) in normalized_convs.iter().take(80).enumerate() {
        let obj = c.as_object();
        let cid = match obj.and_then(|m| m.get("id")) {
            Some(v) if is_truthy(Some(v)) => value_to_py_str(Some(v)),
            _ => i.to_string(),
        };
        let title_str = match obj.and_then(|m| m.get("title")) {
            Some(Value::String(s)) => s.as_str(),
            None => "?",
            Some(other) => {
                // Non-string title fallback.
                if other.is_null() {
                    ""
                } else {
                    "?"
                }
            }
        };
        let rounds = obj
            .and_then(|m| m.get("rounds"))
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let tools_str = match obj
            .and_then(|m| m.get("toolsUsed"))
            .and_then(Value::as_array)
        {
            Some(arr) if !arr.is_empty() => {
                let names: Vec<String> = arr.iter().map(|v| value_to_py_str(Some(v))).collect();
                let joined = names.join(",");
                if joined.is_empty() {
                    "none".to_owned()
                } else {
                    joined
                }
            }
            _ => "none".to_owned(),
        };

        let mut parts = Vec::with_capacity(3);
        parts.push(format!("[{cid}] {}", char_prefix(title_str, 80)));
        parts.push(format!("  Rounds: {rounds}, Tools: {tools_str}"));
        if let Some(transcript) = obj
            .and_then(|m| m.get("transcript"))
            .and_then(Value::as_str)
        {
            if !transcript.is_empty() {
                parts.push(format!("  {}", char_prefix(transcript, 400)));
            }
        }
        digest_lines.push(parts.join("\n"));
    }

    if normalized_convs.len() > 80 {
        let overflow = normalized_convs.len() - 80;
        digest_lines.push(format!(
            "\n(... and {overflow} more conversations with similar activity)"
        ));
    }

    let mut carryover_text = String::new();
    if !carryover.is_empty() {
        let mut co_lines = vec!["UNFINISHED FROM YESTERDAY:".to_owned()];
        for item in carryover {
            co_lines.push(format!("  - {}", value_to_py_str(Some(item))));
        }
        carryover_text.push_str(&co_lines.join("\n"));
        carryover_text.push_str("\n\n");
    }
    if !todo_status.is_empty() {
        let mut acc_lines = vec!["YESTERDAY'S TODO STATUS:".to_owned()];
        for pair in todo_status {
            if let Some(arr) = pair.as_array() {
                if arr.len() >= 2 {
                    let text = value_to_py_str(arr.first());
                    let done = is_truthy(arr.get(1));
                    let marker = if done { "✓" } else { "✗" };
                    acc_lines.push(format!("  {marker} {text}"));
                }
            }
        }
        carryover_text.push_str(&acc_lines.join("\n"));
        carryover_text.push_str("\n\n");
    }

    let user_prompt = format!(
        "{carryover_text}The user had {} AI conversations on {target_date}.\nGroup into work streams and synthesize tomorrow TODOs.\n\n{}",
        normalized_convs.len(),
        digest_lines.join("\n"),
    );

    (normalized_convs, user_prompt, stats, total_rounds)
}

pub fn extract_stream_hints(raw_streams: &[Value]) -> Vec<String> {
    let mut hints = Vec::new();
    for s in raw_streams {
        let Some(obj) = s.as_object() else {
            continue;
        };
        if let Some(title) = obj.get("title").and_then(Value::as_str) {
            if !title.is_empty() {
                hints.push(title.to_owned());
            }
        }
        if let Some(summary) = obj.get("summary").and_then(Value::as_str) {
            if !summary.is_empty() {
                hints.push(summary.to_owned());
            }
        }
    }
    hints
}

pub fn postprocess_analysis(
    convs: &[Value],
    raw_streams: &[Value],
    raw_tomorrow: &[Value],
    carryover: &[Value],
    unfinished: &[Value],
    stats: &Value,
    error_msg: &Value,
) -> Value {
    let mut all_conv_ids: IndexSet<String> = IndexSet::new();
    for c in convs {
        let cid = match c.as_object().and_then(|m| m.get("id")) {
            Some(v) => value_to_py_str(Some(v)),
            None => String::new(),
        };
        all_conv_ids.insert(cid);
    }

    let mut final_streams: Vec<Map<String, Value>> = Vec::new();
    let mut claimed_ids: IndexSet<String> = IndexSet::new();

    for s in raw_streams {
        let Some(so) = s.as_object() else {
            continue;
        };
        let title = so
            .get("title")
            .cloned()
            .unwrap_or_else(|| Value::String("(未命名)".into()));
        let summary = so
            .get("summary")
            .cloned()
            .unwrap_or_else(|| Value::String(String::new()));
        let status_str = match so.get("status").and_then(Value::as_str) {
            Some("done") => "done",
            Some("blocked") => "blocked",
            _ => "in_progress",
        };
        let mut valid_ids: Vec<Value> = Vec::new();
        if let Some(Value::Array(raw_ids)) = so.get("conv_ids") {
            for cid_val in raw_ids {
                let cid_s = value_to_py_str(Some(cid_val));
                if all_conv_ids.contains(&cid_s) {
                    claimed_ids.insert(cid_s.clone());
                    valid_ids.push(Value::String(cid_s));
                }
            }
        }
        let conv_count = valid_ids.len();
        let mut stream = Map::new();
        stream.insert("id".into(), Value::String(short_id("stream-", 8)));
        stream.insert("title".into(), title);
        stream.insert("summary".into(), summary);
        stream.insert("status".into(), Value::String(status_str.to_owned()));
        stream.insert("conv_ids".into(), Value::Array(valid_ids));
        stream.insert("conv_count".into(), Value::from(conv_count));
        final_streams.push(stream);
    }

    let unclaimed: Vec<String> = all_conv_ids
        .iter()
        .filter(|cid| !claimed_ids.contains(*cid))
        .cloned()
        .collect();
    if unclaimed.len() >= 2 {
        let count = unclaimed.len();
        let mut stream = Map::new();
        stream.insert("id".into(), Value::String(short_id("stream-", 8)));
        stream.insert("title".into(), Value::String("零碎问答".into()));
        stream.insert(
            "summary".into(),
            Value::String(format!("{count} 个独立对话")),
        );
        stream.insert("status".into(), Value::String("done".into()));
        stream.insert(
            "conv_ids".into(),
            Value::Array(unclaimed.into_iter().map(Value::String).collect()),
        );
        stream.insert("conv_count".into(), Value::from(count));
        final_streams.push(stream);
    } else if !unclaimed.is_empty() {
        if let Some(last_stream) = final_streams.last_mut() {
            for uid in unclaimed {
                let new_len = if let Some(Value::Array(ids)) = last_stream.get_mut("conv_ids") {
                    ids.push(Value::String(uid));
                    Some(ids.len())
                } else {
                    None
                };
                if let Some(len) = new_len {
                    last_stream.insert("conv_count".into(), Value::from(len));
                }
            }
        }
    }

    // Build tomorrow TODO items.
    let mut tomorrow_items: Vec<Map<String, Value>> = Vec::new();
    for raw_item in raw_tomorrow.iter().take(12) {
        let mut text = String::new();
        let mut detail = String::new();
        let mut tools: Vec<String> = Vec::new();
        match raw_item {
            Value::String(s) => {
                text = s.trim().to_owned();
            }
            Value::Object(m) => {
                text = m
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                detail = m
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim()
                    .to_owned();
                if let Some(Value::Array(tarr)) = m.get("tools") {
                    for tv in tarr {
                        if let Some(ts) = tv.as_str() {
                            tools.push(ts.to_owned());
                        }
                    }
                }
            }
            _ => {}
        }
        if text.is_empty() {
            continue;
        }
        let mut quick_action = todo_tool_defaults_map();
        for tool_name in &tools {
            apply_todo_tool_override(&mut quick_action, tool_name);
        }
        let prefill = if !detail.is_empty() {
            detail
        } else {
            text.clone()
        };
        quick_action.insert("prefill".into(), Value::String(prefill));

        let mut item = Map::new();
        item.insert("id".into(), Value::String(short_id("todo-", 8)));
        item.insert(
            "text".into(),
            Value::String(char_prefix(&text, 60).to_owned()),
        );
        item.insert("done".into(), Value::Bool(false));
        item.insert("quick_action".into(), Value::Object(quick_action));
        tomorrow_items.push(item);
    }

    // Filter unfinished against tomorrow_items.
    let orig_uf_len = unfinished.len();
    let mut carried_texts: Vec<String> = Vec::new();
    let final_unfinished: Vec<Value> = if !unfinished.is_empty() && !tomorrow_items.is_empty() {
        let mut filtered = Vec::new();
        for uf in unfinished {
            let uf_text = uf
                .as_object()
                .and_then(|m| m.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let matched_idx = tomorrow_items.iter().position(|it| {
                let tt = it.get("text").and_then(Value::as_str).unwrap_or("");
                fuzzy_todo_match(uf_text, tt, 0.35)
            });
            if let Some(idx) = matched_idx {
                tomorrow_items[idx].insert("_carried".into(), Value::Bool(true));
                carried_texts.push(uf_text.to_owned());
            } else {
                filtered.push(uf.clone());
            }
        }
        filtered
    } else {
        unfinished.to_vec()
    };

    let done_cnt = final_streams
        .iter()
        .filter(|s| s.get("status").and_then(Value::as_str) == Some("done"))
        .count();
    let ip_cnt = final_streams
        .iter()
        .filter(|s| s.get("status").and_then(Value::as_str) == Some("in_progress"))
        .count();
    let blk_cnt = final_streams
        .iter()
        .filter(|s| s.get("status").and_then(Value::as_str) == Some("blocked"))
        .count();

    let streams_val: Vec<Value> = final_streams.into_iter().map(Value::Object).collect();
    let tomorrow_val: Vec<Value> = tomorrow_items.into_iter().map(Value::Object).collect();
    let remaining_uf_len = final_unfinished.len();

    let result = json!({
        "ok": true,
        "streams": streams_val,
        "tomorrow": tomorrow_val,
        "carryover": carryover,
        "unfinished": final_unfinished,
        "tasks": [],
        "quote": pick_quote(),
        "persona": pick_persona(stats),
        "stats": stats,
        "error": error_msg,
    });

    let carried_len = carried_texts.len();
    json!({
        "result": result,
        "counts": {
            "done": done_cnt,
            "in_progress": ip_cnt,
            "blocked": blk_cnt,
            "unfinished_total": orig_uf_len,
            "unfinished_carried": carried_len,
            "unfinished_remaining": remaining_uf_len,
        },
        "carried_texts": carried_texts,
    })
}

// ── RPC Handlers ──────────────────────────────────────────────────────────

pub fn op_safe_int_ts(payload: &Value) -> StudioResult<Value> {
    let fallback = payload.get("fallback").and_then(Value::as_i64).unwrap_or(0);
    let out = safe_int_ts(payload.get("value"), fallback);
    Ok(Value::from(out))
}

pub fn op_collect_transcript_turns(payload: &Value) -> StudioResult<Value> {
    let msgs = payload
        .get("msgs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let day_start_ms = safe_int_ts(payload.get("day_start_ms"), 0);
    let day_end_ms = safe_int_ts(payload.get("day_end_ms"), 0);
    let (turns, total_turn_count) = collect_transcript_turns(msgs, day_start_ms, day_end_ms);
    Ok(json!({
        "turns": turns,
        "total_turn_count": total_turn_count,
    }))
}

pub fn op_render_transcript_turns(payload: &Value) -> StudioResult<Value> {
    let turns = payload
        .get("turns")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total_turn_count = payload
        .get("total_turn_count")
        .and_then(Value::as_u64)
        .map(|n| n as usize);
    Ok(Value::String(render_transcript_turns(
        turns,
        total_turn_count,
    )))
}

pub fn op_summarize_messages_for_day(payload: &Value) -> StudioResult<Value> {
    let messages = payload
        .get("messages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let day_start_ms = safe_int_ts(payload.get("day_start_ms"), 0);
    let day_end_ms = safe_int_ts(payload.get("day_end_ms"), 0);
    let fallback_timestamp_ms = safe_int_ts(payload.get("fallback_timestamp_ms"), 0);
    let (has_activity, rounds, tools_used, transcript) =
        summarize_messages_for_day(messages, day_start_ms, day_end_ms, fallback_timestamp_ms);
    Ok(json!({
        "has_activity": has_activity,
        "rounds": rounds,
        "tools_used": tools_used,
        "transcript": transcript,
    }))
}

pub fn op_build_empty_analysis(payload: &Value) -> StudioResult<Value> {
    let carryover = payload
        .get("carryover")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let stats = payload.get("stats").unwrap_or(&Value::Null);
    Ok(build_empty_analysis(carryover, stats))
}

pub fn op_build_analysis_prompt(payload: &Value) -> StudioResult<Value> {
    let convs = payload
        .get("convs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let target_date = payload
        .get("target_date")
        .and_then(Value::as_str)
        .unwrap_or("");
    let carryover = payload
        .get("carryover")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let todo_status = payload
        .get("todo_status")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let (norm_convs, user_prompt, stats, total_rounds) =
        build_analysis_prompt(convs, target_date, carryover, todo_status);
    Ok(json!({
        "convs": norm_convs,
        "user_prompt": user_prompt,
        "stats": stats,
        "total_rounds": total_rounds,
    }))
}

pub fn op_extract_stream_hints(payload: &Value) -> StudioResult<Value> {
    let raw_streams = payload
        .get("raw_streams")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    Ok(json!(extract_stream_hints(raw_streams)))
}

pub fn op_postprocess_analysis(payload: &Value) -> StudioResult<Value> {
    let convs = payload
        .get("convs")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let raw_streams = payload
        .get("raw_streams")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let raw_tomorrow = payload
        .get("raw_tomorrow")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let carryover = payload
        .get("carryover")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let unfinished = payload
        .get("unfinished")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let stats = payload.get("stats").unwrap_or(&Value::Null);
    let error_msg = payload.get("error_msg").unwrap_or(&Value::Null);
    Ok(postprocess_analysis(
        convs,
        raw_streams,
        raw_tomorrow,
        carryover,
        unfinished,
        stats,
        error_msg,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_safe_int_ts_cases() {
        assert_eq!(safe_int_ts(Some(&json!("123")), 0), 123);
        assert_eq!(safe_int_ts(Some(&json!(45.9)), 0), 45);
        assert_eq!(safe_int_ts(Some(&Value::Null), 0), 0);
        assert_eq!(safe_int_ts(Some(&json!("garbage")), 0), 0);
        assert_eq!(safe_int_ts(Some(&Value::Null), 7), 7);
    }

    #[test]
    fn test_summarize_and_collect_prefix() {
        let msgs = vec![
            json!({"role": "user", "timestamp": 150, "content": "day question"}),
            json!({
                "role": "assistant",
                "content": "legacy visible text",
                "toolRounds": [{"calls": [{"name": "legacy_tool"}]}]
            }),
            json!({
                "role": "assistant",
                "timestamp": 160,
                "content": "day answer",
                "toolRounds": [{"calls": [{"function": {"name": "day_tool"}}]}]
            }),
            json!({"role": "user", "timestamp": 170, "content": ""}),
            json!({"role": "assistant", "timestamp": 50, "content": "old"}),
        ];
        let (has_activity, rounds, tools, transcript) =
            summarize_messages_for_day(&msgs, 100, 200, 250);
        assert!(has_activity);
        assert_eq!(rounds, 2);
        assert_eq!(tools, vec!["day_tool".to_string()]);
        assert!(transcript.contains("legacy visible text"));
        assert!(transcript.contains("legacy_tool"));
        assert!(!transcript.contains("old"));

        let many: Vec<Value> = (0..1000)
            .map(|_| json!({"role": "user", "timestamp": 100, "content": "x"}))
            .collect();
        let (turns, total) = collect_transcript_turns(&many, 0, 1000);
        assert_eq!(turns.len(), 128);
        assert_eq!(total, 1000);
    }

    #[test]
    fn test_postprocess_analysis() {
        let convs = vec![
            json!({"id": "c1", "rounds": 1}),
            json!({"id": "c2", "rounds": 1}),
        ];
        let raw_streams = vec![json!({
            "title": "Stream A",
            "summary": "s",
            "status": "bogus",
            "conv_ids": ["c1", "nonexistent"]
        })];
        let raw_tomorrow = vec![json!({
            "text": "修复图片回显问题",
            "detail": "Check image echo",
            "tools": ["search", "project"]
        })];
        let unfinished = vec![json!({"text": "修复图片回显", "_origin_date": "2026-06-27"})];
        let stats = json!({"totalConversations": 2, "totalMessages": 4});
        let out = postprocess_analysis(
            &convs,
            &raw_streams,
            &raw_tomorrow,
            &[],
            &unfinished,
            &stats,
            &Value::Null,
        );
        let res = &out["result"];
        assert_eq!(res["streams"][0]["status"], "in_progress");
        assert_eq!(res["streams"][0]["conv_ids"], json!(["c1", "c2"]));
        assert_eq!(res["tomorrow"][0]["_carried"], true);
        assert_eq!(res["tomorrow"][0]["quick_action"]["searchMode"], "multi");
        assert_eq!(res["tomorrow"][0]["quick_action"]["projectEnabled"], true);
        assert!(res["unfinished"].as_array().unwrap().is_empty());
    }
}
