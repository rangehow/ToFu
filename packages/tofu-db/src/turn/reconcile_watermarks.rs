//! Write-time watermark reconciliation for one frame.
//!
//! Every append/commit transaction calls [`reconcile_watermarks_on_commit`].
//! It performs only integer work over span headers, freezes render decisions
//! once, and returns the archive tickets the host may dispatch asynchronously.
//! The read-side compiler consumes exactly the state this module produces.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::span_ledger::{FrameMeta, LineageKey, SeqNo, TurnGroupId};

pub const TOMBSTONE_TOKEN_COST: u32 = 24;
pub const MICRO_RECEIPT_TOKEN_COST: u32 = 20;
pub const ERA_ROLLUP_BATCH_SIZE: u64 = 16;
pub const MAX_ACTIVE_ERAS: u64 = 40;
pub const ERA_EVICTION_BATCH: u64 = 10;
pub const SOFT_SEAL_MIN_GROUPS: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SpanRoleKind {
    User,
    Assistant,
    ToolResult,
    SubFrameReceipt,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpanHeader {
    pub seq_no: SeqNo,
    pub role: SpanRoleKind,
    pub lineage_key: LineageKey,
    pub raw_token_cost: u32,
    pub l1_token_cost: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnGroupSummary {
    pub group_id: TurnGroupId,
    pub first_seq: SeqNo,
    pub last_seq: SeqNo,
    pub spans: Vec<SpanHeader>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LoopProjectionPolicy {
    pub archive_budget_ratio: f32,
    pub l1_budget_ratio: f32,
    pub l0_high_watermark_ratio: f32,
    pub l0_low_watermark_ratio: f32,
    pub soft_seal_trigger_ratio: f32,
    pub passive_recall_max_bytes: usize,
    pub enable_passive_recall: bool,
    pub aggressive_file_tombstone: bool,
}

impl LoopProjectionPolicy {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.archive_budget_ratio < 0.0
            || self.l1_budget_ratio < 0.0
            || self.l0_high_watermark_ratio < 0.0
            || self.l0_low_watermark_ratio < 0.0
        {
            return Err("budget ratios must be non-negative");
        }
        if self.l0_low_watermark_ratio > self.l0_high_watermark_ratio {
            return Err("l0_low_watermark_ratio cannot exceed l0_high_watermark_ratio");
        }
        if self.archive_budget_ratio + self.l1_budget_ratio + self.l0_high_watermark_ratio > 1.0001
        {
            return Err("archive + l1 + l0_high ratios must be <= 1.0");
        }
        Ok(())
    }
}

/// Shipped presets. The archive/l1/l0 values are the task book's five
/// profiles; the soft-seal trigger is the documented 65%, and every shipped
/// preset freezes lineage tombstones at the high-water sweep (invariant 3).
pub const POLICY_ORDINARY_CHAT: LoopProjectionPolicy = LoopProjectionPolicy {
    archive_budget_ratio: 0.20,
    l1_budget_ratio: 0.20,
    l0_high_watermark_ratio: 0.60,
    l0_low_watermark_ratio: 0.30,
    soft_seal_trigger_ratio: 0.65,
    passive_recall_max_bytes: 8192,
    enable_passive_recall: true,
    aggressive_file_tombstone: true,
};

pub const POLICY_CODING_REACT: LoopProjectionPolicy = LoopProjectionPolicy {
    archive_budget_ratio: 0.15,
    l1_budget_ratio: 0.25,
    l0_high_watermark_ratio: 0.60,
    l0_low_watermark_ratio: 0.20,
    soft_seal_trigger_ratio: 0.65,
    passive_recall_max_bytes: 4096,
    enable_passive_recall: true,
    aggressive_file_tombstone: true,
};

pub const POLICY_AUTOPILOT_WORKFLOW: LoopProjectionPolicy = LoopProjectionPolicy {
    archive_budget_ratio: 0.20,
    l1_budget_ratio: 0.25,
    l0_high_watermark_ratio: 0.55,
    l0_low_watermark_ratio: 0.20,
    soft_seal_trigger_ratio: 0.65,
    passive_recall_max_bytes: 6144,
    enable_passive_recall: true,
    aggressive_file_tombstone: true,
};

pub const POLICY_SUBAGENT_SWARM: LoopProjectionPolicy = LoopProjectionPolicy {
    archive_budget_ratio: 0.10,
    l1_budget_ratio: 0.25,
    l0_high_watermark_ratio: 0.65,
    l0_low_watermark_ratio: 0.25,
    soft_seal_trigger_ratio: 0.65,
    passive_recall_max_bytes: 0,
    enable_passive_recall: false,
    aggressive_file_tombstone: true,
};

pub const POLICY_COLD_HANDOFF: LoopProjectionPolicy = LoopProjectionPolicy {
    archive_budget_ratio: 0.45,
    l1_budget_ratio: 0.55,
    l0_high_watermark_ratio: 0.00,
    l0_low_watermark_ratio: 0.00,
    soft_seal_trigger_ratio: 0.65,
    passive_recall_max_bytes: 4096,
    enable_passive_recall: true,
    aggressive_file_tombstone: true,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanRenderMode {
    L0Verbatim,
    L1Stub,
    Tombstone { newer_seq: SeqNo },
    MicroReceipt,
}

pub fn resolve_span_render_mode(
    meta: &FrameMeta,
    group_id: TurnGroupId,
    seq_no: SeqNo,
) -> SpanRenderMode {
    if meta.forced_micro_stub_seqs.contains(&seq_no) {
        return SpanRenderMode::MicroReceipt;
    }
    if let Some(&newer_seq) = meta.pinned_tombstones.get(&seq_no) {
        return SpanRenderMode::Tombstone { newer_seq };
    }
    if group_id < meta.saved_l0_start_group || meta.forced_stub_seqs.contains(&seq_no) {
        return SpanRenderMode::L1Stub;
    }
    SpanRenderMode::L0Verbatim
}

pub fn effective_span_tokens(meta: &FrameMeta, group_id: TurnGroupId, span: &SpanHeader) -> u32 {
    match resolve_span_render_mode(meta, group_id, span.seq_no) {
        SpanRenderMode::MicroReceipt => MICRO_RECEIPT_TOKEN_COST,
        SpanRenderMode::Tombstone { .. } => TOMBSTONE_TOKEN_COST,
        SpanRenderMode::L1Stub => span.l1_token_cost,
        SpanRenderMode::L0Verbatim => span.raw_token_cost,
    }
}

pub fn compute_history_budget(
    model_context_limit: u32,
    fixed_overhead_tokens: u32,
    max_output_tokens: u32,
    rule_board_reserve_tokens: u32,
) -> u32 {
    let safety_margin = (model_context_limit / 50).max(1024);
    let reserved = fixed_overhead_tokens
        .saturating_add(max_output_tokens)
        .saturating_add(rule_board_reserve_tokens)
        .saturating_add(safety_margin);
    model_context_limit.saturating_sub(reserved).max(4096)
}

pub fn hard_watermark(history_budget: u32) -> u32 {
    ((history_budget as f64) * 0.85) as u32
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SoftSealTicket {
    pub expected_prev_sealed_seq: SeqNo,
    pub seal_seq_range: (SeqNo, SeqNo),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EraRollupTicket {
    pub expected_prev_era_covered_ep: u64,
    pub episode_range: (u64, u64),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReconcileOutcome {
    pub sync_fallback_episode_ranges: Vec<(SeqNo, SeqNo)>,
    pub sync_fallback_era_ranges: Vec<(u64, u64)>,
    pub soft_seal_ticket: Option<SoftSealTicket>,
    pub era_rollup_ticket: Option<EraRollupTicket>,
}

fn freeze_tombstones_before(
    meta: &mut FrameMeta,
    active_groups: &[TurnGroupSummary],
    upper_exclusive_group: TurnGroupId,
) {
    let mut newest_seen: BTreeMap<LineageKey, SeqNo> = BTreeMap::new();
    for group in active_groups.iter().rev() {
        for span in group.spans.iter().rev() {
            if span.lineage_key == LineageKey::None {
                continue;
            }
            if let Some(&newer_seq) = newest_seen.get(&span.lineage_key) {
                if group.group_id < upper_exclusive_group {
                    // Freeze once: a later re-read must never rewrite this target.
                    meta.pinned_tombstones
                        .entry(span.seq_no)
                        .or_insert(newer_seq);
                }
            } else {
                newest_seen.insert(span.lineage_key.clone(), span.seq_no);
            }
        }
    }
}

fn gc_sealed_sets(meta: &mut FrameMeta) {
    let first_active = meta.projected_sealed_seq.saturating_add(1);
    meta.pinned_tombstones = meta.pinned_tombstones.split_off(&first_active);
    meta.forced_stub_seqs = meta.forced_stub_seqs.split_off(&first_active);
    meta.forced_micro_stub_seqs = meta.forced_micro_stub_seqs.split_off(&first_active);
}

fn sweep_l0_down_to_target(
    meta: &mut FrameMeta,
    active_groups: &[TurnGroupSummary],
    target_l0_tokens: u32,
) {
    let Some(latest_group_id) = active_groups.last().map(|g| g.group_id) else {
        return;
    };
    let mut accumulated = 0u32;
    let mut new_anchor = latest_group_id;
    for group in active_groups.iter().rev() {
        let group_cost: u32 = group
            .spans
            .iter()
            .map(|span| effective_span_tokens(meta, group.group_id, span))
            .fold(0u32, u32::saturating_add);
        if group.group_id != latest_group_id
            && accumulated.saturating_add(group_cost) > target_l0_tokens
        {
            break;
        }
        accumulated = accumulated.saturating_add(group_cost);
        new_anchor = group.group_id;
    }
    if new_anchor > meta.saved_l0_start_group {
        meta.saved_l0_start_group = new_anchor;
    }
}

fn sum_partition_tokens(meta: &FrameMeta, active_groups: &[TurnGroupSummary], in_l0: bool) -> u32 {
    active_groups
        .iter()
        .filter(|group| (group.group_id >= meta.saved_l0_start_group) == in_l0)
        .flat_map(|group| {
            group
                .spans
                .iter()
                .map(move |span| effective_span_tokens(meta, group.group_id, span))
        })
        .fold(0u32, u32::saturating_add)
}

fn evict_excess_eras_if_needed(
    meta: &mut FrameMeta,
    mut era_end_seq_lookup: impl FnMut(u64) -> SeqNo,
) {
    while meta
        .projected_era_id_upto
        .saturating_sub(meta.evicted_era_upto)
        > MAX_ACTIVE_ERAS
    {
        meta.evicted_era_upto = meta.evicted_era_upto.saturating_add(ERA_EVICTION_BATCH);
        meta.evicted_seq_upto = era_end_seq_lookup(meta.evicted_era_upto);
    }
}

/// Reconciles every write-time watermark after one committed `TurnGroup`.
///
/// `all_unprojected_groups` must begin at the first group not yet projected
/// into the archive. The function never reads storage; the two closures supply
/// the archive token estimate and the era-end sequence.
pub fn reconcile_watermarks_on_commit(
    meta: &mut FrameMeta,
    latest_rule_board_revision: u64,
    all_unprojected_groups: &[TurnGroupSummary],
    mut archive_tokens_fn: impl FnMut(u64, u64, SeqNo) -> u32,
    mut era_end_seq_lookup: impl FnMut(u64) -> SeqNo,
    b_hist: u32,
    policy: &LoopProjectionPolicy,
) -> ReconcileOutcome {
    let mut outcome = ReconcileOutcome::default();
    meta.last_reconciled_b_hist = b_hist;
    if all_unprojected_groups.is_empty() {
        return outcome;
    }

    let b_l0_high = ((b_hist as f64) * (policy.l0_high_watermark_ratio as f64)) as u32;
    let b_l0_low = ((b_hist as f64) * (policy.l0_low_watermark_ratio as f64)) as u32;
    let b_l1_cap = ((b_hist as f64) * (policy.l1_budget_ratio as f64)) as u32;
    let b_archive_cap = ((b_hist as f64) * (policy.archive_budget_ratio as f64)) as u32;
    let b_hard = hard_watermark(b_hist);

    let latest_group_id = all_unprojected_groups
        .last()
        .map(|group| group.group_id)
        .unwrap_or(TurnGroupId(1));
    if meta.saved_l0_start_group.0 == 0 {
        meta.saved_l0_start_group = all_unprojected_groups[0].group_id;
    }

    // 1. A single oversized group degrades its largest spans immediately.
    if let Some(last_group) = all_unprojected_groups.last() {
        let single_cap = b_l0_high.max(1).min(b_hist);
        let mut last_cost: u32 = last_group
            .spans
            .iter()
            .map(|span| effective_span_tokens(meta, last_group.group_id, span))
            .fold(0u32, u32::saturating_add);

        if last_cost > single_cap || policy.l0_high_watermark_ratio == 0.0 {
            let target = if policy.l0_high_watermark_ratio == 0.0 {
                0
            } else {
                single_cap
            };
            let mut candidates: Vec<&SpanHeader> = last_group
                .spans
                .iter()
                .filter(|span| {
                    span.raw_token_cost > span.l1_token_cost
                        && !meta.forced_stub_seqs.contains(&span.seq_no)
                })
                .collect();
            candidates.sort_by_key(|span| {
                std::cmp::Reverse(span.raw_token_cost.saturating_sub(span.l1_token_cost))
            });
            for span in candidates {
                if last_cost <= target {
                    break;
                }
                meta.forced_stub_seqs.insert(span.seq_no);
                last_cost = last_cost.saturating_sub(span.raw_token_cost - span.l1_token_cost);
            }
        }
    }

    // 2. High-water sweep: advance the anchor, adopt staged archive output,
    //    anchor the rules revision, evict excess eras, and freeze tombstones.
    let initial_l0 = sum_partition_tokens(meta, all_unprojected_groups, true);
    let initial_l1 = sum_partition_tokens(meta, all_unprojected_groups, false);
    let has_staged = meta.latest_sealed_seq > meta.projected_sealed_seq
        || meta.latest_era_covered_ep > meta.projected_era_covered_ep;

    if initial_l0 > b_l0_high || (initial_l1 > b_l1_cap && has_staged) {
        meta.projected_sealed_seq = meta.latest_sealed_seq;
        meta.projected_era_id_upto = meta.latest_era_id;
        meta.projected_era_covered_ep = meta.latest_era_covered_ep;
        meta.anchored_rule_revision = latest_rule_board_revision;
        evict_excess_eras_if_needed(meta, &mut era_end_seq_lookup);
        gc_sealed_sets(meta);

        let active_after: Vec<TurnGroupSummary> = all_unprojected_groups
            .iter()
            .filter(|group| group.first_seq > meta.projected_sealed_seq)
            .cloned()
            .collect();
        if initial_l0 > b_l0_high {
            sweep_l0_down_to_target(meta, &active_after, b_l0_low);
        }
        if policy.aggressive_file_tombstone {
            let anchor = meta.saved_l0_start_group;
            freeze_tombstones_before(meta, &active_after, anchor);
        }
    }

    let mut active_groups: Vec<TurnGroupSummary> = all_unprojected_groups
        .iter()
        .filter(|group| group.first_seq > meta.projected_sealed_seq)
        .cloned()
        .collect();

    // 3. The 85% hard watermark is a zero-wait emergency ladder.
    let mut archive_tokens = archive_tokens_fn(
        meta.evicted_era_upto,
        meta.projected_era_covered_ep,
        meta.projected_sealed_seq,
    );
    let mut compiled_tokens = archive_tokens
        .saturating_add(sum_partition_tokens(meta, &active_groups, false))
        .saturating_add(sum_partition_tokens(meta, &active_groups, true));

    if compiled_tokens > b_hard {
        meta.projected_sealed_seq = meta.latest_sealed_seq;
        meta.projected_era_id_upto = meta.latest_era_id;
        meta.projected_era_covered_ep = meta.latest_era_covered_ep;
        meta.anchored_rule_revision = latest_rule_board_revision;
        evict_excess_eras_if_needed(meta, &mut era_end_seq_lookup);
        gc_sealed_sets(meta);
        active_groups.retain(|group| group.first_seq > meta.projected_sealed_seq);

        sweep_l0_down_to_target(meta, &active_groups, b_l0_low);
        freeze_tombstones_before(meta, &active_groups, latest_group_id);

        archive_tokens = archive_tokens_fn(
            meta.evicted_era_upto,
            meta.projected_era_covered_ep,
            meta.projected_sealed_seq,
        );
        compiled_tokens = archive_tokens
            .saturating_add(sum_partition_tokens(meta, &active_groups, false))
            .saturating_add(sum_partition_tokens(meta, &active_groups, true));

        if compiled_tokens > b_hard {
            meta.saved_l0_start_group = latest_group_id;
            compiled_tokens = archive_tokens
                .saturating_add(sum_partition_tokens(meta, &active_groups, false))
                .saturating_add(sum_partition_tokens(meta, &active_groups, true));
        }

        while compiled_tokens > b_hard
            && archive_tokens > b_archive_cap
            && meta
                .latest_episode_id
                .saturating_sub(meta.latest_era_covered_ep)
                >= ERA_ROLLUP_BATCH_SIZE
        {
            let start_ep = meta.latest_era_covered_ep + 1;
            let end_ep = start_ep + ERA_ROLLUP_BATCH_SIZE - 1;
            outcome.sync_fallback_era_ranges.push((start_ep, end_ep));
            meta.latest_era_id += 1;
            meta.latest_era_covered_ep = end_ep;
            meta.projected_era_id_upto = meta.latest_era_id;
            meta.projected_era_covered_ep = end_ep;
            evict_excess_eras_if_needed(meta, &mut era_end_seq_lookup);
            archive_tokens = archive_tokens_fn(
                meta.evicted_era_upto,
                meta.projected_era_covered_ep,
                meta.projected_sealed_seq,
            );
            compiled_tokens = archive_tokens
                .saturating_add(sum_partition_tokens(meta, &active_groups, false))
                .saturating_add(sum_partition_tokens(meta, &active_groups, true));
        }

        if compiled_tokens > b_hard && active_groups.len() > 1 {
            let mut seal_end_idx = 0usize;
            while seal_end_idx + 1 < active_groups.len() && compiled_tokens > b_hard {
                let group = &active_groups[seal_end_idx];
                let group_tokens: u32 = group
                    .spans
                    .iter()
                    .map(|span| effective_span_tokens(meta, group.group_id, span))
                    .fold(0u32, u32::saturating_add);
                compiled_tokens = compiled_tokens
                    .saturating_sub(group_tokens)
                    .saturating_add(280);
                seal_end_idx += 1;
            }
            if seal_end_idx > 0 {
                let start_seq = active_groups[0].first_seq;
                let end_seq = active_groups[seal_end_idx - 1].last_seq;
                outcome
                    .sync_fallback_episode_ranges
                    .push((start_seq, end_seq));
                meta.latest_sealed_seq = end_seq;
                meta.projected_sealed_seq = end_seq;
                meta.latest_episode_id += 1;
                gc_sealed_sets(meta);
                active_groups.drain(0..seal_end_idx);
            }
        }

        // Parallel fan-out can still overflow one group after L1 degradation;
        // tool results then fall to a 20-token micro receipt.
        compiled_tokens = archive_tokens_fn(
            meta.evicted_era_upto,
            meta.projected_era_covered_ep,
            meta.projected_sealed_seq,
        )
        .saturating_add(sum_partition_tokens(meta, &active_groups, true));
        if compiled_tokens > b_hist {
            if let Some(last_group) = active_groups.last() {
                for span in &last_group.spans {
                    if compiled_tokens <= b_hist {
                        break;
                    }
                    if !meta.forced_stub_seqs.contains(&span.seq_no)
                        && span.raw_token_cost > span.l1_token_cost
                    {
                        meta.forced_stub_seqs.insert(span.seq_no);
                        compiled_tokens = compiled_tokens
                            .saturating_sub(span.raw_token_cost - span.l1_token_cost);
                    }
                }
                for span in &last_group.spans {
                    if compiled_tokens <= b_hist {
                        break;
                    }
                    if span.role == SpanRoleKind::ToolResult {
                        let before = effective_span_tokens(meta, last_group.group_id, span);
                        if before > MICRO_RECEIPT_TOKEN_COST {
                            meta.forced_stub_seqs.insert(span.seq_no);
                            meta.forced_micro_stub_seqs.insert(span.seq_no);
                            compiled_tokens =
                                compiled_tokens.saturating_sub(before - MICRO_RECEIPT_TOKEN_COST);
                        }
                    }
                }
            }
        }
    }

    // 4. Soft seals and era rollups are derived from the committed state.
    let unsealed_l1: Vec<&TurnGroupSummary> = active_groups
        .iter()
        .filter(|group| {
            group.first_seq > meta.latest_sealed_seq && group.group_id < meta.saved_l0_start_group
        })
        .collect();
    let unsealed_l1_tokens: u32 = {
        let mut total = 0u32;
        for group in &unsealed_l1 {
            for span in &group.spans {
                total = total.saturating_add(effective_span_tokens(meta, group.group_id, span));
            }
        }
        total
    };

    let soft_limit = ((b_l1_cap as f64) * (policy.soft_seal_trigger_ratio as f64)) as u32;
    if !unsealed_l1.is_empty()
        && (unsealed_l1_tokens >= soft_limit || unsealed_l1.len() >= SOFT_SEAL_MIN_GROUPS)
    {
        let start_seq = unsealed_l1[0].first_seq;
        let end_seq = unsealed_l1
            .last()
            .map(|group| group.last_seq)
            .unwrap_or(start_seq);
        outcome.soft_seal_ticket = Some(SoftSealTicket {
            expected_prev_sealed_seq: meta.latest_sealed_seq,
            seal_seq_range: (start_seq, end_seq),
        });
    }

    if meta
        .latest_episode_id
        .saturating_sub(meta.latest_era_covered_ep)
        >= ERA_ROLLUP_BATCH_SIZE
    {
        let start_ep = meta.latest_era_covered_ep + 1;
        outcome.era_rollup_ticket = Some(EraRollupTicket {
            expected_prev_era_covered_ep: meta.latest_era_covered_ep,
            episode_range: (start_ep, start_ep + ERA_ROLLUP_BATCH_SIZE - 1),
        });
    }

    outcome
}
