//! Manual `/compact` pure planning, folding, rebuilding & fingerprinting (`_manual.py`).

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::anchor::{objective_anchor_index, split_cold_rounds_counts};
use crate::common::{canonical_json_spaced, is_request_message, py_is_truthy};
use crate::history::collect_history_entries;

pub fn system_end(raw_messages: &[Value]) -> usize {
    let mut end = 0usize;
    for m in raw_messages {
        let role = m
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "system" || role == "developer" {
            end += 1;
        } else {
            break;
        }
    }
    end
}

pub fn complete_raw_round(round_value: &Value) -> bool {
    let Some(obj) = round_value.as_object() else {
        return false;
    };
    obj.get("toolCallId").is_some_and(py_is_truthy)
        && obj.contains_key("toolContent")
        && !obj.get("toolContent").unwrap().is_null()
        && !matches!(
            obj.get("status").and_then(Value::as_str),
            Some("running" | "pending")
        )
}

/// Manual compaction reserves thirty percent of the available input for recent Turns.
pub fn manual_preserve_budget(input_window: u64) -> i64 {
    ((input_window.saturating_mul(3) / 10) as i64).max(1)
}

/// Compute `_raw_turn_boundary` given pre-measured per-turn token costs.
pub fn raw_turn_boundary_from_costs(
    user_indices: &[usize],
    turn_costs: &[i64],
    total_len: usize,
    budget_tokens: i64,
    max_turns: usize,
) -> usize {
    if user_indices.is_empty() {
        return total_len;
    }
    let n = user_indices.len();
    let mut boundary = user_indices[n - 1];
    // A missing cost is unknown, not free: preservation stops at the first
    // turn whose cost was not measured, because fitting the budget cannot
    // be proven for it. The newest turn is always preserved (its cost may
    // exceed the budget on its own; admission refuses downstream instead).
    let mut preserved = turn_costs.get(n - 1).copied().unwrap_or(0);
    for (count, k) in (1usize..).zip((0..n.saturating_sub(1)).rev()) {
        if count >= max_turns {
            break;
        }
        let Some(tt) = turn_costs.get(k).copied() else {
            break;
        };
        let Some(total) = preserved.checked_add(tt) else {
            break;
        };
        if total > budget_tokens {
            break;
        }
        boundary = user_indices[k];
        preserved = total;
    }
    boundary
}

/// Extract candidates, shells, `user_start`, and `incomplete_start` for `_select_global_hot_rounds`.
pub fn prepare_global_hot_rounds(raw_messages: &[Value]) -> Value {
    let mut candidates: Vec<Value> = Vec::new();
    let mut shells: Vec<Value> = Vec::with_capacity(raw_messages.len());
    let mut user_start: Option<usize> = None;
    let mut incomplete_start: Option<usize> = None;

    for (index, message) in raw_messages.iter().enumerate() {
        let mut copied = message.as_object().cloned().unwrap_or_default();
        if is_request_message(message) {
            user_start = Some(index);
        }
        if copied.get("role").and_then(Value::as_str) == Some("assistant") {
            let mut retained: Vec<Value> = Vec::new();
            if let Some(rounds) = copied.get("toolRounds").and_then(Value::as_array) {
                for (ridx, val) in rounds.iter().enumerate() {
                    if !complete_raw_round(val) {
                        retained.push(val.clone());
                        if let Some(us) = user_start {
                            incomplete_start = Some(incomplete_start.map_or(us, |cur| cur.min(us)));
                        }
                    } else if val
                        .as_object()
                        .and_then(|o| o.get("toolName"))
                        .and_then(Value::as_str)
                        != Some("context_compact")
                    {
                        if let Some(us) = user_start {
                            candidates.push(json!([index, ridx, us, val]));
                        }
                    }
                }
            }
            copied.insert("toolRounds".into(), Value::Array(retained));
        }
        shells.push(Value::Object(copied));
    }

    json!({
        "candidates": candidates,
        "shells": shells,
        "userStart": user_start,
        "incompleteStart": incomplete_start,
    })
}

/// Exact port of `_manual._collect_reserve_folds`.
pub fn collect_reserve_folds(
    reserve_raw: &[Value],
    selected_hot: &HashSet<(usize, usize)>,
    raw_offset: usize,
) -> Vec<Value> {
    let mut folds = Vec::new();
    for (index, message) in reserve_raw.iter().enumerate() {
        let Some(mobj) = message.as_object() else {
            continue;
        };
        if mobj.get("role").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let mut cold: Vec<Value> = Vec::new();
        let mut hot: Vec<Value> = Vec::new();
        if let Some(rounds) = mobj.get("toolRounds").and_then(Value::as_array) {
            for (ridx, val) in rounds.iter().enumerate() {
                let keep =
                    !complete_raw_round(val) || selected_hot.contains(&(index + raw_offset, ridx));
                if keep {
                    hot.push(val.clone());
                } else {
                    cold.push(val.clone());
                }
            }
        }
        if !cold.is_empty() {
            folds.push(json!({
                "asst_idx": index,
                "cold_rounds": cold,
                "hot_rounds": hot,
            }));
        }
    }
    folds
}

/// Pure plan assembly for `plan_manual_compaction` after boundaries & selected_hot are computed.
pub fn assemble_manual_plan_indices(
    raw_messages: &[Value],
    boundary: usize,
    selected_hot: &HashSet<(usize, usize)>,
) -> Value {
    // Callers pass a turn boundary inside the transcript; clamp rather than
    // panic on a stale or foreign boundary (the slices below use `take`
    // for the prefix but index `boundary..` for the reserve).
    let boundary = boundary.min(raw_messages.len());
    let sys_end = system_end(raw_messages);
    let anchor_idx_opt =
        objective_anchor_index(raw_messages).filter(|&ai| sys_end <= ai && ai < boundary);

    let mut system_indices: Vec<usize> = Vec::new();
    for (k, m) in raw_messages.iter().enumerate().take(boundary) {
        let role = m
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "system" || role == "developer" {
            system_indices.push(k);
        }
    }

    let mut old_indices: Vec<usize> = Vec::new();
    for (k, m) in raw_messages.iter().enumerate().take(boundary).skip(sys_end) {
        if anchor_idx_opt == Some(k) {
            continue;
        }
        let role = m
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if role == "system" || role == "developer" {
            continue;
        }
        old_indices.push(k);
    }

    let old_raw: Vec<Value> = old_indices
        .iter()
        .map(|&k| raw_messages[k].clone())
        .collect();
    let mut retained_contents: Vec<Value> = collect_history_entries(&old_raw, None, 4096, 8)
        .into_iter()
        .filter_map(|e| e.get("content").cloned())
        .collect();

    let mut retained_user_indices: Vec<usize> = Vec::new();
    for &k in old_indices.iter().rev() {
        let msg = &raw_messages[k];
        if is_request_message(msg) {
            let content = msg.as_object().and_then(|o| o.get("content"));
            if let Some(c) = content {
                if let Some(pos) = retained_contents.iter().position(|rc| rc == c) {
                    retained_user_indices.push(k);
                    retained_contents.remove(pos);
                }
            }
        }
    }
    retained_user_indices.reverse();

    let reserve_raw = &raw_messages[boundary..];
    let intra_folds = collect_reserve_folds(reserve_raw, selected_hot, boundary);

    if !old_indices.is_empty() {
        return json!({
            "mode": "turns",
            "system_end": sys_end,
            "boundary": boundary,
            "anchor_idx": anchor_idx_opt,
            "retained_user_indices": retained_user_indices,
            "old_indices": old_indices,
            "system_indices": system_indices,
            "intra_folds": intra_folds,
        });
    }
    if intra_folds.is_empty() {
        return Value::Null;
    }
    json!({
        "mode": "intra_turn",
        "system_end": sys_end,
        "boundary": boundary,
        "anchor_idx": null,
        "retained_user_indices": [],
        "old_indices": [],
        "system_indices": system_indices,
        "intra_folds": intra_folds,
    })
}

pub fn build_summary_message(
    summary_text: &str,
    summary_header: &str,
    archive_id: Option<&Value>,
    tokens_after: i64,
    ts_sec: i64,
    ts_ms: i64,
) -> Value {
    let arch = archive_id.cloned().unwrap_or(Value::Null);
    json!({
        "role": "assistant",
        "content": format!("{summary_header}\n\n{summary_text}"),
        "_isCompactionSummary": true,
        "_compactionArchiveId": arch.clone(),
        "_estimatedPromptTokens": tokens_after,
        "_compactions": [{
            "archiveId": arch,
            "trigger": "manual",
            "tokenCountKind": "estimated",
            "snapshotKind": "pre_compaction_transcript",
            "ts": ts_sec,
        }],
        "timestamp": ts_ms,
    })
}

pub fn msgs_fingerprint(msgs: &[Value]) -> String {
    canonical_json_spaced(&Value::Array(msgs.to_vec()))
}

pub fn fold_watermark(boundary: usize, intra_folds: &[Value]) -> usize {
    let mut watermark = boundary;
    for f in intra_folds {
        if let Some(aidx) = f
            .as_object()
            .and_then(|o| o.get("asst_idx"))
            .and_then(Value::as_u64)
        {
            watermark = watermark.max(boundary + aidx as usize + 1);
        }
    }
    watermark
}

pub fn split_cold_rounds_hot_counts(
    round_count: usize,
    hot_rounds: usize,
    hot_budget_tokens: Option<i64>,
    base_tokens: i64,
    costs: Option<&[i64]>,
) -> (usize, usize) {
    split_cold_rounds_counts(
        round_count,
        hot_rounds,
        hot_budget_tokens,
        base_tokens,
        costs,
    )
}
