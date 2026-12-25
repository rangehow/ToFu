//! Prior-turn L0 context-ledger tool-prefix accounting and legacy Wave-3
//! boundary verification for checkpoint recovery.

use super::{AcceptedRecoveryLineage, SettledToolEvidence};
use crate::engine::types::{Message, Role};

/// Verify that the first `prefix_tool_count` `Role::Tool` messages in
/// `messages` all appear strictly before a non-meta `Role::User` turn boundary
/// separating prior completed Turns from this Turn's execution.
///
/// A single-turn forged checkpoint has no non-meta `Role::User` message between
/// the claimed prior prefix and this Turn's tool calls (or after the prefix when
/// this Turn committed zero tools), so it fails closed.
pub(super) fn has_turn_user_boundary_after_tool_prefix(
    messages: &[Message],
    prefix_tool_count: usize,
) -> bool {
    if prefix_tool_count == 0 {
        return true;
    }
    let mut seen_tools = 0usize;
    let mut prefix_end_idx: Option<usize> = None;
    let mut first_turn_tool_span_start: Option<usize> = None;
    for (idx, msg) in messages.iter().enumerate() {
        if msg.role == Role::Tool {
            if seen_tools < prefix_tool_count {
                seen_tools += 1;
                if seen_tools == prefix_tool_count {
                    prefix_end_idx = Some(idx);
                }
            } else {
                let mut span_start = idx;
                while span_start > 0 && messages[span_start - 1].role == Role::Tool {
                    span_start -= 1;
                }
                if span_start > 0 && messages[span_start - 1].role == Role::Assistant {
                    span_start -= 1;
                }
                first_turn_tool_span_start = Some(span_start);
                break;
            }
        }
    }
    let Some(end_idx) = prefix_end_idx else {
        return false;
    };
    let search_end = first_turn_tool_span_start.unwrap_or(messages.len());
    if search_end <= end_idx + 1 {
        return false;
    }
    messages[end_idx + 1..search_end]
        .iter()
        .any(|m| m.role == Role::User && !m.is_meta)
}

/// Recover the exact prior-turn `Role::Tool` prefix count for legacy Wave-3
/// checkpoints written before `resumeWitness.priorTurnToolCount` existed.
///
/// Triggers ONLY when:
/// 1. `priorTurnToolCount` is absent in `resumeWitness`, AND
/// 2. Either the grandparent explicitly established `prior_turn_tool_count`, OR
///    on a fresh (non-inheriting) Attempt where `postMessages` carries more tool
///    pairs than `settled_tools`, a genuine non-meta `Role::User` turn boundary
///    separates the prior-turn prefix from the uniquely anchored committed own
///    tool prefix (or from the trailing prompt when `settled_tools` is empty).
pub(super) fn infer_legacy_prior_turn_tool_count(
    lineage: &AcceptedRecoveryLineage,
    messages: &[Message],
    all_post_pairs: &[(String, String, String)],
    settled_tools: &[SettledToolEvidence],
    expected_grandparent_prior_tools: Option<usize>,
) -> Option<usize> {
    if lineage.source_inherits_working_view {
        let gp_prior = expected_grandparent_prior_tools.filter(|&n| n > 0)?;
        return (gp_prior <= all_post_pairs.len()
            && has_turn_user_boundary_after_tool_prefix(messages, gp_prior))
        .then_some(gp_prior);
    }
    if all_post_pairs.len() <= settled_tools.len() {
        return None;
    }
    let Some(first_own) = settled_tools.first() else {
        let total = all_post_pairs.len();
        return has_turn_user_boundary_after_tool_prefix(messages, total).then_some(total);
    };
    let mut matches =
        all_post_pairs
            .iter()
            .enumerate()
            .filter_map(|(idx, (call_id, tool_name, result_text))| {
                (call_id == &first_own.call_id
                    && tool_name == &first_own.tool_name
                    && result_text == &first_own.result)
                    .then_some(idx)
            });
    let idx = match (matches.next(), matches.next()) {
        (Some(idx), None) if idx > 0 => idx,
        _ => return None,
    };
    let own_in_checkpoint = all_post_pairs.len() - idx;
    if own_in_checkpoint > settled_tools.len() {
        return None;
    }
    if !has_turn_user_boundary_after_tool_prefix(messages, idx) {
        return None;
    }
    Some(idx)
}
