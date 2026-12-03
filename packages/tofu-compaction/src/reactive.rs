//! Reactive compaction helpers (`_reactive/_measure.py`, `_strip.py`, `_headtrunc.py`).

use std::collections::{BTreeMap, HashMap, HashSet};

use serde_json::{json, Value};

use crate::anchor::objective_anchor_index;
use crate::common::{
    adjacent_tool_call_result_pairs, char_len, char_prefix, char_suffix, estimate_msg_tokens,
    estimate_total_tokens, format_commas, is_request_message, json_dumps_spaced, obj_truthy,
    py_is_truthy, py_round, COMPACT_TOOL_NAME,
};
use crate::handoff::{
    apiform_tool_rounds, is_compaction_handoff, latest_continuation_message_indices,
};
use crate::history::{history_entries, replace_history_blocks};

/// Exact port of `_reactive/_measure._estimate_wire_bytes`.
pub fn estimate_wire_bytes(messages: &[Value]) -> usize {
    json_dumps_spaced(&Value::Array(messages.to_vec())).len()
}

/// Exact port of `_reactive/_strip._strip_images_aggressive`.
pub fn plan_strip_images_aggressive(messages: &[Value], keep_tail: usize) -> Value {
    let mut image_positions: Vec<(usize, usize)> = Vec::new();
    for (mi, msg) in messages.iter().enumerate() {
        if let Some(blocks) = msg
            .as_object()
            .and_then(|o| o.get("content"))
            .and_then(Value::as_array)
        {
            for (bi, blk) in blocks.iter().enumerate() {
                if blk
                    .as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("image_url")
                {
                    image_positions.push((mi, bi));
                }
            }
        }
    }
    if image_positions.len() <= keep_tail {
        return json!({"mutations": [], "stripped": 0, "bytesFreed": 0});
    }
    let to_strip = if keep_tail > 0 {
        &image_positions[..image_positions.len() - keep_tail]
    } else {
        &image_positions[..]
    };

    let mut by_msg: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for &(mi, bi) in to_strip {
        by_msg.entry(mi).or_default().push(bi);
    }

    let placeholder = json!({
        "type": "text",
        "text": "[image removed during emergency compaction — ask again if needed]",
    });

    let mut stripped = 0usize;
    let mut bytes_freed = 0usize;
    let mut mutations: Vec<Value> = Vec::new();

    for (mi, mut bi_list) in by_msg {
        let Some(orig_blocks) = messages[mi]
            .as_object()
            .and_then(|o| o.get("content"))
            .and_then(Value::as_array)
        else {
            continue;
        };
        let mut new_blocks = orig_blocks.clone();
        bi_list.sort_unstable_by(|a, b| b.cmp(a));
        let mut replacements: HashMap<usize, Value> = HashMap::new();
        for bi in bi_list {
            if bi >= new_blocks.len() {
                continue;
            }
            let is_img = new_blocks[bi]
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("image_url");
            if !is_img {
                continue;
            }
            if let Some(url) = new_blocks[bi]
                .as_object()
                .and_then(|o| o.get("image_url"))
                .and_then(Value::as_object)
                .and_then(|u| u.get("url"))
                .and_then(Value::as_str)
            {
                bytes_freed += char_len(url);
            }
            new_blocks[bi] = placeholder.clone();
            stripped += 1;
            replacements.insert(bi, placeholder.clone());
        }
        let updated_history = replace_history_blocks(&messages[mi], &replacements);
        mutations.push(json!({
            "idx": mi,
            "newContent": new_blocks,
            "newHistory": updated_history,
        }));
    }

    json!({
        "mutations": mutations,
        "stripped": stripped,
        "bytesFreed": bytes_freed,
    })
}

/// Exact port of `_reactive/_strip._truncate_largest_message`.
pub fn plan_truncate_largest_message(messages: &[Value], ceiling_chars: usize) -> Value {
    let summary_results: HashSet<usize> = latest_continuation_message_indices(messages)
        .into_iter()
        .collect();
    let mut worst_idx: isize = -1;
    let mut worst_len: usize = ceiling_chars;

    for (i, msg) in messages.iter().enumerate() {
        let Some(mobj) = msg.as_object() else {
            continue;
        };
        let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "system"
            || role == "developer"
            || summary_results.contains(&i)
            || is_compaction_handoff(msg)
            || is_request_message(msg)
            || !history_entries(msg).is_empty()
            || obj_truthy(mobj, "_contextComposer")
        {
            continue;
        }
        if let Some(s) = mobj.get("content").and_then(Value::as_str) {
            let l = char_len(s);
            if l > worst_len {
                worst_len = l;
                worst_idx = i as isize;
            }
        }
    }

    if worst_idx < 0 {
        return json!({"idx": -1, "freed": 0});
    }
    let idx = worst_idx as usize;
    let original = messages[idx]
        .as_object()
        .and_then(|o| o.get("content"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let orig_len = char_len(original);
    let head_budget = ((ceiling_chars as f64) * 0.70) as usize;
    let tail_budget = ((ceiling_chars as f64) * 0.25) as usize;
    let elided = orig_len as isize - head_budget as isize - tail_budget as isize;
    let clamped = format!(
        "{}\n\n... [⚠ {} chars elided by emergency reactive truncation — this single message was {} chars, likely binary/base64 decoded as text] ...\n\n{}",
        char_prefix(original, head_budget),
        format_commas(elided as i64),
        format_commas(orig_len as i64),
        char_suffix(original, tail_budget),
    );
    let new_len = char_len(&clamped);
    let freed = orig_len as isize - new_len as isize;
    json!({
        "idx": idx,
        "newContent": clamped,
        "freed": freed,
        "origLen": orig_len,
        "newLen": new_len,
    })
}

/// Exact port of `_reactive/_headtrunc._round_block_end`.
pub fn round_block_end(messages: &[Value], start: usize) -> usize {
    if start >= messages.len() {
        return messages.len();
    }
    let is_asst_tc = messages[start].as_object().is_some_and(|m| {
        m.get("role").and_then(Value::as_str) == Some("assistant")
            && m.get("tool_calls").is_some_and(py_is_truthy)
    });
    if is_asst_tc {
        let mut end = start + 1;
        while end < messages.len()
            && messages[end]
                .as_object()
                .and_then(|m| m.get("role"))
                .and_then(Value::as_str)
                == Some("tool")
        {
            end += 1;
        }
        return end;
    }
    start + 1
}

/// Exact port of `_reactive/_headtrunc._strip_leading_orphan_tools`, returning `(kept_indices, removed)`.
pub fn strip_leading_orphan_tools_indices(
    messages: &[Value],
    system_end: usize,
) -> (Vec<usize>, usize) {
    let mut i = system_end;
    let n = messages.len();
    while i < n {
        let Some(mobj) = messages[i].as_object() else {
            break;
        };
        let role = mobj.get("role").and_then(Value::as_str).unwrap_or("");
        if role == "tool" {
            break;
        }
        if role == "assistant" && mobj.get("tool_calls").is_some_and(py_is_truthy) {
            return ((0..n).collect(), 0);
        }
        i += 1;
    }
    let mut drop_end = i;
    while drop_end < n
        && messages[drop_end]
            .as_object()
            .and_then(|m| m.get("role"))
            .and_then(Value::as_str)
            == Some("tool")
    {
        drop_end += 1;
    }
    let removed = drop_end - i;
    if removed == 0 {
        return ((0..n).collect(), 0);
    }
    let mut kept = Vec::with_capacity(n - removed);
    kept.extend(0..i);
    kept.extend(drop_end..n);
    (kept, removed)
}

/// Exact port of `_reactive/_headtrunc._head_truncate_once`.
///
/// `required_composer_indices` are message indices carrying registry-required managed blocks
/// (evaluated in Python via `context_composer.registry.block_spec`).
#[allow(clippy::too_many_arguments)]
pub fn plan_head_truncate_once(
    messages: &[Value],
    required_composer_indices: &[usize],
    byte_target: Option<i64>,
    reported_token_count: Option<i64>,
    token_target: Option<i64>,
    context_limit: i64,
) -> Value {
    let mut system_end = 0usize;
    for (i, msg) in messages.iter().enumerate() {
        if msg
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            == Some("system")
        {
            system_end = i + 1;
        } else {
            break;
        }
    }

    let anchor = objective_anchor_index(messages);
    let current = (0..messages.len())
        .rev()
        .find(|&i| is_request_message(&messages[i]));

    let mut protected: HashSet<usize> = HashSet::new();
    for (i, msg) in messages.iter().enumerate() {
        let role = msg
            .as_object()
            .and_then(|o| o.get("role"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if anchor == Some(i)
            || current == Some(i)
            || !history_entries(msg).is_empty()
            || role == "system"
            || role == "developer"
        {
            protected.insert(i);
        }
    }
    for &idx in required_composer_indices {
        protected.insert(idx);
    }
    for idx in latest_continuation_message_indices(messages) {
        protected.insert(idx);
    }

    let mut newest_complete = false;
    for (start, end) in apiform_tool_rounds(messages).into_iter().rev() {
        let calls = messages[start]
            .as_object()
            .and_then(|m| m.get("tool_calls"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let complete = adjacent_tool_call_result_pairs(&messages[start..end]).len() == calls.len()
            && calls.len() == end - start - 1;
        let synthetic = calls.iter().all(|c| {
            c.as_object()
                .and_then(|co| co.get("function"))
                .and_then(Value::as_object)
                .and_then(|f| f.get("name"))
                .and_then(Value::as_str)
                == Some(COMPACT_TOOL_NAME)
        });
        if !complete || (!synthetic && !newest_complete) {
            for idx in start..end {
                protected.insert(idx);
            }
            if complete {
                newest_complete = true;
            }
        }
    }

    let mut kept_indices: Vec<usize> = (0..system_end).collect();
    let mut cursor = system_end;
    let mut follows_kept_call = false;

    let next_drop_block = |cursor: &mut usize,
                           follows_kept_call: &mut bool,
                           kept_indices: &mut Vec<usize>|
     -> Vec<usize> {
        while *cursor < messages.len() {
            let end = round_block_end(messages, *cursor);
            let block: Vec<usize> = (*cursor..end).collect();
            *cursor = end;
            let role = messages[block[0]]
                .as_object()
                .and_then(|o| o.get("role"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if *follows_kept_call && role == "tool" {
                kept_indices.extend(block);
                continue;
            }
            if !block.iter().any(|idx| protected.contains(idx)) {
                return block;
            }
            kept_indices.extend(&block);
            *follows_kept_call = role == "assistant"
                && messages[block[0]]
                    .as_object()
                    .and_then(|o| o.get("tool_calls"))
                    .is_some_and(py_is_truthy);
        }
        Vec::new()
    };

    if let Some(bt) = byte_target {
        let mut dropped = 0usize;
        let mut cur_bytes = estimate_wire_bytes(messages) as isize;
        while cur_bytes > bt as isize && messages.len() - dropped > system_end + 4 {
            let block = next_drop_block(&mut cursor, &mut follows_kept_call, &mut kept_indices);
            if block.is_empty() {
                break;
            }
            for &pi in &block {
                cur_bytes -= (json_dumps_spaced(&messages[pi]).len() + 2) as isize;
            }
            dropped += block.len();
        }
        let mut remaining_indices: Vec<usize> = if dropped > 0 {
            let mut rem = kept_indices;
            rem.extend(cursor..messages.len());
            rem
        } else {
            (0..messages.len()).collect()
        };
        let remaining_msgs: Vec<Value> = remaining_indices
            .iter()
            .map(|&i| messages[i].clone())
            .collect();
        let (post_orphan_rel, orphan_removed) =
            strip_leading_orphan_tools_indices(&remaining_msgs, system_end);
        if orphan_removed > 0 {
            remaining_indices = post_orphan_rel
                .into_iter()
                .map(|r| remaining_indices[r])
                .collect();
        }
        dropped += orphan_removed;
        let wire_now = if dropped > 0 {
            let final_msgs: Vec<Value> = remaining_indices
                .iter()
                .map(|&i| messages[i].clone())
                .collect();
            estimate_wire_bytes(&final_msgs)
        } else {
            0
        };
        return json!({
            "mode": "byte_target",
            "keptIndices": remaining_indices,
            "dropped": dropped,
            "orphanRemoved": orphan_removed,
            "wireNow": wire_now,
        });
    }

    let target: i64 = match token_target {
        Some(t) => t.max(1),
        None => ((context_limit as f64) * 0.60) as i64,
    };
    let target_measure: i64 = if token_target.is_some() {
        target
    } else if let Some(rep) = reported_token_count.filter(|&r| r > target) {
        let est_before = estimate_total_tokens(messages).max(1) as f64;
        let frac_to_drop = (rep - target) as f64 / rep as f64;
        (est_before * (1.0 - frac_to_drop)) as i64
    } else {
        target
    };

    let mut dropped = 0usize;
    let mut cur_tokens = estimate_total_tokens(messages) as i64;
    while cur_tokens > target_measure && messages.len() - dropped > system_end + 4 {
        let block = next_drop_block(&mut cursor, &mut follows_kept_call, &mut kept_indices);
        if block.is_empty() {
            break;
        }
        for &pi in &block {
            cur_tokens -= estimate_msg_tokens(&messages[pi]) as i64;
        }
        dropped += block.len();
    }

    let mut remaining_indices: Vec<usize> = if dropped > 0 {
        let mut rem = kept_indices;
        rem.extend(cursor..messages.len());
        rem
    } else {
        (0..messages.len()).collect()
    };
    let remaining_msgs: Vec<Value> = remaining_indices
        .iter()
        .map(|&i| messages[i].clone())
        .collect();
    let (post_orphan_rel, orphan_removed) =
        strip_leading_orphan_tools_indices(&remaining_msgs, system_end);
    if orphan_removed > 0 {
        remaining_indices = post_orphan_rel
            .into_iter()
            .map(|r| remaining_indices[r])
            .collect();
    }
    dropped += orphan_removed;

    json!({
        "mode": "token_target",
        "keptIndices": remaining_indices,
        "dropped": dropped,
        "orphanRemoved": orphan_removed,
        "tokensAfter": cur_tokens,
        "targetMeasure": target_measure,
    })
}

/// Compute indices carrying the latest required context-composer blocks (`_required_composer_indices`).
pub fn required_composer_indices_from_ids(
    messages: &[Value],
    required_block_ids: &HashSet<String>,
) -> Vec<usize> {
    let mut required_indices: Vec<usize> = Vec::new();
    let mut seen_blocks: HashSet<String> = HashSet::new();
    for idx in (0..messages.len()).rev() {
        let Some(mobj) = messages[idx].as_object() else {
            continue;
        };
        if !obj_truthy(mobj, "_contextComposer") || !obj_truthy(mobj, "_isMeta") {
            continue;
        }
        let mut is_req = false;
        if let Some(blocks) = mobj.get("_contextBlocks").and_then(Value::as_array) {
            for block in blocks {
                let Some(block_id) = block
                    .as_object()
                    .and_then(|b| b.get("id"))
                    .and_then(Value::as_str)
                else {
                    continue;
                };
                if seen_blocks.contains(block_id) {
                    continue;
                }
                seen_blocks.insert(block_id.to_owned());
                if required_block_ids.contains(block_id) {
                    is_req = true;
                }
            }
        }
        if is_req {
            required_indices.push(idx);
        }
    }
    required_indices
}

/// Extended head-truncation planner accepting optional `required_block_ids` + `conv_id`
/// and attaching pre-formatted `{orphanLogMessage, logMessage, auditFields}`.
#[allow(clippy::too_many_arguments)]
pub fn plan_head_truncate_once_full(
    messages: &[Value],
    required_composer_indices: &[usize],
    required_block_ids: Option<&HashSet<String>>,
    byte_target: Option<i64>,
    reported_token_count: Option<i64>,
    token_target: Option<i64>,
    context_limit: i64,
    conv_id: &str,
) -> Value {
    let computed_req;
    let effective_req: &[usize] = match required_block_ids {
        Some(ids) => {
            computed_req = required_composer_indices_from_ids(messages, ids);
            &computed_req
        }
        None => required_composer_indices,
    };
    let mut plan = plan_head_truncate_once(
        messages,
        effective_req,
        byte_target,
        reported_token_count,
        token_target,
        context_limit,
    );
    if let Some(pobj) = plan.as_object_mut() {
        let dropped = pobj.get("dropped").and_then(Value::as_u64).unwrap_or(0);
        let orphan_removed = pobj
            .get("orphanRemoved")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let orphan_log = if dropped > 0 && orphan_removed > 0 {
            Some(format!(
                "[HeadTruncate] Pruned {orphan_removed} orphan tool result(s) left at \
                 the head after truncation (no parent tool_call)"
            ))
        } else {
            None
        };
        let (log_message, audit_fields) = if dropped > 0 {
            let mode = pobj.get("mode").and_then(Value::as_str).unwrap_or("");
            if mode == "byte_target" {
                let wire_now = pobj.get("wireNow").and_then(Value::as_i64).unwrap_or(0);
                let bt = byte_target.unwrap_or(0);
                let msg = format!(
                    "[HeadTruncate] Dropped {dropped} oldest messages by byte target \
                     (wire now {:.1}MB, target {:.1}MB)",
                    (wire_now as f64) / 1_048_576.0,
                    (bt as f64) / 1_048_576.0,
                );
                let audit = json!({
                    "conv": conv_id,
                    "dropped_msgs": dropped,
                    "mode": "byte_target",
                    "wire_mb": py_round((wire_now as f64) / 1_048_576.0, 2),
                });
                (Some(msg), Some(audit))
            } else {
                let tokens_after = pobj.get("tokensAfter").and_then(Value::as_i64).unwrap_or(0);
                let target_measure = pobj
                    .get("targetMeasure")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                let sup = match reported_token_count.filter(|&r| r != 0) {
                    Some(r) => format_commas(r),
                    None => "n/a".to_owned(),
                };
                let msg = format!(
                    "[HeadTruncate] Dropped {dropped} oldest messages to fit context \
                     (tokens now ~{tokens_after}, target ~{target_measure}, supplied_count={sup})"
                );
                let audit = json!({
                    "conv": conv_id,
                    "dropped_msgs": dropped,
                    "mode": "token_target",
                    "tokens_after": tokens_after,
                    "target": target_measure,
                });
                (Some(msg), Some(audit))
            }
        } else {
            (None, None)
        };
        pobj.insert(
            "orphanLogMessage".into(),
            orphan_log.map(Value::String).unwrap_or(Value::Null),
        );
        pobj.insert(
            "logMessage".into(),
            log_message.map(Value::String).unwrap_or(Value::Null),
        );
        pobj.insert("auditFields".into(), audit_fields.unwrap_or(Value::Null));
    }
    plan
}
