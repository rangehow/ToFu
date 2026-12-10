//! Experimental & faithful compaction methods + MessageEditor (`_methods/*`, `_faithful_methods/*`, `_steps.py`).

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::common::{
    char_len, char_prefix, estimate_msg_tokens, format_commas, is_request_message,
};
use crate::handoff::latest_continuation_message_indices;

pub fn content_str(msg: &Value) -> Option<String> {
    let c = msg.as_object()?.get("content")?;
    match c {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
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
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n"))
            }
        }
        _ => None,
    }
}

pub fn already_compacted(text: &str) -> bool {
    // Every placeholder this crate's own plans emit must be recognized
    // here, or a second planning pass re-prunes/re-folds a placeholder:
    // "compacted" (adaptive hot tail), "superseded" (latest-state dedup),
    // "pruned" (hysteresis prune, OpenCode prune), "folded" (observation
    // fold), "cleared" (Hermes stub). Skipping a look-alike tool result is
    // the safe direction (conservative: never destroys evidence twice).
    let head = char_prefix(text, 80);
    text.starts_with('[')
        && (head.contains("compacted")
            || head.contains("superseded")
            || head.contains("pruned")
            || head.contains("folded")
            || head.contains("cleared")
            || text.starts_with("[Persisted to:"))
}

/// Exact port of `_steps._estimate_msg_chars`.
pub fn estimate_msg_chars(msg: &Value) -> usize {
    let Some(mobj) = msg.as_object() else {
        return 0;
    };
    let mut total = 0usize;
    for field in ["content", "reasoning_content"] {
        match mobj.get(field) {
            Some(Value::String(s)) => total += char_len(s),
            Some(Value::Array(arr)) => {
                for b in arr {
                    if let Some(bobj) = b.as_object() {
                        if bobj.get("type").and_then(Value::as_str) == Some("text") {
                            if let Some(t) = bobj.get("text").and_then(Value::as_str) {
                                total += char_len(t);
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(tcs) = mobj.get("tool_calls").and_then(Value::as_array) {
        for tc in tcs {
            if let Some(args) = tc
                .as_object()
                .and_then(|c| c.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
            {
                total += char_len(args);
            }
        }
    }
    total
}

/// Compute all turns `(start, end)` matching `MessageEditor.turns()`.
pub fn compute_turns(messages: &[Value]) -> Vec<(usize, usize)> {
    let user_idxs: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_request_message(m))
        .map(|(i, _)| i)
        .collect();
    let mut turns = Vec::with_capacity(user_idxs.len());
    for (k, &start) in user_idxs.iter().enumerate() {
        let end = if k + 1 < user_idxs.len() {
            user_idxs[k + 1]
        } else {
            messages.len()
        };
        turns.push((start, end));
    }
    turns
}

/// Compute evictable turns `(start, end)` matching `MessageEditor.evictable_turns()`.
pub fn compute_evictable_turns(
    messages: &[Value],
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Vec<(usize, usize)> {
    let turns = compute_turns(messages);
    if turns.len() <= 1 {
        return Vec::new();
    }
    let continuation: HashSet<usize> = latest_continuation_message_indices(messages)
        .into_iter()
        .collect();
    let mut out = Vec::new();
    for &(start, end) in &turns[..turns.len() - 1] {
        let has_cont = (start..end).any(|i| continuation.contains(&i));
        let in_cache = !ignore_cache_prefix && (start..end).any(|i| i < cache_prefix_count);
        if !has_cont && !in_cache {
            out.push((start, end));
        }
    }
    out
}

/// Plan `MessageEditor.drop_turns` returning `(kept_indices, dropped_turns, removed_messages, tokens_saved)`.
pub fn plan_drop_turns(
    messages: &[Value],
    requested_turns: &[(usize, usize)],
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    if requested_turns.is_empty() {
        return json!({
            "keptIndices": (0..messages.len()).collect::<Vec<_>>(),
            "droppedTurns": 0,
            "removedMessages": 0,
            "tokensSaved": 0,
        });
    }
    let all_turns = compute_turns(messages);
    let last_start: isize = all_turns.last().map(|t| t.0 as isize).unwrap_or(-1);
    let continuation: HashSet<usize> = latest_continuation_message_indices(messages)
        .into_iter()
        .collect();

    let mut remove: HashSet<usize> = HashSet::new();
    let mut dropped = 0usize;
    for &(start, end) in requested_turns {
        let end_clamped = end.min(messages.len());
        if (start..end_clamped).any(|i| continuation.contains(&i)) {
            continue;
        }
        if start as isize == last_start {
            continue;
        }
        if !ignore_cache_prefix && (start..end_clamped).any(|i| i < cache_prefix_count) {
            continue;
        }
        for i in start..end_clamped {
            remove.insert(i);
        }
        dropped += 1;
    }

    if remove.is_empty() {
        return json!({
            "keptIndices": (0..messages.len()).collect::<Vec<_>>(),
            "droppedTurns": 0,
            "removedMessages": 0,
            "tokensSaved": 0,
        });
    }

    let mut saved = 0usize;
    let mut kept_indices = Vec::with_capacity(messages.len().saturating_sub(remove.len()));
    for (i, m) in messages.iter().enumerate() {
        if remove.contains(&i) {
            saved += estimate_msg_chars(m) / 4;
        } else {
            kept_indices.push(i);
        }
    }

    json!({
        "keptIndices": kept_indices,
        "droppedTurns": dropped,
        "removedMessages": remove.len(),
        "tokensSaved": saved,
    })
}

/// Exact port of `_methods/_prune.prune_with_hysteresis`.
pub fn plan_prune_with_hysteresis(
    messages: &[Value],
    protect_tokens: usize,
    minimum_tokens: usize,
    micro_compact_threshold: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        })
        .map(|(i, _)| i)
        .collect();
    if tool_indices.is_empty() {
        return json!({"mutations": [], "tokensSaved": 0, "reclaimable": 0});
    }

    let mut protected: HashSet<usize> = HashSet::new();
    let mut acc = 0usize;
    for &idx in tool_indices.iter().rev() {
        if acc >= protect_tokens {
            break;
        }
        protected.insert(idx);
        let tlen = content_str(&messages[idx]).map_or(0, |s| char_len(&s));
        acc += tlen / 4;
    }

    let mut reclaimable = 0usize;
    let mut candidates: Vec<(usize, usize)> = Vec::new();
    for &idx in &tool_indices {
        if protected.contains(&idx) || (!ignore_cache_prefix && idx < cache_prefix_count) {
            continue;
        }
        let Some(text) = content_str(&messages[idx]) else {
            continue;
        };
        if already_compacted(&text) {
            continue;
        }
        let len = char_len(&text);
        if len <= micro_compact_threshold {
            continue;
        }
        reclaimable += len / 4;
        candidates.push((idx, len));
    }

    if reclaimable < minimum_tokens {
        return json!({"mutations": [], "tokensSaved": 0, "reclaimable": reclaimable});
    }

    let mut mutations: Vec<Value> = Vec::new();
    let mut tokens_saved: isize = 0;
    for (idx, old_len) in candidates {
        let tool_name = messages[idx]
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let placeholder = format!(
            "[{tool_name} output pruned — was {} chars — re-call tool if needed]",
            format_commas(old_len as i64)
        );
        let new_len = char_len(&placeholder);
        tokens_saved += (old_len as isize - new_len as isize).div_euclid(4);
        mutations.push(json!({
            "idx": idx,
            "newContent": placeholder,
            "beforeChars": old_len,
            "afterChars": new_len,
        }));
    }

    json!({
        "mutations": mutations,
        "tokensSaved": tokens_saved,
        "reclaimable": reclaimable,
    })
}

fn file_header_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?m)^File:\s+([^\s(]+)").expect("valid regex"))
}

pub fn paths_in_read_result(text: &str) -> Vec<String> {
    file_header_re()
        .captures_iter(text)
        .filter_map(|c| c.get(1).map(|m| m.as_str().to_owned()))
        .collect()
}

/// Exact port of `_methods/_dedup.latest_state_dedup`.
pub fn plan_latest_state_dedup(
    messages: &[Value],
    micro_hot_tail: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        })
        .map(|(i, _)| i)
        .collect();
    if tool_indices.len() <= micro_hot_tail {
        return json!({"mutations": [], "tokensSaved": 0});
    }
    let cold_set: HashSet<usize> = tool_indices[..tool_indices.len() - micro_hot_tail]
        .iter()
        .copied()
        .collect();

    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut mutations: Vec<Value> = Vec::new();
    let mut tokens_saved: isize = 0;

    for &idx in tool_indices.iter().rev() {
        let name = messages[idx]
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name != "read_files" && name != "read_file" {
            continue;
        }
        let text_opt = content_str(&messages[idx]);
        let Some(text) = text_opt else {
            continue;
        };
        if already_compacted(&text) {
            for p in paths_in_read_result(&text) {
                seen_paths.insert(p);
            }
            continue;
        }
        let paths = paths_in_read_result(&text);
        if paths.is_empty() {
            continue;
        }
        let is_cold = cold_set.contains(&idx) && (ignore_cache_prefix || idx >= cache_prefix_count);
        let all_superseded = paths.iter().all(|p| seen_paths.contains(p));
        if is_cold && all_superseded {
            let old_len = char_len(&text);
            let mut path_list = paths.iter().take(5).cloned().collect::<Vec<_>>().join(", ");
            if paths.len() > 5 {
                path_list.push('…');
            }
            let placeholder = format!(
                "[read_files superseded — a later read of {path_list} reflects the current file state]"
            );
            let new_len = char_len(&placeholder);
            tokens_saved += (old_len as isize - new_len as isize).div_euclid(4);
            mutations.push(json!({
                "idx": idx,
                "newContent": placeholder,
                "beforeChars": old_len,
                "afterChars": new_len,
            }));
        } else {
            for p in paths {
                seen_paths.insert(p);
            }
        }
    }

    json!({
        "mutations": mutations,
        "tokensSaved": tokens_saved,
    })
}

fn grep_line_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r":\d+:").expect("valid regex"))
}

pub fn fold_fact(tool_name: &str, text: &str) -> Option<String> {
    let lines: Vec<&str> = text.lines().filter(|ln| !ln.trim().is_empty()).collect();
    if tool_name == "search_files" || tool_name == "grep_search" {
        let match_lines: Vec<&str> = lines
            .iter()
            .copied()
            .filter(|ln| grep_line_re().is_match(ln))
            .collect();
        let n = if !match_lines.is_empty() {
            match_lines.len()
        } else {
            lines.len().saturating_sub(1)
        };
        let sample = match_lines
            .first()
            .map(|l| char_prefix(l, 120))
            .unwrap_or("");
        let mut fact = format!("[{tool_name} folded — {n} match line(s)]");
        if !sample.is_empty() {
            fact.push_str(" first: ");
            fact.push_str(sample);
        }
        return Some(fact);
    }
    if tool_name == "find_files" {
        return Some(format!(
            "[find_files folded — {} path(s) matched]",
            lines.len()
        ));
    }
    if tool_name == "list_dir" {
        return Some(format!(
            "[list_dir folded — {} entr(y/ies) listed]",
            lines.len()
        ));
    }
    None
}

/// Exact port of `_methods/_fold.fold_observations`.
pub fn plan_fold_observations(
    messages: &[Value],
    micro_hot_tail: usize,
    micro_compact_threshold: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let tool_indices: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        })
        .map(|(i, _)| i)
        .collect();
    if tool_indices.len() <= micro_hot_tail {
        return json!({"mutations": [], "tokensSaved": 0});
    }
    let cold = &tool_indices[..tool_indices.len() - micro_hot_tail];
    let mut mutations: Vec<Value> = Vec::new();
    let mut tokens_saved: isize = 0;

    for &idx in cold {
        if !ignore_cache_prefix && idx < cache_prefix_count {
            continue;
        }
        let tool_name = messages[idx]
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if !matches!(
            tool_name,
            "search_files" | "grep_search" | "find_files" | "list_dir"
        ) {
            continue;
        }
        let Some(text) = content_str(&messages[idx]) else {
            continue;
        };
        if already_compacted(&text) || char_len(&text) <= micro_compact_threshold {
            continue;
        }
        let Some(fact) = fold_fact(tool_name, &text) else {
            continue;
        };
        let old_len = char_len(&text);
        let new_len = char_len(&fact);
        tokens_saved += (old_len as isize - new_len as isize).div_euclid(4);
        mutations.push(json!({
            "idx": idx,
            "newContent": fact,
            "beforeChars": old_len,
            "afterChars": new_len,
        }));
    }

    json!({
        "mutations": mutations,
        "tokensSaved": tokens_saved,
    })
}

/// Exact port of `_methods/_tail.adaptive_hot_tail`.
pub fn plan_adaptive_hot_tail(
    messages: &[Value],
    budget: usize,
    micro_compact_threshold: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let mut acc = 0usize;
    let mut boundary = messages.len();
    for idx in (0..messages.len()).rev() {
        if acc >= budget {
            boundary = idx + 1;
            break;
        }
        if let Some(t) = content_str(&messages[idx]) {
            acc += char_len(&t) / 4;
        }
        boundary = idx;
    }

    let mut mutations: Vec<Value> = Vec::new();
    let mut tokens_saved: isize = 0;
    for (idx, msg) in messages.iter().enumerate().take(boundary) {
        if !ignore_cache_prefix && idx < cache_prefix_count {
            continue;
        }
        if msg
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            != Some("tool")
        {
            continue;
        }
        let Some(text) = content_str(msg) else {
            continue;
        };
        if already_compacted(&text) {
            continue;
        }
        let old_len = char_len(&text);
        if old_len <= micro_compact_threshold {
            continue;
        }
        let tool_name = msg
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let placeholder = format!(
            "[{tool_name} result compacted — was {} chars — re-call tool if full content needed]",
            format_commas(old_len as i64)
        );
        let new_len = char_len(&placeholder);
        tokens_saved += (old_len as isize - new_len as isize).div_euclid(4);
        mutations.push(json!({
            "idx": idx,
            "newContent": placeholder,
            "beforeChars": old_len,
            "afterChars": new_len,
        }));
    }

    json!({
        "mutations": mutations,
        "tokensSaved": tokens_saved,
    })
}

/// Exact port of `_methods/_drop.drop_superseded_turns` victim selection.
pub fn select_superseded_turns(
    messages: &[Value],
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Vec<(usize, usize)> {
    let evictable = compute_evictable_turns(messages, cache_prefix_count, ignore_cache_prefix);
    evictable
        .into_iter()
        .filter(|&(start, end)| {
            let mut saw_tool = false;
            for msg in &messages[start..end] {
                let Some(mobj) = msg.as_object() else {
                    continue;
                };
                match mobj.get("role").and_then(Value::as_str) {
                    Some("tool") => saw_tool = true,
                    Some("assistant") => match mobj.get("content") {
                        Some(Value::String(s)) if !s.trim().is_empty() => return false,
                        Some(Value::Array(arr))
                            if arr.iter().any(|b| {
                                b.as_object().is_some_and(|bo| {
                                    bo.get("type").and_then(Value::as_str) == Some("text")
                                        && bo
                                            .get("text")
                                            .and_then(Value::as_str)
                                            .is_some_and(|t| !t.trim().is_empty())
                                })
                            }) =>
                        {
                            return false;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            saw_tool
        })
        .collect()
}

/// Exact port of `_faithful_methods/_shared._select_middle_turns`.
pub fn select_middle_turns(
    messages: &[Value],
    keep_recent_tokens: usize,
    protect_first_n: usize,
    protect_last_n: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    let turns = compute_turns(messages);
    if turns.len() <= protect_first_n + 1 {
        return json!({"turns": [], "renderedText": ""});
    }
    let mut tail_protected: HashSet<usize> = HashSet::new();
    let mut acc = 0usize;
    for (tail_count, &(start, end)) in turns.iter().rev().enumerate() {
        if acc >= keep_recent_tokens && tail_count >= protect_last_n {
            break;
        }
        tail_protected.insert(start);
        acc += messages[start..end]
            .iter()
            .map(estimate_msg_tokens)
            .sum::<usize>();
    }

    let evictable: HashSet<usize> =
        compute_evictable_turns(messages, cache_prefix_count, ignore_cache_prefix)
            .into_iter()
            .map(|(s, _)| s)
            .collect();

    let mut middle: Vec<(usize, usize)> = Vec::new();
    for (k, &(start, end)) in turns.iter().enumerate() {
        if k < protect_first_n {
            continue;
        }
        if tail_protected.contains(&start) || !evictable.contains(&start) {
            continue;
        }
        middle.push((start, end));
    }

    let mut chunks: Vec<String> = Vec::new();
    for &(start, end) in &middle {
        for msg in &messages[start..end] {
            let txt = crate::common::user_text(msg);
            if !txt.is_empty() {
                let role = msg
                    .as_object()
                    .and_then(|o| o.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");
                chunks.push(format!("[{role}] {txt}"));
            }
        }
    }
    let rendered = chunks.join("\n\n").trim().to_owned();
    let turns_json: Vec<Value> = middle.into_iter().map(|(s, e)| json!([s, e])).collect();
    json!({
        "turns": turns_json,
        "renderedText": rendered,
    })
}

/// Exact port of `_faithful_methods/_hermes._hermes_tool_stub` + `prune_tool_outputs_hermes`.
pub fn hermes_tool_stub(msg: &Value) -> String {
    let name = msg
        .as_object()
        .and_then(|o| o.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let text = crate::common::user_text(msg);
    if text.is_empty() {
        return "[Old tool output cleared to save context space]".to_owned();
    }
    let lines = text.matches('\n').count() + 1;
    format!(
        "[{name}] output cleared ({} chars, {lines} lines)",
        format_commas(char_len(&text) as i64)
    )
}

pub fn plan_prune_hermes(
    messages: &[Value],
    protect_tokens: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    const HERMES_PRUNE_MIN_CHARS: usize = 200;
    let tool_idx: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        })
        .map(|(i, _)| i)
        .collect();
    if tool_idx.len() <= 2 {
        return json!({"mutations": [], "tokensSaved": 0});
    }
    let mut protect_tail: HashSet<usize> = HashSet::new();
    let mut acc = 0usize;
    for &i in tool_idx.iter().rev() {
        if acc >= protect_tokens {
            break;
        }
        protect_tail.insert(i);
        acc += estimate_msg_tokens(&messages[i]);
    }

    let mut mutations: Vec<Value> = Vec::new();
    let mut saved: isize = 0;
    for &i in &tool_idx {
        if protect_tail.contains(&i) || (!ignore_cache_prefix && i < cache_prefix_count) {
            continue;
        }
        let text = crate::common::user_text(&messages[i]);
        let old_len = char_len(&text);
        if old_len <= HERMES_PRUNE_MIN_CHARS {
            continue;
        }
        if text.starts_with('[') && char_prefix(&text, 60).contains("cleared") {
            continue;
        }
        let stub = hermes_tool_stub(&messages[i]);
        let new_len = char_len(&stub);
        saved += (old_len as isize - new_len as isize).div_euclid(4);
        mutations.push(json!({
            "idx": i,
            "newContent": stub,
            "beforeChars": old_len,
            "afterChars": new_len,
        }));
    }
    json!({
        "mutations": mutations,
        "tokensSaved": saved,
    })
}

/// Exact port of `_faithful_methods/_opencode.prune_tool_outputs_opencode`.
pub fn plan_prune_opencode(
    messages: &[Value],
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
) -> Value {
    const OC_PRUNE_PROTECT: usize = 40_000;
    const OC_PRUNE_MINIMUM: usize = 20_000;
    const OC_TOOL_OUTPUT_MAX_CHARS: usize = 2_000;
    const OC_PRUNE_SKIP_RECENT_TURNS: usize = 2;

    let mut user_seen = 0usize;
    let mut protected_recent: HashSet<usize> = HashSet::new();
    let mut cur_turn_msgs: Vec<usize> = Vec::new();
    for i in (0..messages.len()).rev() {
        cur_turn_msgs.push(i);
        if messages[i]
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            == Some("user")
        {
            user_seen += 1;
            if user_seen <= OC_PRUNE_SKIP_RECENT_TURNS {
                protected_recent.extend(cur_turn_msgs.iter().copied());
            }
            cur_turn_msgs.clear();
        }
    }

    let tool_idx: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        })
        .map(|(i, _)| i)
        .collect();
    if tool_idx.is_empty() {
        return json!({"mutations": [], "tokensSaved": 0, "reclaim": 0});
    }

    let mut protect_tail: HashSet<usize> = HashSet::new();
    let mut acc = 0usize;
    for &i in tool_idx.iter().rev() {
        if acc >= OC_PRUNE_PROTECT {
            break;
        }
        protect_tail.insert(i);
        acc += estimate_msg_tokens(&messages[i]);
    }

    let mut candidates: Vec<(usize, usize)> = Vec::new();
    let mut reclaim = 0usize;
    for &i in &tool_idx {
        if protect_tail.contains(&i)
            || protected_recent.contains(&i)
            || (!ignore_cache_prefix && i < cache_prefix_count)
        {
            continue;
        }
        let name = messages[i]
            .as_object()
            .and_then(|o| o.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if name == "skill" {
            continue;
        }
        let text = crate::common::user_text(&messages[i]);
        let old_len = char_len(&text);
        if old_len == 0 || (text.starts_with('[') && char_prefix(&text, 40).contains("pruned")) {
            continue;
        }
        if old_len <= OC_TOOL_OUTPUT_MAX_CHARS {
            continue;
        }
        reclaim += estimate_msg_tokens(&messages[i]);
        candidates.push((i, old_len));
    }

    if reclaim < OC_PRUNE_MINIMUM {
        return json!({"mutations": [], "tokensSaved": 0, "reclaim": reclaim});
    }

    let stub = "[Tool output pruned to save context]";
    let stub_len = char_len(stub);
    let mut mutations: Vec<Value> = Vec::new();
    let mut saved: isize = 0;
    for (i, old_len) in candidates {
        saved += (old_len as isize - stub_len as isize).div_euclid(4);
        mutations.push(json!({
            "idx": i,
            "newContent": stub,
            "beforeChars": old_len,
            "afterChars": stub_len,
        }));
    }

    json!({
        "mutations": mutations,
        "tokensSaved": saved,
        "reclaim": reclaim,
    })
}

fn log_id(conv_id: &str) -> &str {
    if conv_id.is_empty() {
        "?"
    } else {
        char_prefix(conv_id, 12)
    }
}

/// Attach `{logMessage, logLevel}` to `plan_drop_turns` output.
pub fn plan_drop_turns_with_log(
    messages: &[Value],
    requested_turns: &[(usize, usize)],
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_drop_turns(
        messages,
        requested_turns,
        cache_prefix_count,
        ignore_cache_prefix,
    );
    if let Some(obj) = plan.as_object_mut() {
        let dropped = obj.get("droppedTurns").and_then(Value::as_u64).unwrap_or(0);
        let removed = obj
            .get("removedMessages")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let saved = obj.get("tokensSaved").and_then(Value::as_i64).unwrap_or(0);
        if removed > 0 {
            let cid = if conv_id.is_empty() { "?" } else { conv_id };
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[Editor] conv={cid}  dropped {dropped} turn(s) / {removed} message(s) (~{saved} tokens saved)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        } else {
            obj.insert("logMessage".into(), Value::Null);
            obj.insert("logLevel".into(), Value::Null);
        }
    }
    plan
}

/// Attach `{logMessage, logLevel}` to `plan_prune_with_hysteresis` output.
pub fn plan_prune_with_hysteresis_with_log(
    messages: &[Value],
    protect_tokens: usize,
    minimum_tokens: usize,
    micro_compact_threshold: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_prune_with_hysteresis(
        messages,
        protect_tokens,
        minimum_tokens,
        micro_compact_threshold,
        cache_prefix_count,
        ignore_cache_prefix,
    );
    let lid = log_id(conv_id);
    if let Some(obj) = plan.as_object_mut() {
        let n = obj
            .get("mutations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let reclaimable = obj.get("reclaimable").and_then(Value::as_u64).unwrap_or(0);
        let saved = obj.get("tokensSaved").and_then(Value::as_i64).unwrap_or(0);
        if n == 0 {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[OC-prune] conv={lid}  reclaimable={reclaimable} < minimum={minimum_tokens} — skipping (avoids churn)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("debug".into()));
        } else {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[OC-prune] conv={lid}  pruned {n} cold tool results past the \
                     {protect_tokens}-token protected tail (~{saved} tokens saved; minimum={minimum_tokens} met)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        }
    }
    plan
}

/// Attach `{logMessage, logLevel}` to `plan_latest_state_dedup` output.
pub fn plan_latest_state_dedup_with_log(
    messages: &[Value],
    micro_hot_tail: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_latest_state_dedup(
        messages,
        micro_hot_tail,
        cache_prefix_count,
        ignore_cache_prefix,
    );
    let lid = log_id(conv_id);
    if let Some(obj) = plan.as_object_mut() {
        let n = obj
            .get("mutations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let saved = obj.get("tokensSaved").and_then(Value::as_i64).unwrap_or(0);
        if n > 0 {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[M1-dedup] conv={lid}  superseded {n} stale file reads \
                     (~{saved} tokens saved; latest read kept verbatim)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        } else {
            obj.insert("logMessage".into(), Value::Null);
            obj.insert("logLevel".into(), Value::Null);
        }
    }
    plan
}

/// Attach `{logMessage, logLevel}` to `plan_fold_observations` output.
pub fn plan_fold_observations_with_log(
    messages: &[Value],
    micro_hot_tail: usize,
    micro_compact_threshold: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_fold_observations(
        messages,
        micro_hot_tail,
        micro_compact_threshold,
        cache_prefix_count,
        ignore_cache_prefix,
    );
    let lid = log_id(conv_id);
    if let Some(obj) = plan.as_object_mut() {
        let n = obj
            .get("mutations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let saved = obj.get("tokensSaved").and_then(Value::as_i64).unwrap_or(0);
        if n > 0 {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[M2-fold] conv={lid}  folded {n} cold observation results \
                     (~{saved} tokens saved; structured fact preserved)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        } else {
            obj.insert("logMessage".into(), Value::Null);
            obj.insert("logLevel".into(), Value::Null);
        }
    }
    plan
}

/// Attach `{logMessage, logLevel}` to `plan_adaptive_hot_tail` output.
pub fn plan_adaptive_hot_tail_with_log(
    messages: &[Value],
    budget: usize,
    micro_compact_threshold: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_adaptive_hot_tail(
        messages,
        budget,
        micro_compact_threshold,
        cache_prefix_count,
        ignore_cache_prefix,
    );
    let lid = log_id(conv_id);
    if let Some(obj) = plan.as_object_mut() {
        let n = obj
            .get("mutations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let saved = obj.get("tokensSaved").and_then(Value::as_i64).unwrap_or(0);
        if n > 0 {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[OC-adaptive] conv={lid}  compacted {n} cold tool results \
                     outside {budget}-token hot tail (~{saved} tokens saved)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        } else {
            obj.insert("logMessage".into(), Value::Null);
            obj.insert("logLevel".into(), Value::Null);
        }
    }
    plan
}

/// Attach `{logMessage, logLevel}` to `plan_prune_hermes` output.
pub fn plan_prune_hermes_with_log(
    messages: &[Value],
    protect_tokens: usize,
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_prune_hermes(
        messages,
        protect_tokens,
        cache_prefix_count,
        ignore_cache_prefix,
    );
    let lid = log_id(conv_id);
    if let Some(obj) = plan.as_object_mut() {
        let n = obj
            .get("mutations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        if n > 0 {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[Hermes-prune] conv={lid} stubbed {n} old tool outputs"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        } else {
            obj.insert("logMessage".into(), Value::Null);
            obj.insert("logLevel".into(), Value::Null);
        }
    }
    plan
}

/// Attach `{logMessage, logLevel}` to `plan_prune_opencode` output.
pub fn plan_prune_opencode_with_log(
    messages: &[Value],
    cache_prefix_count: usize,
    ignore_cache_prefix: bool,
    conv_id: &str,
) -> Value {
    let mut plan = plan_prune_opencode(messages, cache_prefix_count, ignore_cache_prefix);
    let lid = log_id(conv_id);
    if let Some(obj) = plan.as_object_mut() {
        let n = obj
            .get("mutations")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        let reclaim = obj.get("reclaim").and_then(Value::as_u64).unwrap_or(0);
        if n == 0 {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[OCprune] conv={lid} reclaim={reclaim} < 20000 — skip"
                )),
            );
            obj.insert("logLevel".into(), Value::String("debug".into()));
        } else {
            obj.insert(
                "logMessage".into(),
                Value::String(format!(
                    "[OCprune] conv={lid} pruned {n} tool outputs (reclaim≈{reclaim} ≥ 20000)"
                )),
            );
            obj.insert("logLevel".into(), Value::String("info".into()));
        }
    }
    plan
}
