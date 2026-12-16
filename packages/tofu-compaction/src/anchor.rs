//! Layer 2 anchoring, boundary, intra-turn folding & file-access extraction (`_layer2/_anchor`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

use crate::common::{
    adjacent_tool_call_result_pairs, estimate_msg_tokens, is_request_message, json_dumps_spaced,
    obj_truthy, py_is_truthy, user_text, val_to_py_str_or_empty, COMPACT_TOOL_NAME,
};
use crate::handoff::{apiform_tool_rounds, is_compaction_handoff};
use crate::history::{collect_history_entries, history_entries};

pub const MAX_PRESERVE_TURNS: usize = 16;
pub const INTRA_TURN_HOT_ROUNDS: usize = 8;

pub fn objective_anchor_index(messages: &[Value]) -> Option<usize> {
    for (i, m) in messages.iter().enumerate() {
        if history_entries(m).iter().any(|e| {
            e.as_object()
                .and_then(|o| o.get("kind"))
                .and_then(Value::as_str)
                == Some("opening_request")
        }) {
            return Some(i);
        }
        if !is_request_message(m) {
            continue;
        }
        let Some(content) = m.as_object().and_then(|o| o.get("content")) else {
            continue;
        };
        match content {
            Value::String(s) => {
                if !s.trim().is_empty() {
                    return Some(i);
                }
            }
            Value::Array(blocks) => {
                for b in blocks {
                    let Some(bobj) = b.as_object() else {
                        continue;
                    };
                    if bobj.get("type").and_then(Value::as_str) == Some("text") {
                        if bobj
                            .get("text")
                            .and_then(Value::as_str)
                            .is_some_and(|t| !t.trim().is_empty())
                        {
                            return Some(i);
                        }
                    } else {
                        return Some(i);
                    }
                }
            }
            other if py_is_truthy(other) => return Some(i),
            _ => {}
        }
    }
    None
}

pub fn extract_current_query(messages: &[Value]) -> String {
    for msg in messages.iter().rev() {
        if is_request_message(msg) {
            return user_text(msg);
        }
    }
    String::new()
}

pub fn extract_objective_anchor_text(messages: &[Value]) -> String {
    let Some(idx) = objective_anchor_index(messages) else {
        return String::new();
    };
    let msg = &messages[idx];
    let entries = history_entries(msg);
    let opening = entries.iter().find(|e| {
        e.as_object()
            .and_then(|o| o.get("kind"))
            .and_then(Value::as_str)
            == Some("opening_request")
    });
    let text = match opening {
        Some(e) => user_text(e),
        None => user_text(msg),
    };
    if text.is_empty() {
        "[The primary request contains non-text attachment content.]".to_owned()
    } else {
        text
    }
}

pub fn collect_user_verbatim(
    old_messages: &[Value],
    budget_tokens: i64,
    max_messages: i64,
) -> Vec<String> {
    collect_history_entries(old_messages, None, budget_tokens, max_messages)
        .into_iter()
        .map(|e| user_text(&e))
        .filter(|t| !t.trim().is_empty())
        .collect()
}

pub fn find_turn_boundary(
    messages: &[Value],
    budget_tokens: Option<f64>,
    max_turns: usize,
) -> usize {
    let user_idx: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_request_message(m))
        .map(|(i, _)| i)
        .collect();
    if user_idx.is_empty() {
        return messages.len();
    }
    let budget = budget_tokens.unwrap_or(f64::INFINITY);
    let n_turns = user_idx.len();
    let cur_start = user_idx[n_turns - 1];
    let cur_end = messages.len();
    let mut boundary = cur_start;
    let mut preserved_tokens: usize = messages[cur_start..cur_end]
        .iter()
        .map(estimate_msg_tokens)
        .sum();
    for (preserved_turn_count, k) in (1usize..).zip((0..n_turns.saturating_sub(1)).rev()) {
        if preserved_turn_count >= max_turns {
            break;
        }
        let start = user_idx[k];
        let end = user_idx[k + 1];
        let tt: usize = messages[start..end].iter().map(estimate_msg_tokens).sum();
        let Some(total) = preserved_tokens.checked_add(tt) else {
            break;
        };
        if total as f64 > budget {
            break;
        }
        boundary = start;
        preserved_tokens = total;
    }
    boundary
}

/// Split round count into `(cold_count, hot_count)` given per-round costs when budgeted.
pub fn split_cold_rounds_counts(
    round_count: usize,
    hot_rounds: usize,
    hot_budget_tokens: Option<i64>,
    base_tokens: i64,
    round_costs: Option<&[i64]>,
) -> (usize, usize) {
    let hot_cap = hot_rounds.max(1);
    let Some(budget_tokens) = hot_budget_tokens else {
        if round_count <= hot_cap {
            return (0, round_count);
        }
        return (round_count - hot_cap, hot_cap);
    };
    if round_count == 0 {
        return (0, 0);
    }
    let budget = budget_tokens.max(1);
    let mut spent = base_tokens.max(0);
    let mut keep_count = 0usize;
    let tail_start = round_count.saturating_sub(hot_cap);
    let costs = round_costs.unwrap_or(&[]);
    for idx in (tail_start..round_count).rev() {
        let rt = costs.get(idx).copied().unwrap_or(0).max(0);
        if keep_count > 0 && spent + rt > budget {
            break;
        }
        spent += rt;
        keep_count += 1;
    }
    (round_count - keep_count, keep_count)
}

/// Returns `(kept_indices, cold_indices)` for `_fold_recent_intra_turn`.
pub fn fold_recent_intra_turn_indices(
    recent_messages: &[Value],
    hot_rounds: usize,
    hot_budget_tokens: Option<i64>,
) -> (Vec<usize>, Vec<usize>) {
    let rounds = apiform_tool_rounds(recent_messages);
    let cold_count = if hot_budget_tokens.is_none() {
        split_cold_rounds_counts(rounds.len(), hot_rounds, None, 0, None).0
    } else {
        let mut round_indices = HashSet::new();
        for &(s, e) in &rounds {
            for i in s..e {
                round_indices.insert(i);
            }
        }
        let base_tokens: i64 = recent_messages
            .iter()
            .enumerate()
            .filter(|(i, _)| !round_indices.contains(i))
            .map(|(_, m)| estimate_msg_tokens(m) as i64)
            .sum();
        let costs: Vec<i64> = rounds
            .iter()
            .map(|&(s, e)| {
                recent_messages[s..e]
                    .iter()
                    .map(|m| estimate_msg_tokens(m) as i64)
                    .sum()
            })
            .collect();
        split_cold_rounds_counts(
            rounds.len(),
            hot_rounds,
            hot_budget_tokens,
            base_tokens,
            Some(&costs),
        )
        .0
    };

    if cold_count == 0 {
        return ((0..recent_messages.len()).collect(), Vec::new());
    }
    let mut cold_set = HashSet::new();
    for &(s, e) in &rounds[..cold_count] {
        for i in s..e {
            cold_set.insert(i);
        }
    }
    let kept: Vec<usize> = (0..recent_messages.len())
        .filter(|i| !cold_set.contains(i))
        .collect();
    let mut cold: Vec<usize> = cold_set.into_iter().collect();
    cold.sort_unstable();
    (kept, cold)
}

/// Exact port of `_plan_cross_turn_tail`, returning `(boundary, recent_indices, cold_indices)`.
pub fn plan_cross_turn_tail_indices(
    messages: &[Value],
    budget_tokens: i64,
    max_turns: usize,
) -> (usize, Vec<usize>, Vec<usize>) {
    let spans = apiform_tool_rounds(messages);
    let mut execution_indices: HashMap<(usize, usize), HashSet<usize>> = HashMap::new();
    let mut round_indices: HashSet<usize> = HashSet::new();
    let mut previous_end = 0usize;

    for &(start, end) in &spans {
        let mut indices: HashSet<usize> = (start..end).collect();
        for (i, msg) in messages.iter().enumerate().take(start).skip(previous_end) {
            let Some(mobj) = msg.as_object() else {
                continue;
            };
            let is_asst = mobj.get("role").and_then(Value::as_str) == Some("assistant");
            let is_nonhuman_inbox = obj_truthy(mobj, "_isInboxInject") && !is_request_message(msg);
            if (is_asst || is_nonhuman_inbox)
                && !obj_truthy(mobj, "_contextComposer")
                && !obj_truthy(mobj, "_isMeta")
                && history_entries(msg).is_empty()
                && !is_compaction_handoff(msg)
            {
                indices.insert(i);
            }
        }
        round_indices.extend(indices.iter().copied());
        execution_indices.insert((start, end), indices);
        previous_end = end;
    }

    let live_starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_request_message(m))
        .map(|(i, _)| i)
        .collect();
    let Some(&last_live_start) = live_starts.last() else {
        return (messages.len(), Vec::new(), Vec::new());
    };
    let starts: Vec<usize> = messages
        .iter()
        .enumerate()
        .filter(|(_, m)| is_request_message(m) || !history_entries(m).is_empty())
        .map(|(i, _)| i)
        .collect();
    let costs: Vec<i64> = messages
        .iter()
        .map(|m| estimate_msg_tokens(m) as i64)
        .collect();
    let mut shells: Vec<i64> = costs
        .iter()
        .enumerate()
        .map(|(i, &c)| if round_indices.contains(&i) { 0 } else { c })
        .collect();

    let mut candidates: Vec<(usize, usize)> = Vec::new();
    let mut protected: Vec<(usize, usize)> = Vec::new();
    let mut synthetic: Vec<(usize, usize)> = Vec::new();

    for &(start, end) in &spans {
        let calls = messages[start]
            .as_object()
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let pairs_len = adjacent_tool_call_result_pairs(&messages[start..end]).len();
        let complete = pairs_len == calls.len() && calls.len() == end - start - 1;
        if !complete {
            protected.push((start, end));
            let sum_exec: i64 = execution_indices[&(start, end)]
                .iter()
                .map(|&i| costs[i])
                .sum();
            shells[start] = sum_exec;
        } else if calls.iter().all(|c| {
            c.as_object()
                .and_then(|co| co.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                == Some(COMPACT_TOOL_NAME)
        }) {
            synthetic.push((start, end));
        } else {
            candidates.push((start, end));
        }
    }

    let mut prefix: Vec<i64> = Vec::with_capacity(shells.len() + 1);
    let mut running_prefix = 0i64;
    prefix.push(running_prefix);
    for &c in &shells {
        running_prefix += c;
        prefix.push(running_prefix);
    }

    let turn_start = |index: usize| -> usize {
        let pos = starts.partition_point(|&s| s <= index);
        if pos == 0 {
            starts[0]
        } else {
            starts[pos - 1]
        }
    };

    let mut floor = last_live_start;
    for &(start, _) in &protected {
        floor = floor.min(turn_start(start));
    }

    // Replicate `_split_cold_rounds` stateful `round_cost` closure walking backwards from `candidates[-INTRA_TURN_HOT_ROUNDS:]`
    let mut shell_start = floor;
    let base_tokens = running_prefix - prefix[floor];
    let budget = budget_tokens.max(1);
    let mut spent = base_tokens.max(0);
    let mut keep_count = 0usize;
    let hot_cap = INTRA_TURN_HOT_ROUNDS.max(1);
    let tail_start = candidates.len().saturating_sub(hot_cap);
    for &span in candidates[tail_start..].iter().rev() {
        let enclosing = shell_start.min(turn_start(span.0));
        let extra = prefix[shell_start] - prefix[enclosing];
        shell_start = enclosing;
        let span_cost: i64 = execution_indices[&span]
            .iter()
            .map(|&i| costs[i])
            .sum::<i64>()
            + extra;
        let rt = span_cost.max(0);
        if keep_count > 0 && spent + rt > budget {
            break;
        }
        spent += rt;
        keep_count += 1;
    }
    let cold_len = candidates.len() - keep_count;
    let cold = &candidates[..cold_len];
    let hot = &candidates[cold_len..];

    let mut boundary =
        find_turn_boundary(messages, Some(budget_tokens as f64), max_turns).min(floor);
    for &(start, _) in hot {
        boundary = boundary.min(turn_start(start));
    }

    let mut cold_set: HashSet<usize> = HashSet::new();
    for &span in cold.iter().chain(synthetic.iter()) {
        for &i in &execution_indices[&span] {
            if i >= boundary {
                cold_set.insert(i);
            }
        }
    }
    let recent_indices: Vec<usize> = (boundary..messages.len())
        .filter(|i| !cold_set.contains(i))
        .collect();
    let mut cold_indices: Vec<usize> = cold_set.into_iter().collect();
    cold_indices.sort_unstable();
    (boundary, recent_indices, cold_indices)
}

pub fn coerce_spec_list(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(arr) => arr.clone(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Vec::new();
            }
            match serde_json::from_str::<Value>(trimmed) {
                Ok(Value::Array(arr)) => arr,
                _ => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// Exact port of `posixpath.normpath`.
pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() {
        return ".".to_owned();
    }
    let initial_slashes = if path.starts_with('/') {
        if path.starts_with("//") && !path.starts_with("///") {
            2
        } else {
            1
        }
    } else {
        0
    };
    let mut new_comps: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp != ".."
            || (initial_slashes == 0 && new_comps.is_empty())
            || new_comps.last() == Some(&"..")
        {
            new_comps.push(comp);
        } else if !new_comps.is_empty() {
            new_comps.pop();
        }
    }
    let mut result = "/".repeat(initial_slashes);
    result.push_str(&new_comps.join("/"));
    if result.is_empty() {
        ".".to_owned()
    } else {
        result
    }
}

pub fn normalise_recent_file_path(value: &Value, persist_dir_base: &str) -> String {
    let Some(s) = value.as_str() else {
        return String::new();
    };
    let raw = s.trim().replace('\\', "/");
    if raw.is_empty() {
        return String::new();
    }
    let normalised = posix_normpath(&raw);
    if normalised.is_empty() || normalised == "." {
        return String::new();
    }
    let persist_root = persist_dir_base
        .trim()
        .replace('\\', "/")
        .trim_matches('/')
        .to_owned();
    let path_with_edges = format!("/{}/", normalised.trim_start_matches('/'));
    let persist_parts: Vec<&str> = persist_root.split('/').filter(|p| !p.is_empty()).collect();
    let mut markers: Vec<String> = vec![persist_root.clone()];
    if persist_parts.len() >= 2 {
        markers.push(persist_parts[persist_parts.len() - 2..].join("/"));
    }
    if markers
        .iter()
        .any(|m| !m.is_empty() && path_with_edges.contains(&format!("/{m}/")))
    {
        return String::new();
    }
    normalised
}

fn read_files_err_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?im)^(?:\[\d+\]\s*)?(?:Error\b|File not found\b|\[Binary file:|\[Unverified file read:)",
        )
        .expect("valid regex")
    })
}

fn read_files_banner_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^=== .+ ===(?:\n|$)").expect("valid regex"))
}

fn edit_success_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(?:Applied|Inserted)\s+(?:[1-9]\d*/\d+\s|diff\b|content\b)")
            .expect("valid regex")
    })
}

/// Exact port of `lib.tasks_pkg.handlers._read_gate._result_indicates_success`.
pub fn result_indicates_success(name: &str, result_text: &str) -> bool {
    if result_text.trim().is_empty() {
        return false;
    }
    let s = result_text.trim_start();
    if name == "read_files" || name == "read_file" {
        if read_files_err_re().is_match(s) {
            return false;
        }
        return s.starts_with("File: ") || read_files_banner_re().is_match(s);
    }
    if name == "write_file" {
        return [
            "File created",
            "File written",
            "File updated",
            "File appended",
            "Wrote ",
            "Appended ",
        ]
        .iter()
        .any(|p| s.starts_with(p));
    }
    edit_success_re().is_match(s)
}

fn is_error_status(s: &str) -> bool {
    matches!(
        s.to_lowercase().as_str(),
        "error" | "failed" | "failure" | "rejected"
    )
}

/// Returns `(assistant_msg_idx, call_idx)` positions of file tool calls with adjacent successful results.
pub fn successful_file_tool_call_positions(messages: &[Value]) -> HashSet<(usize, usize)> {
    let mut successful = HashSet::new();
    for (ai, ci, ri) in adjacent_tool_call_result_pairs(messages) {
        let Some(mobj) = messages[ri].as_object() else {
            continue;
        };
        if obj_truthy(mobj, "isError")
            || obj_truthy(mobj, "is_error")
            || is_error_status(&val_to_py_str_or_empty(mobj.get("status")))
        {
            continue;
        }
        let content_str: String = match mobj.get("content") {
            Some(Value::Object(cobj)) => {
                if obj_truthy(cobj, "isError")
                    || obj_truthy(cobj, "is_error")
                    || cobj.get("ok") == Some(&Value::Bool(false))
                    || is_error_status(&val_to_py_str_or_empty(cobj.get("status")))
                {
                    continue;
                }
                json_dumps_spaced(&Value::Object(cobj.clone()))
            }
            Some(Value::Array(arr)) => json_dumps_spaced(&Value::Array(arr.clone())),
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };
        let stripped = content_str.trim_start();
        if stripped.starts_with('{') {
            if let Ok(Value::Object(env)) = serde_json::from_str::<Value>(&content_str) {
                if obj_truthy(&env, "isError")
                    || obj_truthy(&env, "is_error")
                    || env.get("ok") == Some(&Value::Bool(false))
                    || is_error_status(&val_to_py_str_or_empty(env.get("status")))
                {
                    continue;
                }
            }
        }
        let call = messages[ai]
            .as_object()
            .and_then(|a| a.get("tool_calls"))
            .and_then(Value::as_array)
            .and_then(|cs| cs.get(ci));
        let fn_obj = call
            .and_then(Value::as_object)
            .and_then(|c| c.get("function"))
            .and_then(Value::as_object);
        let msg_name = val_to_py_str_or_empty(mobj.get("name"));
        let tool_name = if !msg_name.trim().is_empty() {
            msg_name.trim().to_owned()
        } else if let Some(fo) = fn_obj {
            val_to_py_str_or_empty(fo.get("name")).trim().to_owned()
        } else {
            String::new()
        };
        if result_indicates_success(&tool_name, &content_str) {
            successful.insert((ai, ci));
        }
    }
    successful
}

fn push_recent_file_path(
    val: &Value,
    cap: usize,
    persist_dir_base: &str,
    files_seen: &mut Vec<String>,
    files_set: &mut HashSet<String>,
) {
    if files_seen.len() >= cap {
        return;
    }
    let p = normalise_recent_file_path(val, persist_dir_base);
    if !p.is_empty() && files_set.insert(p.clone()) {
        files_seen.push(p);
    }
}

pub fn extract_recently_accessed_files(
    messages: &[Value],
    max_files: i64,
    persist_dir_base: &str,
) -> Vec<String> {
    let cap = max_files.max(0) as usize;
    if cap == 0 {
        return Vec::new();
    }
    let mut files_seen: Vec<String> = Vec::new();
    let mut files_set: HashSet<String> = HashSet::new();
    let successful_calls = successful_file_tool_call_positions(messages);

    for (mi, msg) in messages.iter().enumerate().rev() {
        if files_seen.len() >= cap {
            break;
        }
        let Some(calls) = msg
            .as_object()
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        for (ci, tc) in calls.iter().enumerate() {
            if files_seen.len() >= cap {
                break;
            }
            let Some(tcobj) = tc.as_object() else {
                continue;
            };
            let fn_obj = tcobj.get("function").and_then(Value::as_object);
            let fn_name = fn_obj
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !matches!(
                fn_name,
                "read_files"
                    | "read_file"
                    | "write_file"
                    | "edit_file"
                    | "apply_diff"
                    | "apply_diffs"
                    | "insert_content"
                    | "insert_contents"
            ) {
                continue;
            }
            let call_id = val_to_py_str_or_empty(tcobj.get("id")).trim().to_owned();
            if !call_id.is_empty() && !successful_calls.contains(&(mi, ci)) {
                continue;
            }
            let args_raw = fn_obj
                .and_then(|f| f.get("arguments"))
                .and_then(Value::as_str)
                .unwrap_or("{}");
            let Ok(Value::Object(args)) = serde_json::from_str::<Value>(args_raw) else {
                continue;
            };
            if fn_name == "read_files" {
                let reads_val = args.get("reads").unwrap_or(&Value::Null);
                for spec in coerce_spec_list(reads_val) {
                    if files_seen.len() >= cap {
                        break;
                    }
                    match spec {
                        Value::Object(sobj) => {
                            if let Some(p) = sobj.get("path") {
                                push_recent_file_path(
                                    p,
                                    cap,
                                    persist_dir_base,
                                    &mut files_seen,
                                    &mut files_set,
                                );
                            }
                        }
                        Value::String(s) => {
                            push_recent_file_path(
                                &Value::String(s.trim().to_owned()),
                                cap,
                                persist_dir_base,
                                &mut files_seen,
                                &mut files_set,
                            );
                        }
                        _ => {}
                    }
                }
            } else if matches!(fn_name, "edit_file" | "apply_diff" | "apply_diffs")
                && args.get("edits").is_some_and(py_is_truthy)
            {
                let fallback_path = args
                    .get("path")
                    .cloned()
                    .unwrap_or_else(|| Value::String(String::new()));
                for edit in coerce_spec_list(args.get("edits").unwrap_or(&Value::Null)) {
                    if files_seen.len() >= cap {
                        break;
                    }
                    if let Some(eobj) = edit.as_object() {
                        let p = eobj
                            .get("path")
                            .filter(|v| py_is_truthy(v))
                            .unwrap_or(&fallback_path);
                        push_recent_file_path(
                            p,
                            cap,
                            persist_dir_base,
                            &mut files_seen,
                            &mut files_set,
                        );
                    }
                }
            } else if matches!(fn_name, "insert_content" | "insert_contents")
                && args.get("edits").is_some_and(py_is_truthy)
            {
                for edit in coerce_spec_list(args.get("edits").unwrap_or(&Value::Null)) {
                    if files_seen.len() >= cap {
                        break;
                    }
                    if let Some(eobj) = edit.as_object() {
                        if let Some(p) = eobj.get("path") {
                            push_recent_file_path(
                                p,
                                cap,
                                persist_dir_base,
                                &mut files_seen,
                                &mut files_set,
                            );
                        }
                    }
                }
            } else if let Some(p) = args.get("path") {
                push_recent_file_path(p, cap, persist_dir_base, &mut files_seen, &mut files_set);
            }
        }
    }
    files_seen
}
