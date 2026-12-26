//! Write-time watermark reconciliation for one frame.
//!
//! Every `turn.ledger.append_group` / `turn.compaction.seal_*` transaction
//! calls [`reconcile_watermarks_on_commit`]. The function does only integer
//! work over span headers, freezes render decisions once with
//! `entry().or_insert`, and returns the archive tickets the host may dispatch
//! asynchronously. The read-side compiler consumes exactly the state this
//! module produces.
//!
//! `settle_cold_resume_meta` is the crash-restart alignment step: it catches
//! `projected_*` up to `latest_*`, refreshes the anchored rules snapshot and
//! collapses the previously unsealed tail into L1 before the first resumed
//! round, so every later round runs the ordinary `CompileMode::Normal` path
//! with a monotonically extending prefix.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use super::span_ledger::{FrameMeta, LineageKey, RuleBoard, SeqNo, TurnGroupId};

/// A repeated read is tombstoned only when its L1 receipt would shrink by more
/// than this cost. A `write_file` that answers just `"ok"` (8 tokens) is never
/// replaced by a 24-token tombstone that would make the view larger.
pub const TOMBSTONE_TOKEN_COST: u32 = 24;
pub const MICRO_RECEIPT_TOKEN_COST: u32 = 20;
pub const FALLBACK_EPISODE_ESTIMATE_TOKENS: u32 = 400;
pub const FALLBACK_ERA_ESTIMATE_TOKENS: u32 = 480;
pub const ERA_ROLLUP_BATCH_SIZE: u64 = 16;
pub const MAX_ACTIVE_ERAS: u64 = 40;
pub const MIN_ACTIVE_ERAS: u64 = 4;
pub const ERA_EVICTION_BATCH: u64 = 10;
pub const SOFT_SEAL_MIN_GROUPS: usize = 12;
pub const SOFT_SEAL_MAX_GROUPS: usize = 24;
pub const SOFT_SEAL_MAX_TOKENS: u32 = 12_000;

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

/// Archive tokens as `select_query_bounds(meta, CompileMode::Normal)` reads
/// them. Never derived from `latest_*`: a staged-but-unprojected seal must not
/// shrink the compiled view before its transaction committed the projection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ArchiveTokenBreakdown {
    pub era_tokens: u32,
    pub episode_tokens: u32,
}

impl ArchiveTokenBreakdown {
    pub fn total(self) -> u32 {
        self.era_tokens.saturating_add(self.episode_tokens)
    }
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
            || self.l0_low_watermark_ratio < 0.0
        {
            return Err("ratios must be non-negative");
        }
        if self.l0_high_watermark_ratio <= 0.0 {
            return Err(
                "l0_high_watermark_ratio must be positive; use CompileMode::ColdHandoff for a zero-L0 export",
            );
        }
        if self.l0_low_watermark_ratio > self.l0_high_watermark_ratio {
            return Err("l0_low cannot exceed l0_high");
        }
        if self.archive_budget_ratio + self.l1_budget_ratio + self.l0_high_watermark_ratio > 1.0001
        {
            return Err("archive + l1 + l0_high must be <= 1.0");
        }
        Ok(())
    }
}

/// Shipped presets from the task book. Every profile satisfies
/// `archive + l1 + l0_high <= 1.0` and `l0_high > 0.0`; cold handoff is a
/// read mode, never a policy.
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
        SpanRenderMode::Tombstone { .. } if span.lineage_key == LineageKey::TurnContext => 0,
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

fn tombstone_superseded_turn_contexts(meta: &mut FrameMeta, active_groups: &[TurnGroupSummary]) {
    let mut newest_turn_context: Option<SeqNo> = None;
    for group in active_groups.iter().rev() {
        for span in group.spans.iter().rev() {
            if span.lineage_key != LineageKey::TurnContext {
                continue;
            }
            if let Some(newer_seq) = newest_turn_context {
                meta.pinned_tombstones
                    .entry(span.seq_no)
                    .or_insert(newer_seq);
            } else {
                newest_turn_context = Some(span.seq_no);
            }
        }
    }
}

fn freeze_tombstones_before(
    meta: &mut FrameMeta,
    active_groups: &[TurnGroupSummary],
    upper_exclusive_group: TurnGroupId,
) {
    freeze_tombstones_in_range(meta, active_groups, TurnGroupId(0), upper_exclusive_group);
}

fn freeze_tombstones_in_range(
    meta: &mut FrameMeta,
    active_groups: &[TurnGroupSummary],
    lower_inclusive_group: TurnGroupId,
    upper_exclusive_group: TurnGroupId,
) {
    let mut newest_seen: BTreeMap<&LineageKey, SeqNo> = BTreeMap::new();
    for group in active_groups.iter().rev() {
        for span in group.spans.iter().rev() {
            if span.lineage_key == LineageKey::None {
                continue;
            }
            if let Some(&newer_seq) = newest_seen.get(&span.lineage_key) {
                // Net-savings guard: a short successful receipt keeps its own
                // (cheaper) bytes instead of a 24-token tombstone. `or_insert`
                // freezes the target once; a later re-read never rewrites it.
                if span.lineage_key == LineageKey::TurnContext
                    || (group.group_id >= lower_inclusive_group
                        && group.group_id < upper_exclusive_group
                        && span.l1_token_cost > TOMBSTONE_TOKEN_COST)
                {
                    meta.pinned_tombstones
                        .entry(span.seq_no)
                        .or_insert(newer_seq);
                }
            } else {
                newest_seen.insert(&span.lineage_key, span.seq_no);
            }
        }
    }
}

fn anchor_rule_board_snapshot(meta: &mut FrameMeta, rule_board: &RuleBoard) {
    meta.anchored_rule_revision = rule_board.revision;
    meta.anchored_rules_snapshot = rule_board.active_snapshot();
}

fn gc_sealed_sets(meta: &mut FrameMeta) {
    let keep_from = meta.projected_sealed_seq.saturating_add(1);
    meta.pinned_tombstones = meta.pinned_tombstones.split_off(&keep_from);
    meta.forced_stub_seqs = meta.forced_stub_seqs.split_off(&keep_from);
    meta.forced_micro_stub_seqs = meta.forced_micro_stub_seqs.split_off(&keep_from);
}

fn sweep_l0_down(meta: &mut FrameMeta, groups: &[TurnGroupSummary], target_l0: u32) {
    let Some(latest_id) = groups.last().map(|group| group.group_id) else {
        return;
    };
    let mut accumulated = 0u32;
    let mut anchor = latest_id;
    for group in groups.iter().rev() {
        let cost: u32 = group
            .spans
            .iter()
            .map(|span| effective_span_tokens(meta, group.group_id, span))
            .fold(0u32, u32::saturating_add);
        if group.group_id != latest_id && accumulated.saturating_add(cost) > target_l0 {
            break;
        }
        accumulated = accumulated.saturating_add(cost);
        anchor = group.group_id;
    }
    if anchor > meta.saved_l0_start_group {
        meta.saved_l0_start_group = anchor;
    }
}

fn sum_zone_tokens(meta: &FrameMeta, groups: &[TurnGroupSummary], in_l0: bool) -> u32 {
    let mut total = 0u32;
    for group in groups {
        if (group.group_id >= meta.saved_l0_start_group) != in_l0 {
            continue;
        }
        for span in &group.spans {
            total = total.saturating_add(effective_span_tokens(meta, group.group_id, span));
        }
    }
    total
}

/// Dual-condition L3 eviction: more than [`MAX_ACTIVE_ERAS`] blocks *or* more
/// archive tokens than `b_archive_cap` while the active block count exceeds
/// [`MIN_ACTIVE_ERAS`]. Blocks leave in [`ERA_EVICTION_BATCH`] batches and the
/// newest [`MIN_ACTIVE_ERAS`] always stay.
///
/// `era_end_seq` returns `Option<SeqNo>`: a block this transaction has not
/// persisted yet cannot advance `evicted_seq_upto`. The caller stops there and
/// re-checks after the synchronous fallback era commits; writing `0` would
/// render a bogus `seq=1..=0` cold marker.
pub fn evict_excess_eras(
    meta: &mut FrameMeta,
    b_archive_cap: u32,
    pending_era_tokens: u32,
    archive_tokens_fn: &mut impl FnMut(&FrameMeta) -> ArchiveTokenBreakdown,
    era_end_seq: &mut impl FnMut(u64) -> Option<SeqNo>,
) {
    loop {
        let active_eras = meta
            .projected_era_id_upto
            .saturating_sub(meta.evicted_era_upto);
        if active_eras <= MIN_ACTIVE_ERAS {
            break;
        }
        let breakdown = archive_tokens_fn(meta);
        let total_era_tokens = breakdown.era_tokens.saturating_add(pending_era_tokens);
        if active_eras <= MAX_ACTIVE_ERAS && total_era_tokens <= b_archive_cap {
            break;
        }
        let evict_count = active_eras
            .saturating_sub(MIN_ACTIVE_ERAS)
            .min(ERA_EVICTION_BATCH);
        if evict_count == 0 {
            break;
        }
        let target_era = meta.evicted_era_upto.saturating_add(evict_count);
        let Some(end_seq) = era_end_seq(target_era) else {
            break;
        };
        meta.evicted_era_upto = target_era;
        meta.evicted_seq_upto = end_seq;
    }
}

fn total_compiled_tokens(
    meta: &FrameMeta,
    active_groups: &[TurnGroupSummary],
    archive_tokens_fn: &mut impl FnMut(&FrameMeta) -> ArchiveTokenBreakdown,
    pending_sync_archive_tokens: u32,
) -> (u32, u32) {
    let c_arch = archive_tokens_fn(meta)
        .total()
        .saturating_add(pending_sync_archive_tokens);
    let c_l1 = sum_zone_tokens(meta, active_groups, false);
    let c_l0 = sum_zone_tokens(meta, active_groups, true);
    (c_arch, c_arch.saturating_add(c_l1).saturating_add(c_l0))
}

/// The ledger groups spans in sequence order. Advancing a seal removes only
/// a prefix, even if some sequence numbers are absent.
fn groups_after(groups: &[TurnGroupSummary], projected: SeqNo) -> &[TurnGroupSummary] {
    &groups[groups.partition_point(|group| group.first_seq <= projected)..]
}

/// `turn.frame.fold(op="settle_cold_resume")` alignment.
///
/// Called once before the first resumed round. It makes the subsequent
/// `CompileMode::Normal` compile monotonic across the crash: staged archive
/// output becomes projected, the newest `RuleBoard` becomes the anchored
/// snapshot, and the records the crash left unsealed are folded into L1
/// (with their frozen tombstones) rather than replayed as full L0.
pub fn settle_cold_resume_meta(
    meta: &mut FrameMeta,
    rule_board: &RuleBoard,
    all_unprojected_groups: &[TurnGroupSummary],
    b_archive_cap: u32,
    mut archive_tokens_fn: impl FnMut(&FrameMeta) -> ArchiveTokenBreakdown,
    mut era_end_seq_lookup: impl FnMut(u64) -> Option<SeqNo>,
) {
    // The caller passes every group not projected before the crash. Capture
    // that boundary first: filtering after `projected_sealed_seq` moves would
    // see nothing and could never advance the L0 anchor past the crash tail.
    let previously_projected = meta.projected_sealed_seq;
    meta.projected_sealed_seq = meta.latest_sealed_seq;
    meta.projected_era_id_upto = meta.latest_era_id;
    meta.projected_era_covered_ep = meta.latest_era_covered_ep;
    anchor_rule_board_snapshot(meta, rule_board);
    evict_excess_eras(
        meta,
        b_archive_cap,
        0,
        &mut archive_tokens_fn,
        &mut era_end_seq_lookup,
    );
    gc_sealed_sets(meta);

    let remaining = groups_after(all_unprojected_groups, previously_projected);
    let next_group_id = remaining
        .last()
        .map(|group| TurnGroupId(group.group_id.0.saturating_add(1)))
        .unwrap_or_else(|| TurnGroupId(meta.saved_l0_start_group.0.max(1)));
    if next_group_id > meta.saved_l0_start_group {
        meta.saved_l0_start_group = next_group_id;
    }
    let unsealed_remaining = groups_after(remaining, meta.projected_sealed_seq);
    freeze_tombstones_before(meta, unsealed_remaining, meta.saved_l0_start_group);
}

/// Reconciles every write-time watermark after one committed append or seal.
///
/// `all_unprojected_groups` begins at the first group not yet projected into
/// the archive (its `first_seq` is greater than `projected_sealed_seq`). The
/// two closures supply the archive token estimate and era-end lookups; the
/// function itself never reads storage.
pub fn reconcile_watermarks_on_commit(
    meta: &mut FrameMeta,
    rule_board: &RuleBoard,
    all_unprojected_groups: &[TurnGroupSummary],
    mut archive_tokens_fn: impl FnMut(&FrameMeta) -> ArchiveTokenBreakdown,
    mut era_end_seq_lookup: impl FnMut(u64) -> Option<SeqNo>,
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

    // 0. Legacy persisted `LineageKey::TurnContext` spans are tombstoned when a
    //    newer legacy context arrives so upgraded frames compile identically to
    //    the pre-upgrade view (new `<system_turn_context>` spans use
    //    `LineageKey::None` and are never matched here).
    tombstone_superseded_turn_contexts(meta, all_unprojected_groups);

    // 1. A single oversized latest group degrades its largest spans in place.
    if let Some(last_group) = all_unprojected_groups.last() {
        let cap = b_l0_high.max(1).min(b_hist);
        let mut last_cost: u32 = last_group
            .spans
            .iter()
            .map(|span| effective_span_tokens(meta, last_group.group_id, span))
            .fold(0u32, u32::saturating_add);
        if last_cost > cap {
            let mut candidates: Vec<&SpanHeader> = last_group
                .spans
                .iter()
                .filter(|span| {
                    span.raw_token_cost > span.l1_token_cost
                        && resolve_span_render_mode(meta, last_group.group_id, span.seq_no)
                            == SpanRenderMode::L0Verbatim
                })
                .collect();
            candidates.sort_by_key(|span| {
                std::cmp::Reverse(span.raw_token_cost.saturating_sub(span.l1_token_cost))
            });
            for span in candidates {
                if last_cost <= cap {
                    break;
                }
                meta.forced_stub_seqs.insert(span.seq_no);
                last_cost = last_cost.saturating_sub(span.raw_token_cost - span.l1_token_cost);
            }
        }
    }

    // 2. Decouple L0 cooling from Layer-2/3 archive adoption to preserve
    //    provider KV-cache prefix stability:
    //    - 2a. L0 cooling (`initial_l0 > b_l0_high`): shrink the verbatim L0
    //      tail down to `b_l0_low` and freeze tombstones ONLY inside the
    //      newly-cooled band `[old_l0_start, saved_l0_start_group)`. Layer 1
    //      (System), Layer 2 (Archive), Layer 3 (Rules), and all already-cooled
    //      L1 spans (`< old_l0_start`) stay byte-immutable and KV-cache hot.
    //    - 2b. Archive adoption (`post_cool_l1 > b_l1_cap && has_staged`): once
    //      accumulated L1 exceeds its budget and background seals are ready,
    //      adopt staged episodes/eras, anchor the live rule board, evict excess
    //      eras, and run full-L1 tombstoning together in one batched prefix
    //      rebuild.
    let mut active_groups = groups_after(all_unprojected_groups, meta.projected_sealed_seq);
    let initial_l0 = sum_zone_tokens(meta, active_groups, true);
    let old_l0_start = meta.saved_l0_start_group;
    if initial_l0 > b_l0_high {
        sweep_l0_down(meta, active_groups, b_l0_low);
        if policy.aggressive_file_tombstone && meta.saved_l0_start_group > old_l0_start {
            freeze_tombstones_in_range(
                meta,
                active_groups,
                old_l0_start,
                meta.saved_l0_start_group,
            );
        }
    }

    let post_cool_l1 = sum_zone_tokens(meta, active_groups, false);
    let has_staged = meta.latest_sealed_seq > meta.projected_sealed_seq
        || meta.latest_era_covered_ep > meta.projected_era_covered_ep;
    let active_eras = meta
        .projected_era_id_upto
        .saturating_sub(meta.evicted_era_upto);
    let archive_over_cap = active_eras > MAX_ACTIVE_ERAS
        || (active_eras > MIN_ACTIVE_ERAS && archive_tokens_fn(meta).era_tokens > b_archive_cap);
    if (post_cool_l1 > b_l1_cap && has_staged) || archive_over_cap {
        meta.projected_sealed_seq = meta.latest_sealed_seq;
        meta.projected_era_id_upto = meta.latest_era_id;
        meta.projected_era_covered_ep = meta.latest_era_covered_ep;
        anchor_rule_board_snapshot(meta, rule_board);
        evict_excess_eras(
            meta,
            b_archive_cap,
            0,
            &mut archive_tokens_fn,
            &mut era_end_seq_lookup,
        );
        gc_sealed_sets(meta);
        active_groups = groups_after(active_groups, meta.projected_sealed_seq);
        if policy.aggressive_file_tombstone {
            freeze_tombstones_before(meta, active_groups, meta.saved_l0_start_group);
        }
    }

    // 3. The 85% hard watermark is a zero-wait emergency ladder.
    let mut pending_era_tokens: u32 = 0;
    let mut pending_ep_tokens: u32 = 0;
    let (_, mut compiled_tokens) =
        total_compiled_tokens(meta, active_groups, &mut archive_tokens_fn, 0);
    let mut archive_tokens;

    if compiled_tokens > b_hard {
        meta.projected_sealed_seq = meta.latest_sealed_seq;
        meta.projected_era_id_upto = meta.latest_era_id;
        meta.projected_era_covered_ep = meta.latest_era_covered_ep;
        anchor_rule_board_snapshot(meta, rule_board);
        evict_excess_eras(
            meta,
            b_archive_cap,
            0,
            &mut archive_tokens_fn,
            &mut era_end_seq_lookup,
        );
        gc_sealed_sets(meta);
        active_groups = groups_after(active_groups, meta.projected_sealed_seq);

        sweep_l0_down(meta, active_groups, b_l0_low);
        freeze_tombstones_before(meta, active_groups, latest_group_id);

        (archive_tokens, compiled_tokens) =
            total_compiled_tokens(meta, active_groups, &mut archive_tokens_fn, 0);

        if compiled_tokens > b_hard {
            meta.saved_l0_start_group = latest_group_id;
            (archive_tokens, compiled_tokens) =
                total_compiled_tokens(meta, active_groups, &mut archive_tokens_fn, 0);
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
            pending_era_tokens = pending_era_tokens.saturating_add(FALLBACK_ERA_ESTIMATE_TOKENS);
            evict_excess_eras(
                meta,
                b_archive_cap,
                pending_era_tokens,
                &mut archive_tokens_fn,
                &mut era_end_seq_lookup,
            );
            (archive_tokens, compiled_tokens) = total_compiled_tokens(
                meta,
                active_groups,
                &mut archive_tokens_fn,
                pending_era_tokens,
            );
        }

        if compiled_tokens > b_hard && active_groups.len() > 1 {
            let mut index = 0usize;
            let mut projected_after_seal =
                compiled_tokens.saturating_add(FALLBACK_EPISODE_ESTIMATE_TOKENS);
            let mut removed_tokens = 0u32;
            while index + 1 < active_groups.len() && projected_after_seal > b_hard {
                let group = &active_groups[index];
                let group_tokens: u32 = group
                    .spans
                    .iter()
                    .map(|span| effective_span_tokens(meta, group.group_id, span))
                    .fold(0u32, u32::saturating_add);
                removed_tokens = removed_tokens.saturating_add(group_tokens);
                projected_after_seal = projected_after_seal.saturating_sub(group_tokens);
                index += 1;
            }
            if index > 0
                && (removed_tokens > FALLBACK_EPISODE_ESTIMATE_TOKENS || compiled_tokens > b_hist)
            {
                let start_seq = active_groups[0].first_seq;
                let end_seq = active_groups[index - 1].last_seq;
                outcome
                    .sync_fallback_episode_ranges
                    .push((start_seq, end_seq));
                meta.latest_sealed_seq = end_seq;
                meta.projected_sealed_seq = end_seq;
                meta.latest_episode_id += 1;
                pending_ep_tokens =
                    pending_ep_tokens.saturating_add(FALLBACK_EPISODE_ESTIMATE_TOKENS);
                gc_sealed_sets(meta);
                active_groups = &active_groups[index..];
            }
        }

        let pending_total = pending_era_tokens.saturating_add(pending_ep_tokens);
        (_, compiled_tokens) =
            total_compiled_tokens(meta, active_groups, &mut archive_tokens_fn, pending_total);
        if compiled_tokens > b_hist {
            if let Some(last_group) = active_groups.last() {
                for span in &last_group.spans {
                    if compiled_tokens <= b_hist {
                        break;
                    }
                    if resolve_span_render_mode(meta, last_group.group_id, span.seq_no)
                        == SpanRenderMode::L0Verbatim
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

    // 4. Every append issues at most one soft seal ticket (group and token
    //    capped) plus a 16-episode era ticket when one is due.
    let unsealed_l1 = groups_after(active_groups, meta.latest_sealed_seq)
        .iter()
        .filter(|group| group.group_id < meta.saved_l0_start_group);
    let mut first_unsealed = None;
    let mut unsealed_tokens = 0u32;
    let mut unsealed_count = 0;
    for group in unsealed_l1.clone() {
        first_unsealed.get_or_insert(group);
        unsealed_count += 1;
        for span in &group.spans {
            unsealed_tokens =
                unsealed_tokens.saturating_add(effective_span_tokens(meta, group.group_id, span));
        }
    }
    let soft_limit = ((b_l1_cap as f64) * (policy.soft_seal_trigger_ratio as f64)) as u32;
    let should_seal = unsealed_tokens >= soft_limit
        || (unsealed_count >= SOFT_SEAL_MIN_GROUPS
            && unsealed_tokens >= FALLBACK_EPISODE_ESTIMATE_TOKENS);
    if let Some(first) = first_unsealed.filter(|_| should_seal) {
        let start_seq = first.first_seq;
        let mut end_seq = first.last_seq;
        let mut batch_tokens = 0u32;
        for (index, group) in unsealed_l1.enumerate() {
            let group_tokens: u32 = group
                .spans
                .iter()
                .map(|span| effective_span_tokens(meta, group.group_id, span))
                .fold(0u32, u32::saturating_add);
            if index > 0
                && (index >= SOFT_SEAL_MAX_GROUPS
                    || batch_tokens.saturating_add(group_tokens) > SOFT_SEAL_MAX_TOKENS)
            {
                break;
            }
            batch_tokens = batch_tokens.saturating_add(group_tokens);
            end_seq = group.last_seq;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_borrows_the_exact_group_suffix_across_sequence_gaps() {
        let groups = [1, 5, 9].map(|seq| TurnGroupSummary {
            group_id: TurnGroupId(seq),
            first_seq: seq,
            last_seq: seq + 1,
            spans: Vec::new(),
        });
        for (projected, first) in [(0, 0), (2, 1), (4, 1), (5, 2), (u64::MAX, 3)] {
            let active = groups_after(&groups, projected);
            assert!(std::ptr::eq(active, &groups[first..]));
        }
    }
}
