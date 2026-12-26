//! Pure zero-hyperparameter dynamic failover planner (`tofu.supply-resilience/v1`).
//!
//! Computes the next [`DispatchDecision`] for any LLM request from live
//! [`SupplyHealthAuthority`] state, candidate capability metadata, and caller
//! [`FailoverPolicy`] without magic weights, arbitrary caps, or tuning knobs.

use std::collections::HashSet;

use tofu_contracts::generated_supply_resilience::{
    FailoverLadder, FailureClass, ScopeHealthStatus, SupplyWaitPayload, TriedRouteReceipt,
};

use super::authority::{ProbeAcquireResult, ProbeLease, SupplyHealthAuthority};
use super::classify::RouteIdentity;
use super::MAX_BACKOFF_LADDER_MS;

/// Policy governing how far automatic failover may travel for one request.
///
/// Defaults to [`FailoverLadder::CrossSupplyTier`] (full 5-level intelligent
/// failover including paid BYO overflow, matching the product mandate of
/// maximizing task completion without user intervention while respecting
/// explicit owner authorization and `local_only` data residency).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FailoverPolicy {
    pub max_ladder: FailoverLadder,
    /// When true (e.g. `BulkFree` / compaction), prefer cheaper/free healthy
    /// models first while still overflowing seamlessly to higher tiers on failure.
    pub prefer_low_cost: bool,
    /// When true (`ResourceStrategy::LocalPrivate`), never spill to non-local routes.
    pub local_only: bool,
    /// Optional hard caller deadline (unix ms). Never wait past this timestamp.
    pub deadline_ms: Option<u64>,
}

impl Default for FailoverPolicy {
    fn default() -> Self {
        Self {
            max_ladder: FailoverLadder::CrossSupplyTier,
            prefer_low_cost: false,
            local_only: false,
            deadline_ms: None,
        }
    }
}

/// Hard capability requirements of the current request. Automatic failover
/// never silently strips required capabilities (vision, video, tools, context).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestRequirements {
    pub needs_tools: bool,
    pub needs_vision: bool,
    pub needs_video: bool,
    pub min_context_tokens: u64,
}

/// One candidate supply slot eligible for ranking by [`plan_next_dispatch`].
#[derive(Clone, Debug, PartialEq)]
pub struct CandidateSlot {
    pub route: RouteIdentity,
    pub endpoint_key: String,
    pub account_label: Option<String>,
    pub runtime: Option<String>,
    pub is_primary_model: bool,
    pub is_same_provider_as_primary: bool,
    pub is_local_private: bool,
    pub supports_tools: bool,
    pub supports_vision: bool,
    pub supports_video: bool,
    pub context_window: Option<u64>,
    /// Higher is stronger quality (0 when unknown).
    pub quality_rank: i64,
    /// Lower is cheaper (`0.0` for free / zero-cost, `f64::INFINITY` when unknown).
    pub unit_cost_usd_per_mtok: f64,
    /// Supply tier priority (0 = free/local, 1 = subscription, 2 = companion credit, 3 = paid BYO).
    pub supply_tier_rank: u8,
    /// Original deterministic rank index from candidate compilation (tie-breaker).
    pub original_index: usize,
}

impl CandidateSlot {
    pub fn ladder_step(&self) -> FailoverLadder {
        if self.is_primary_model {
            if self.is_same_provider_as_primary {
                FailoverLadder::SameModelSiblingAccount
            } else {
                FailoverLadder::SameModelCrossProvider
            }
        } else if self.supply_tier_rank <= 1 {
            FailoverLadder::CrossModelSameTier
        } else {
            FailoverLadder::CrossSupplyTier
        }
    }

    pub fn satisfies(&self, req: &RequestRequirements, policy: &FailoverPolicy) -> bool {
        if self.ladder_step() > policy.max_ladder {
            return false;
        }
        if policy.local_only && !self.is_local_private {
            return false;
        }
        if req.needs_tools && !self.supports_tools {
            return false;
        }
        if req.needs_vision && !self.supports_vision {
            return false;
        }
        if req.needs_video && !self.supports_video {
            return false;
        }
        if req.min_context_tokens > 0 {
            if let Some(win) = self.context_window {
                if win > 0 && win < req.min_context_tokens {
                    return false;
                }
            }
        }
        true
    }
}

/// Actionable decision produced by [`plan_next_dispatch`].
#[derive(Debug)]
pub enum DispatchDecision {
    /// Dispatch immediately onto `candidate_index`, holding optional single-flight
    /// Half-Open [`ProbeLease`] when probing a recovering route.
    Dispatch {
        candidate_index: usize,
        probe_lease: Option<ProbeLease>,
        ladder_step: FailoverLadder,
    },
    /// Every eligible candidate is transiently cooling, and the earliest wake
    /// falls within [`MAX_BACKOFF_LADDER_MS`] (and caller deadline). Emit
    /// `supply_wait` and wait interruptibly on [`SupplyHealthAuthority`].
    WaitUntil { payload: SupplyWaitPayload },
    /// Every eligible candidate is either `NeedsAttention` or long-term
    /// `Exhausted`. Surfaces exact earliest `auto_resume_at_ms` for background
    /// auto-resume and rich receipts of every tried route.
    Exhausted {
        auto_resume_at_ms: Option<u64>,
        tried_routes: Vec<TriedRouteReceipt>,
        summary: String,
    },
}

/// Select the next optimal route, a short observable wait, or truthful
/// exhaustion across all candidate slots using live [`SupplyHealthAuthority`].
#[allow(clippy::too_many_arguments)]
pub fn plan_next_dispatch(
    authority: &SupplyHealthAuthority,
    tenant_id: &str,
    owner_user_id: u64,
    current_routing_revision: u64,
    candidates: &[CandidateSlot],
    requirements: &RequestRequirements,
    policy: &FailoverPolicy,
    lineage_model_key: &str,
    primary_quality_rank: i64,
    deprioritized_providers: &HashSet<String>,
    already_tried_endpoints: &HashSet<String>,
    now_ms: u64,
) -> DispatchDecision {
    let sticky_ep = if !lineage_model_key.is_empty() {
        authority.sticky_endpoint(tenant_id, owner_user_id, lineage_model_key)
    } else {
        None
    };

    // 1. Filter to policy- and capability-admissible candidates not already failed this round.
    let mut admissible_indices: Vec<usize> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c.satisfies(requirements, policy) && !already_tried_endpoints.contains(&c.endpoint_key)
        })
        .map(|(i, _)| i)
        .collect();

    if admissible_indices.is_empty() {
        return DispatchDecision::Exhausted {
            auto_resume_at_ms: None,
            tried_routes: Vec::new(),
            summary: "No capability-compatible route is configured for this request.".to_owned(),
        };
    }

    // Snapshot live availability and observed quota utilization ONCE before
    // dominance evaluation and sorting so (a) unavailable routes can never
    // dominate/suppress healthy fallbacks, and (b) `sort_by` never acquires a
    // mutex or observes concurrent mutations (Rust 1.85 strict weak ordering).
    let slot_admissible_health: Vec<bool> = candidates
        .iter()
        .map(|c| {
            authority
                .evaluate_route(
                    tenant_id,
                    owner_user_id,
                    &c.route,
                    current_routing_revision,
                    now_ms,
                )
                .is_admissible()
        })
        .collect();
    let slot_used_keys: Vec<u64> = candidates
        .iter()
        .map(|c| observed_used_sort_key(authority, tenant_id, owner_user_id, c))
        .collect();

    // Precompute exact zero-hyperparameter lineage-supersession and Pareto
    // dominance flags across currently-available non-primary standard slots so
    // legacy models (e.g. `gemini-3.5-flash`) never outrank newer same-lineage
    // upgrades (`gemini-3.8-flash`) or strictly stronger cheaper peers, while
    // unavailable/cooling routes never suppress healthy fallbacks.
    let slot_lineages: Vec<Option<crate::capability_rank::ModelLineageKey>> = candidates
        .iter()
        .map(|c| crate::capability_rank::parse_model_lineage("", &c.route.logical_model_id))
        .collect();
    let slot_speed: Vec<bool> = candidates
        .iter()
        .map(|c| crate::creator_identity::is_speed_premium_model_id(&c.route.logical_model_id))
        .collect();
    let mut slot_superseded_or_dominated = vec![false; candidates.len()];
    for &ia in &admissible_indices {
        let a = &candidates[ia];
        if a.is_primary_model || !slot_admissible_health[ia] {
            continue;
        }
        for &ib in &admissible_indices {
            if ia == ib || !slot_admissible_health[ib] {
                continue;
            }
            let b = &candidates[ib];
            if b.is_primary_model || slot_speed[ib] {
                continue;
            }
            if b.supply_tier_rank > a.supply_tier_rank {
                continue;
            }
            let same_lineage_upgrade = match (&slot_lineages[ia], &slot_lineages[ib]) {
                (Some(la), Some(lb)) if lb.supersedes(la) => {
                    let quality_ok = b.quality_rank >= a.quality_rank;
                    let price_ok = !policy.prefer_low_cost
                        || cost_sort_key(b.unit_cost_usd_per_mtok)
                            <= cost_sort_key(a.unit_cost_usd_per_mtok);
                    quality_ok && price_ok
                }
                _ => false,
            };
            let pareto_dom = policy.prefer_low_cost
                && b.quality_rank > a.quality_rank
                && b.unit_cost_usd_per_mtok.is_finite()
                && b.unit_cost_usd_per_mtok >= 0.0
                && cost_sort_key(b.unit_cost_usd_per_mtok)
                    <= cost_sort_key(a.unit_cost_usd_per_mtok);
            if same_lineage_upgrade || pareto_dom {
                slot_superseded_or_dominated[ia] = true;
                break;
            }
        }
    }

    // 2. Deterministic zero-hyperparameter lexicographic ordering:
    //    (ladder_step, deprioritized_provider, sticky_kv_affinity,
    //     speed_premium, superseded_or_dominated, quality/cost order,
    //     observed_used_percent, original_index).
    admissible_indices.sort_by(|&ia, &ib| {
        let a = &candidates[ia];
        let b = &candidates[ib];

        let ladder_cmp = a.ladder_step().cmp(&b.ladder_step());
        if ladder_cmp != std::cmp::Ordering::Equal {
            return ladder_cmp;
        }

        let dep_a = deprioritized_providers.contains(&a.route.provider_id);
        let dep_b = deprioritized_providers.contains(&b.route.provider_id);
        if dep_a != dep_b {
            return dep_a.cmp(&dep_b);
        }

        // KV-cache sticky affinity wins among same-model sibling accounts.
        if a.is_primary_model && b.is_primary_model {
            let stick_a = sticky_ep.as_deref() == Some(a.endpoint_key.as_str());
            let stick_b = sticky_ep.as_deref() == Some(b.endpoint_key.as_str());
            if stick_a != stick_b {
                return stick_b.cmp(&stick_a);
            }
            let used_a = slot_used_keys[ia];
            let used_b = slot_used_keys[ib];
            if used_a != used_b {
                return used_a.cmp(&used_b);
            }
        } else {
            // Cross-model failover: always prefer standard models strictly
            // ahead of speed-premium (-fast/-highspeed) variants of equal or
            // lower underlying capability, and frontier models ahead of
            // superseded/Pareto-dominated legacy models; among equal-tier/equal-quality
            // models, always prefer the cheaper known-priced model.
            let speed_a = slot_speed[ia];
            let speed_b = slot_speed[ib];
            if speed_a != speed_b {
                return speed_a.cmp(&speed_b);
            }
            let dom_a = slot_superseded_or_dominated[ia];
            let dom_b = slot_superseded_or_dominated[ib];
            if dom_a != dom_b {
                return dom_a.cmp(&dom_b);
            }
            if policy.prefer_low_cost {
                let cost_a = cost_sort_key(a.unit_cost_usd_per_mtok);
                let cost_b = cost_sort_key(b.unit_cost_usd_per_mtok);
                if cost_a != cost_b {
                    return cost_a.cmp(&cost_b);
                }
                let tier_cmp = a.supply_tier_rank.cmp(&b.supply_tier_rank);
                if tier_cmp != std::cmp::Ordering::Equal {
                    return tier_cmp;
                }
            } else {
                // Quality-preserving cross-model order: >= primary quality first,
                // then strictly descending quality rank, supply tier, and lower
                // known unit cost (`f64::INFINITY` sorts last).
                let ge_a = a.quality_rank >= primary_quality_rank;
                let ge_b = b.quality_rank >= primary_quality_rank;
                if ge_a != ge_b {
                    return ge_b.cmp(&ge_a);
                }
                let q_cmp = b.quality_rank.cmp(&a.quality_rank);
                if q_cmp != std::cmp::Ordering::Equal {
                    return q_cmp;
                }
                let tier_cmp = a.supply_tier_rank.cmp(&b.supply_tier_rank);
                if tier_cmp != std::cmp::Ordering::Equal {
                    return tier_cmp;
                }
                let cost_a = cost_sort_key(a.unit_cost_usd_per_mtok);
                let cost_b = cost_sort_key(b.unit_cost_usd_per_mtok);
                if cost_a != cost_b {
                    return cost_a.cmp(&cost_b);
                }
            }
        }

        a.original_index.cmp(&b.original_index)
    });

    // 3. First pass: prefer strictly Healthy candidates (0 risk of probing a recovering scope).
    let mut half_open_candidates: Vec<usize> = Vec::new();
    let mut earliest_wake: Option<(u64, &CandidateSlot, Option<FailureClass>, String)> = None;
    let mut tried_routes: Vec<TriedRouteReceipt> = Vec::new();

    for &idx in &admissible_indices {
        let cand = &candidates[idx];
        match authority.evaluate_route(
            tenant_id,
            owner_user_id,
            &cand.route,
            current_routing_revision,
            now_ms,
        ) {
            super::authority::RouteAvailability::Healthy => {
                return DispatchDecision::Dispatch {
                    candidate_index: idx,
                    probe_lease: None,
                    ladder_step: cand.ladder_step(),
                };
            }
            super::authority::RouteAvailability::HalfOpenReady { .. } => {
                half_open_candidates.push(idx);
            }
            super::authority::RouteAvailability::Unavailable {
                status,
                failure_class,
                earliest_wake_at_ms,
                detail,
                ..
            } => {
                let class = failure_class.unwrap_or(match status {
                    ScopeHealthStatus::Exhausted => FailureClass::QuotaExhausted,
                    ScopeHealthStatus::NeedsAttention => FailureClass::AuthInvalid,
                    _ => FailureClass::RateLimitBurst,
                });
                let summary = detail
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| status.as_str().to_owned());
                tried_routes.push(TriedRouteReceipt {
                    model: cand.route.logical_model_id.clone(),
                    provider_id: cand.route.provider_id.clone(),
                    account_label: cand.account_label.clone(),
                    runtime: cand.runtime.clone(),
                    failure_class: class,
                    status_summary: summary.chars().take(240).collect(),
                    reset_at_ms: earliest_wake_at_ms,
                });
                if let Some(wake_ms) = earliest_wake_at_ms.filter(|&w| w > now_ms) {
                    if earliest_wake
                        .as_ref()
                        .is_none_or(|(prev, _, _, _)| wake_ms < *prev)
                    {
                        earliest_wake = Some((wake_ms, cand, Some(class), summary));
                    }
                }
            }
        }
    }

    // 4. Second pass: try acquiring an exclusive Single-Flight Half-Open probe lease.
    for idx in half_open_candidates {
        let cand = &candidates[idx];
        match authority.try_acquire_probe(
            tenant_id,
            owner_user_id,
            &cand.route,
            current_routing_revision,
            now_ms,
        ) {
            ProbeAcquireResult::Healthy => {
                return DispatchDecision::Dispatch {
                    candidate_index: idx,
                    probe_lease: None,
                    ladder_step: cand.ladder_step(),
                };
            }
            ProbeAcquireResult::Acquired(lease) => {
                return DispatchDecision::Dispatch {
                    candidate_index: idx,
                    probe_lease: Some(lease),
                    ladder_step: cand.ladder_step(),
                };
            }
            ProbeAcquireResult::Unavailable {
                earliest_wake_at_ms,
                detail,
                failure_class,
                ..
            } => {
                if let Some(wake_ms) = earliest_wake_at_ms.filter(|&w| w > now_ms) {
                    let summary = detail.unwrap_or_else(|| "half_open_probing".to_owned());
                    if earliest_wake
                        .as_ref()
                        .is_none_or(|(prev, _, _, _)| wake_ms < *prev)
                    {
                        earliest_wake = Some((wake_ms, cand, failure_class, summary));
                    }
                }
            }
        }
    }

    // 5. All eligible routes are currently unavailable. Decide WaitUntil vs Exhausted
    //    strictly from the shared backoff ladder ceiling (`MAX_BACKOFF_LADDER_MS` = 120s)
    //    and caller deadline — zero new magic wait thresholds!
    if let Some((wake_ms, cand, class, reason_detail)) = earliest_wake {
        let wait_ms = wake_ms.saturating_sub(now_ms);
        let within_deadline = policy.deadline_ms.is_none_or(|dl| wake_ms <= dl);
        if wait_ms <= MAX_BACKOFF_LADDER_MS && within_deadline {
            let reason = match class {
                Some(FailureClass::RateLimitBurst) => format!(
                    "All {} eligible route(s) are temporarily rate-limited; resuming in {}s.",
                    admissible_indices.len(),
                    wait_ms.div_ceil(1000)
                ),
                Some(FailureClass::QuotaExhausted) => format!(
                    "Quota window resets shortly; resuming {} in {}s.",
                    cand.route.logical_model_id,
                    wait_ms.div_ceil(1000)
                ),
                _ => format!(
                    "Waiting {}s for {} to recover ({reason_detail}).",
                    wait_ms.div_ceil(1000),
                    cand.route.logical_model_id
                ),
            };
            return DispatchDecision::WaitUntil {
                payload: SupplyWaitPayload {
                    wake_at_ms: wake_ms,
                    wait_ms,
                    reason: reason.chars().take(300).collect(),
                    resuming_model: Some(cand.route.logical_model_id.clone()),
                    resuming_provider: Some(cand.route.provider_id.clone()),
                    tried_routes,
                },
            };
        }
        return DispatchDecision::Exhausted {
            auto_resume_at_ms: Some(wake_ms),
            summary: format!(
                "All {} eligible route(s) are exhausted or cooling; earliest recovery at unix ms {wake_ms} ({}).",
                admissible_indices.len(),
                cand.route.logical_model_id
            ),
            tried_routes,
        };
    }

    DispatchDecision::Exhausted {
        auto_resume_at_ms: None,
        summary: format!(
            "All {} eligible route(s) require configuration attention before retrying.",
            admissible_indices.len()
        ),
        tried_routes,
    }
}

/// Select the best healthy fallback model with a strictly larger context window
/// than `current_window` when a prompt overflows context even after compaction.
pub fn select_larger_context_model<'a>(
    current_model: &str,
    current_window: u64,
    candidates: &'a [(String, u64)],
) -> Option<&'a str> {
    candidates
        .iter()
        .filter(|(m, win)| m != current_model && *win > current_window)
        .max_by_key(|(_, win)| *win)
        .map(|(m, _)| m.as_str())
}

fn observed_used_sort_key(
    authority: &SupplyHealthAuthority,
    tenant_id: &str,
    owner_user_id: u64,
    cand: &CandidateSlot,
) -> u64 {
    let key = if cand.route.has_credential_identity() {
        cand.route.credential_scope().canonical_id()
    } else {
        cand.endpoint_key.clone()
    };
    authority
        .observed_used_percent(tenant_id, owner_user_id, &key)
        .map_or(5_000, |pct| (pct.clamp(0.0, 100.0) * 100.0).round() as u64)
}

fn cost_sort_key(cost: f64) -> u64 {
    if !cost.is_finite() || cost < 0.0 {
        u64::MAX
    } else {
        (cost * 1_000_000.0).round() as u64
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resilience::classify::FailureVerdict;
    use tofu_contracts::generated_supply_resilience::{ObservationSource, OutageHorizon};

    fn make_slot(
        model: &str,
        provider: &str,
        cred: &str,
        acct: &str,
        is_primary: bool,
        same_provider: bool,
        quality: i64,
        tier: u8,
        idx: usize,
    ) -> CandidateSlot {
        CandidateSlot {
            route: RouteIdentity {
                provider_id: provider.into(),
                connection_id: format!("conn-{provider}"),
                deployment_id: format!("dep-{provider}-{model}-{acct}"),
                credential_id: cred.into(),
                account_id: acct.into(),
                logical_model_id: model.into(),
                wire_model_id: model.into(),
                routing_revision: 1,
                external_runtime: None,
                is_codex_chatgpt_account: provider == "oauth_codex",
            },
            endpoint_key: format!("ep-{provider}-{model}-{acct}"),
            account_label: (!acct.is_empty()).then(|| acct.to_owned()),
            runtime: Some("tofu_native".into()),
            is_primary_model: is_primary,
            is_same_provider_as_primary: same_provider,
            is_local_private: false,
            supports_tools: true,
            supports_vision: true,
            supports_video: false,
            context_window: Some(200_000),
            quality_rank: quality,
            unit_cost_usd_per_mtok: f64::from(tier) * 2.0,
            supply_tier_rank: tier,
            original_index: idx,
        }
    }

    #[test]
    fn planner_walks_full_5_level_ladder_and_overflows_to_paid_byo_without_losing_capabilities() {
        let auth = SupplyHealthAuthority::new();
        let now = 1_800_000_000_000u64;
        let candidates = vec![
            make_slot(
                "gpt-5.4",
                "oauth_codex",
                "c1",
                "acct-a",
                true,
                true,
                100,
                1,
                0,
            ),
            make_slot(
                "gpt-5.4",
                "oauth_codex",
                "c1",
                "acct-b",
                true,
                true,
                100,
                1,
                1,
            ),
            make_slot("gpt-5.4", "openai_byo", "c2", "", true, false, 100, 3, 2),
            make_slot(
                "claude-opus-4-6",
                "anthropic_byo",
                "c3",
                "",
                false,
                false,
                105,
                3,
                3,
            ),
        ];

        // Exhaust acct-a -> L1 sibling acct-b wins immediately.
        let v_a = FailureVerdict {
            class: FailureClass::QuotaExhausted,
            scope: candidates[0].route.credential_scope(),
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: now + 3_600_000,
                is_quota_window: true,
            },
            persist_durable: true,
            upstream_code: None,
            reset_at_ms: Some(now + 3_600_000),
            quota_snapshot: None,
            detail: "acct-a 5h exhausted".into(),
        };
        auth.record_verdict("t1", 7, &v_a, ObservationSource::LiveHttp, now);

        let d1 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "lin-1:gpt-5.4",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        assert!(matches!(
            d1,
            DispatchDecision::Dispatch {
                candidate_index: 1,
                ladder_step: FailoverLadder::SameModelSiblingAccount,
                ..
            }
        ));

        // Exhaust acct-b -> L2 same-model cross-provider paid BYO wins.
        let v_b = FailureVerdict {
            class: FailureClass::QuotaExhausted,
            scope: candidates[1].route.credential_scope(),
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: now + 3_600_000,
                is_quota_window: true,
            },
            persist_durable: true,
            upstream_code: None,
            reset_at_ms: Some(now + 3_600_000),
            quota_snapshot: None,
            detail: "acct-b 5h exhausted".into(),
        };
        auth.record_verdict("t1", 7, &v_b, ObservationSource::LiveHttp, now);

        let d2 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "lin-1:gpt-5.4",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        assert!(matches!(
            d2,
            DispatchDecision::Dispatch {
                candidate_index: 2,
                ladder_step: FailoverLadder::SameModelCrossProvider,
                ..
            }
        ));

        // Rate-limit openai_byo -> L4 quality-preserving cross-model paid BYO wins.
        let v_oa = FailureVerdict {
            class: FailureClass::RateLimitBurst,
            scope: candidates[2].route.deployment_scope(),
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: now + 15_000,
                is_quota_window: false,
            },
            persist_durable: false,
            upstream_code: None,
            reset_at_ms: Some(now + 15_000),
            quota_snapshot: None,
            detail: "429 burst".into(),
        };
        auth.record_verdict("t1", 7, &v_oa, ObservationSource::LiveHttp, now);

        let d3 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "lin-1:gpt-5.4",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        assert!(matches!(
            d3,
            DispatchDecision::Dispatch {
                candidate_index: 3,
                ladder_step: FailoverLadder::CrossSupplyTier,
                ..
            }
        ));

        // Rate-limit anthropic_byo for 10s -> WaitUntil picks earliest wake (10s <= 120s)!
        let v_cl = FailureVerdict {
            class: FailureClass::RateLimitBurst,
            scope: candidates[3].route.deployment_scope(),
            horizon: OutageHorizon::KnownResetAt {
                reset_at_ms: now + 10_000,
                is_quota_window: false,
            },
            persist_durable: false,
            upstream_code: None,
            reset_at_ms: Some(now + 10_000),
            quota_snapshot: None,
            detail: "429 burst".into(),
        };
        auth.record_verdict("t1", 7, &v_cl, ObservationSource::LiveHttp, now);

        let d4 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "lin-1:gpt-5.4",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        match d4 {
            DispatchDecision::WaitUntil { payload } => {
                assert_eq!(payload.wake_at_ms, now + 10_000);
                assert_eq!(payload.wait_ms, 10_000);
                assert_eq!(payload.resuming_model.as_deref(), Some("claude-opus-4-6"));
                assert_eq!(payload.tried_routes.len(), 4);
            }
            other => panic!("expected WaitUntil, got {other:?}"),
        }
    }

    #[test]
    fn planner_returns_exhausted_with_auto_resume_timestamp_on_long_fleet_outage() {
        let auth = SupplyHealthAuthority::new();
        let now = 1_800_000_000_000u64;
        let candidates = vec![
            make_slot(
                "gpt-5.4",
                "oauth_codex",
                "c1",
                "acct-a",
                true,
                true,
                100,
                1,
                0,
            ),
            make_slot(
                "claude-opus-4-6",
                "oauth_claude",
                "c2",
                "acct-b",
                false,
                false,
                100,
                1,
                1,
            ),
        ];
        for (idx, delta) in [(0usize, 7_200_000u64), (1usize, 1_800_000u64)] {
            let v = FailureVerdict {
                class: FailureClass::QuotaExhausted,
                scope: candidates[idx].route.credential_scope(),
                horizon: OutageHorizon::KnownResetAt {
                    reset_at_ms: now + delta,
                    is_quota_window: true,
                },
                persist_durable: true,
                upstream_code: None,
                reset_at_ms: Some(now + delta),
                quota_snapshot: None,
                detail: "quota exhausted".into(),
            };
            auth.record_verdict("t1", 7, &v, ObservationSource::LiveHttp, now);
        }

        let d = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        match d {
            DispatchDecision::Exhausted {
                auto_resume_at_ms,
                tried_routes,
                ..
            } => {
                assert_eq!(auto_resume_at_ms, Some(now + 1_800_000));
                assert_eq!(tried_routes.len(), 2);
            }
            other => panic!("expected Exhausted, got {other:?}"),
        }
    }

    #[test]
    fn planner_strictly_respects_local_private_residency_and_capability_requirements() {
        let auth = SupplyHealthAuthority::new();
        let now = 1_800_000_000_000u64;
        let mut cloud_vision = make_slot("gpt-5.4", "openai", "c1", "", true, true, 100, 3, 0);
        cloud_vision.supports_vision = true;
        cloud_vision.is_local_private = false;
        let mut local_text = make_slot("qwen-local", "ollama", "c2", "", false, false, 80, 0, 1);
        local_text.supports_vision = false;
        local_text.is_local_private = true;

        // LocalPrivate + needs_vision -> cannot leak to cloud AND cannot pick text-only local.
        let d = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &[cloud_vision, local_text],
            &RequestRequirements {
                needs_vision: true,
                ..Default::default()
            },
            &FailoverPolicy {
                local_only: true,
                ..Default::default()
            },
            "",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        assert!(matches!(d, DispatchDecision::Exhausted { .. }));
    }

    #[test]
    fn planner_prefers_cheaper_equal_quality_model_and_demotes_speed_premium_variants() {
        let auth = SupplyHealthAuthority::new();
        let now = 1_800_000_000_000u64;
        let mut fast_variant = make_slot(
            "deepseek-v4.1-flash-fast",
            "opencode_go",
            "c1",
            "",
            false,
            false,
            120,
            1,
            0,
        );
        fast_variant.unit_cost_usd_per_mtok = f64::INFINITY;
        let mut expensive_std = make_slot(
            "kimi-k3.1-pro",
            "opencode_go",
            "c1",
            "",
            false,
            false,
            100,
            1,
            1,
        );
        expensive_std.unit_cost_usd_per_mtok = 12.0;
        let mut unpriced_std = make_slot(
            "mystery-std",
            "opencode_go",
            "c1",
            "",
            false,
            false,
            100,
            1,
            2,
        );
        unpriced_std.unit_cost_usd_per_mtok = f64::INFINITY;
        let mut cheaper_std = make_slot(
            "deepseek-v4.1-flash-1214",
            "opencode_go",
            "c1",
            "",
            false,
            false,
            100,
            1,
            3,
        );
        cheaper_std.unit_cost_usd_per_mtok = 0.75;

        let candidates = vec![fast_variant, expensive_std, unpriced_std, cheaper_std];
        let d = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        match d {
            DispatchDecision::Dispatch {
                candidate_index, ..
            } => assert_eq!(
                candidates[candidate_index].route.logical_model_id,
                "deepseek-v4.1-flash-1214"
            ),
            other => panic!("expected cheaper standard Dispatch, got {other:?}"),
        }

        // If every standard model is already tried, last-resort failover still dispatches `-fast`.
        let tried: HashSet<String> = candidates[1..]
            .iter()
            .map(|c| c.endpoint_key.clone())
            .collect();
        let d_last = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "",
            100,
            &HashSet::new(),
            &tried,
            now,
        );
        match d_last {
            DispatchDecision::Dispatch {
                candidate_index, ..
            } => assert_eq!(
                candidates[candidate_index].route.logical_model_id,
                "deepseek-v4.1-flash-fast"
            ),
            other => panic!("expected last-resort -fast Dispatch, got {other:?}"),
        }
    }

    #[test]
    fn planner_demotes_superseded_gemini_35_flash_behind_38_flash_and_pareto_frontier() {
        let auth = SupplyHealthAuthority::new();
        let now = 1_750_000_000_000u64;

        let mut g35 = make_slot(
            "gemini-3.5-flash",
            "google",
            "c1",
            "",
            false,
            false,
            50,
            1,
            0,
        );
        g35.context_window = Some(1_048_576);
        g35.unit_cost_usd_per_mtok = 2.61;

        let mut g38 = make_slot(
            "gemini-3.8-flash",
            "google",
            "c1",
            "",
            false,
            false,
            50,
            1,
            1,
        );
        g38.context_window = Some(1_000_000);
        g38.unit_cost_usd_per_mtok = 2.40;

        let mut ds = make_slot(
            "deepseek-v4.1-flash-1214",
            "opencode_go",
            "c2",
            "",
            false,
            false,
            60,
            1,
            2,
        );
        ds.context_window = Some(131_072);
        ds.unit_cost_usd_per_mtok = 0.22;

        let candidates = vec![g35, g38, ds];
        let d1 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "",
            100,
            &HashSet::new(),
            &HashSet::new(),
            now,
        );
        let idx1 = match d1 {
            DispatchDecision::Dispatch {
                candidate_index, ..
            } => candidate_index,
            other => panic!("expected deepseek Dispatch, got {other:?}"),
        };
        assert_eq!(
            candidates[idx1].route.logical_model_id,
            "deepseek-v4.1-flash-1214"
        );

        // After deepseek is tried, `gemini-3.8-flash` (SI 1_000_000) must beat
        // superseded `gemini-3.5-flash` (IEC 1_048_576) despite appearing later.
        let mut tried = HashSet::from([candidates[idx1].endpoint_key.clone()]);
        let d2 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "",
            100,
            &HashSet::new(),
            &tried,
            now,
        );
        let idx2 = match d2 {
            DispatchDecision::Dispatch {
                candidate_index, ..
            } => candidate_index,
            other => panic!("expected gemini-3.8-flash Dispatch, got {other:?}"),
        };
        assert_eq!(candidates[idx2].route.logical_model_id, "gemini-3.8-flash");

        // Only when both newer/stronger candidates are tried does `gemini-3.5-flash` run.
        tried.insert(candidates[idx2].endpoint_key.clone());
        let d3 = plan_next_dispatch(
            &auth,
            "t1",
            7,
            1,
            &candidates,
            &RequestRequirements::default(),
            &FailoverPolicy::default(),
            "",
            100,
            &HashSet::new(),
            &tried,
            now,
        );
        let idx3 = match d3 {
            DispatchDecision::Dispatch {
                candidate_index, ..
            } => candidate_index,
            other => panic!("expected last-resort gemini-3.5-flash Dispatch, got {other:?}"),
        };
        assert_eq!(candidates[idx3].route.logical_model_id, "gemini-3.5-flash");
    }
}
