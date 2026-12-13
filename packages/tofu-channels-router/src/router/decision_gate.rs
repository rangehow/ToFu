#![forbid(unsafe_code)]
//! Three-tier autonomous decision gate (`L1` intercept, `L2` optimistic
//! default + one-click rework, `L3` single-speaker idempotent redline).
//!
//! Responsibility: keep human-facing questions out of `L2` workers, turn
//! reversible product preferences into zero-blocking memos, and make the
//! irreversible redline the only blocking decision — one card per topic,
//! TTL-bounded, auto-fallback on timeout and auto-invalidated when the DAG or
//! context moves on.
//!
//! Entry points: [`evaluate_decision_proposal`], [`resolve_redline_by_owner`],
//! [`trigger_optimistic_memo_rework`], [`sweep_stale_and_expired_decisions`].
//!
//! Invariants: no clock reads (explicit `now_ms`), deterministic ids,
//! `BTreeMap` ordering, and no second pending card for one redline identity.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::router::scoped_directive::{
    compute_directive_id, normalize_exact_project_path, sha256_hex, DirectiveOriginKind,
    ScopedDirective,
};

pub const MIN_REDLINE_TTL_MS: i64 = 5 * 60 * 1_000; // 最短 5 分钟
pub const MAX_REDLINE_TTL_MS: i64 = 4 * 60 * 60 * 1_000; // 最长 4 小时
pub const MIN_EVIDENCE_CHARS: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CallerRole {
    GlobalRouterL0,
    ProjectCoordinatorL1,
    TaskWorkerL2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedlineCategory {
    DestructiveDataDelete,
    ExternalBillingSpend,
    PublicReleaseOrPush,
    SecurityCredentialChange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionOption {
    pub option_id: String,
    pub label: String,
    pub impact_summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum TimeoutFallbackAction {
    SkipAsSafeNoop { fallback_note: String },
    ApplyConservativeOption { option_id: String },
    CancelHighRiskBranch { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "tier", rename_all = "snake_case")]
pub enum DecisionProposal {
    Tier1Engineering {
        project_path: String,
        task_node_id: Option<String>,
        chosen_solution: String,
        rationale: String,
    },
    Tier2OptimisticDefault {
        project_path: String,
        dag_revision: u64,
        task_node_id: String,
        title: String,
        applied_default_option: String,
        alternative_options: Vec<DecisionOption>,
        rework_objective_template: String,
    },
    Tier3Redline {
        project_path: String,
        coordinator_conv_id: String,
        task_node_id: String,
        category: RedlineCategory,
        redline_evidence: String,
        question_title: String,
        options: Vec<DecisionOption>,
        ttl_ms: i64,
        timeout_fallback: TimeoutFallbackAction,
        expected_dag_revision: u64,
        context_sha256: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenterSurface {
    StudioUnifiedInbox,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum StaleInvalidationReason {
    DagRevisionAdvanced { expected: u64, actual: u64 },
    ContextFingerprintChanged,
    DirectiveRevoked,
    NodeAlreadyTerminal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum DecisionLifecycleState {
    PendingOwner {
        expires_at_ms: i64,
        presenter_surface: PresenterSurface,
    },
    ResolvedByOwner {
        chosen_option_id: String,
        resolved_at_ms: i64,
    },
    AutoResolvedOnTimeout {
        applied_fallback: TimeoutFallbackAction,
        expired_at_ms: i64,
    },
    AutoInvalidatedStale {
        stale_reason: StaleInvalidationReason,
        invalidated_at_ms: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StoredRedlineDecision {
    pub decision_id: String,
    pub owner_id: i64,
    pub project_path: String,
    pub coordinator_conv_id: String,
    pub task_node_id: String,
    pub category: RedlineCategory,
    pub redline_evidence: String,
    pub question_title: String,
    pub options: Vec<DecisionOption>,
    pub timeout_fallback: TimeoutFallbackAction,
    pub expected_dag_revision: u64,
    pub context_sha256: String,
    pub created_at_ms: i64,
    pub state: DecisionLifecycleState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum MemoStatus {
    ActiveDefaultApplied,
    SupersededByOwnerRework {
        chosen_option_id: String,
        spawned_directive_id: String,
        reworked_at_ms: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptimisticDecisionMemo {
    pub memo_id: String,
    pub owner_id: i64,
    pub project_path: String,
    pub dag_revision: u64,
    pub task_node_id: String,
    pub title: String,
    pub applied_default_option: String,
    pub alternative_options: Vec<DecisionOption>,
    pub rework_objective_template: String,
    pub created_at_ms: i64,
    pub status: MemoStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum GateEvaluationOutcome {
    SilentAutonomousProceed {
        audit_id: String,
        chosen_solution: String,
    },
    OptimisticProceedWithMemo {
        memo_id: String,
        applied_option: String,
    },
    SuspendNodeForRedline {
        decision_id: String,
        deduplicated_existing: bool,
        expires_at_ms: i64,
    },
}

pub fn compute_redline_decision_id(
    owner_id: i64,
    project_path: &str,
    expected_dag_revision: u64,
    task_node_id: &str,
    category: RedlineCategory,
) -> String {
    let digest = sha256_hex(&format!(
        "{owner_id}:{project_path}:r{expected_dag_revision}:{task_node_id}:{category:?}"
    ));
    format!("dec:{}", &digest[..32])
}

pub fn evaluate_decision_proposal(
    owner_id: i64,
    caller_role: CallerRole,
    proposal: DecisionProposal,
    decisions: &mut BTreeMap<String, StoredRedlineDecision>,
    memos: &mut BTreeMap<String, OptimisticDecisionMemo>,
    now_ms: i64,
) -> Result<GateEvaluationOutcome, String> {
    if caller_role == CallerRole::TaskWorkerL2 {
        return Err(
            "TaskWorkerL2 is forbidden from invoking human decision gate; \
             resolve engineering details locally or escalate to ProjectCoordinatorL1"
                .into(),
        );
    }

    match proposal {
        DecisionProposal::Tier1Engineering {
            project_path,
            task_node_id,
            chosen_solution,
            rationale,
        } => {
            let norm_path = normalize_exact_project_path(&project_path)?;
            if chosen_solution.trim().is_empty() || rationale.trim().is_empty() {
                return Err(
                    "Tier1Engineering requires non-empty chosen_solution and rationale".into(),
                );
            }
            let audit_id = format!(
                "aud:{}",
                &sha256_hex(&format!(
                    "{owner_id}:{norm_path}:{:?}:{now_ms}:{}",
                    task_node_id,
                    chosen_solution.trim()
                ))[..24]
            );
            Ok(GateEvaluationOutcome::SilentAutonomousProceed {
                audit_id,
                chosen_solution: chosen_solution.trim().to_owned(),
            })
        }
        DecisionProposal::Tier2OptimisticDefault {
            project_path,
            dag_revision,
            task_node_id,
            title,
            applied_default_option,
            alternative_options,
            rework_objective_template,
        } => {
            let norm_path = normalize_exact_project_path(&project_path)?;
            if title.trim().is_empty() || task_node_id.trim().is_empty() {
                return Err(
                    "Tier2OptimisticDefault requires non-empty title and task_node_id; \
                     they are part of the memo identity"
                        .into(),
                );
            }
            if applied_default_option.trim().is_empty()
                || rework_objective_template.trim().is_empty()
                || alternative_options.is_empty()
            {
                return Err(
                    "Tier2OptimisticDefault requires applied_default_option, >=1 alternative_options, and rework_objective_template"
                        .into(),
                );
            }
            let memo_id = format!(
                "memo:{}",
                &sha256_hex(&format!(
                    "{owner_id}:{norm_path}:r{dag_revision}:{}:{}",
                    task_node_id.trim(),
                    title.trim()
                ))[..24]
            );
            let memo = memos
                .entry(memo_id.clone())
                .or_insert(OptimisticDecisionMemo {
                    memo_id: memo_id.clone(),
                    owner_id,
                    project_path: norm_path,
                    dag_revision,
                    task_node_id: task_node_id.trim().to_owned(),
                    title: title.trim().to_owned(),
                    applied_default_option: applied_default_option.trim().to_owned(),
                    alternative_options,
                    rework_objective_template: rework_objective_template.trim().to_owned(),
                    created_at_ms: now_ms,
                    status: MemoStatus::ActiveDefaultApplied,
                });
            // Report the STORED memo's applied default: on a deduplicated
            // re-proposal the stored memo wins, and the outcome must not
            // claim a different default was applied than the one recorded.
            Ok(GateEvaluationOutcome::OptimisticProceedWithMemo {
                memo_id,
                applied_option: memo.applied_default_option.clone(),
            })
        }
        DecisionProposal::Tier3Redline {
            project_path,
            coordinator_conv_id,
            task_node_id,
            category,
            redline_evidence,
            question_title,
            options,
            ttl_ms,
            timeout_fallback,
            expected_dag_revision,
            context_sha256,
        } => {
            let norm_path = normalize_exact_project_path(&project_path)?;
            if task_node_id.trim().is_empty()
                || coordinator_conv_id.trim().is_empty()
                || question_title.trim().is_empty()
                || context_sha256.trim().is_empty()
            {
                return Err(
                    "Tier3Redline requires non-empty task_node_id, coordinator_conv_id, \
                     question_title and context_sha256; they are part of the card identity and \
                     staleness witness"
                        .into(),
                );
            }
            if redline_evidence.trim().chars().count() < MIN_EVIDENCE_CHARS {
                return Err(format!(
                    "Tier3Redline requires concrete redline_evidence (>={MIN_EVIDENCE_CHARS} chars)"
                ));
            }
            if options.len() < 2 {
                return Err("Tier3Redline requires at least 2 explicit options".into());
            }
            if let TimeoutFallbackAction::ApplyConservativeOption { ref option_id } =
                timeout_fallback
            {
                if !options.iter().any(|o| &o.option_id == option_id) {
                    return Err(format!(
                        "timeout_fallback option_id '{option_id}' not found in options"
                    ));
                }
            }

            let decision_id = compute_redline_decision_id(
                owner_id,
                &norm_path,
                expected_dag_revision,
                task_node_id.trim(),
                category,
            );

            // 全局唯一发言人幂等锁：同一议题若已挂起，绝不生成第二张确认卡！
            // An existing pending card that has already expired is first
            // settled by its timeout fallback (never a zombie card with a
            // past expiry), then the fresh proposal suspends anew.
            if let Some(existing) = decisions.get_mut(&decision_id) {
                if let DecisionLifecycleState::PendingOwner { expires_at_ms, .. } = existing.state {
                    if now_ms < expires_at_ms {
                        return Ok(GateEvaluationOutcome::SuspendNodeForRedline {
                            decision_id,
                            deduplicated_existing: true,
                            expires_at_ms,
                        });
                    }
                    existing.state = DecisionLifecycleState::AutoResolvedOnTimeout {
                        applied_fallback: existing.timeout_fallback.clone(),
                        expired_at_ms: now_ms,
                    };
                }
            }

            let clamped_ttl = ttl_ms.clamp(MIN_REDLINE_TTL_MS, MAX_REDLINE_TTL_MS);
            let expires_at_ms = now_ms.saturating_add(clamped_ttl);
            decisions.insert(
                decision_id.clone(),
                StoredRedlineDecision {
                    decision_id: decision_id.clone(),
                    owner_id,
                    project_path: norm_path,
                    coordinator_conv_id,
                    task_node_id: task_node_id.trim().to_owned(),
                    category,
                    redline_evidence: redline_evidence.trim().to_owned(),
                    question_title: question_title.trim().to_owned(),
                    options,
                    timeout_fallback,
                    expected_dag_revision,
                    context_sha256,
                    created_at_ms: now_ms,
                    state: DecisionLifecycleState::PendingOwner {
                        expires_at_ms,
                        presenter_surface: PresenterSurface::StudioUnifiedInbox,
                    },
                },
            );
            Ok(GateEvaluationOutcome::SuspendNodeForRedline {
                decision_id,
                deduplicated_existing: false,
                expires_at_ms,
            })
        }
    }
}

pub fn resolve_redline_by_owner(
    decisions: &mut BTreeMap<String, StoredRedlineDecision>,
    decision_id: &str,
    chosen_option_id: &str,
    now_ms: i64,
) -> Result<StoredRedlineDecision, String> {
    let rec = decisions
        .get_mut(decision_id)
        .ok_or_else(|| format!("Decision '{decision_id}' not found"))?;

    match &rec.state {
        DecisionLifecycleState::PendingOwner { expires_at_ms, .. } => {
            if now_ms >= *expires_at_ms {
                return Err(format!(
                    "Decision '{decision_id}' already expired at {expires_at_ms}"
                ));
            }
        }
        other => {
            return Err(format!(
                "Decision '{decision_id}' is no longer pending (state: {other:?})"
            ));
        }
    }

    if !rec.options.iter().any(|o| o.option_id == chosen_option_id) {
        return Err(format!(
            "Option '{chosen_option_id}' is not valid for decision '{decision_id}'"
        ));
    }

    rec.state = DecisionLifecycleState::ResolvedByOwner {
        chosen_option_id: chosen_option_id.to_owned(),
        resolved_at_ms: now_ms,
    };
    Ok(rec.clone())
}

pub fn trigger_optimistic_memo_rework(
    memos: &mut BTreeMap<String, OptimisticDecisionMemo>,
    memo_id: &str,
    chosen_option_id: &str,
    source_router_conv_id: String,
    now_ms: i64,
) -> Result<ScopedDirective, String> {
    let memo = memos
        .get_mut(memo_id)
        .ok_or_else(|| format!("Memo '{memo_id}' not found"))?;

    if !matches!(memo.status, MemoStatus::ActiveDefaultApplied) {
        return Err(format!("Memo '{memo_id}' was already superseded"));
    }

    let chosen = memo
        .alternative_options
        .iter()
        .find(|o| o.option_id == chosen_option_id)
        .ok_or_else(|| format!("Alternative option '{chosen_option_id}' not found in memo"))?;

    let rendered_objective = memo
        .rework_objective_template
        .replace("{option_label}", &chosen.label)
        .replace("{option_id}", &chosen.option_id);

    let origin_kind = DirectiveOriginKind::OptimisticMemoRework {
        memo_id: memo.memo_id.clone(),
    };
    let synthetic_turn_id = format!("rework:{}:{now_ms}", memo.memo_id);
    let directive_id = compute_directive_id(
        memo.owner_id,
        &synthetic_turn_id,
        &memo.project_path,
        &origin_kind,
    );

    memo.status = MemoStatus::SupersededByOwnerRework {
        chosen_option_id: chosen.option_id.clone(),
        spawned_directive_id: directive_id.clone(),
        reworked_at_ms: now_ms,
    };

    Ok(ScopedDirective {
        directive_id,
        owner_id: memo.owner_id,
        source_router_conv_id,
        source_turn_id: synthetic_turn_id,
        target_project_path: memo.project_path.clone(),
        clean_objective: rendered_objective,
        constraints: vec![format!(
            "Incremental rework replacing default '{}' with '{}' from task '{}'",
            memo.applied_default_option, chosen.label, memo.task_node_id
        )],
        origin_kind,
        created_at_ms: now_ms,
        revoked_at_ms: None,
        revoke_reason: None,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectLivenessContext {
    pub current_dag_revision: u64,
    pub context_sha256: String,
    pub revoked_current_directive: bool,
    pub terminal_node_ids: BTreeSet<String>,
}

pub fn sweep_stale_and_expired_decisions(
    decisions: &mut BTreeMap<String, StoredRedlineDecision>,
    project_contexts: &BTreeMap<String, ProjectLivenessContext>,
    now_ms: i64,
) -> Vec<StoredRedlineDecision> {
    let mut transitioned = Vec::new();
    for rec in decisions.values_mut() {
        let DecisionLifecycleState::PendingOwner { expires_at_ms, .. } = rec.state else {
            continue;
        };

        if let Some(ctx) = project_contexts.get(&rec.project_path) {
            if ctx.revoked_current_directive {
                rec.state = DecisionLifecycleState::AutoInvalidatedStale {
                    stale_reason: StaleInvalidationReason::DirectiveRevoked,
                    invalidated_at_ms: now_ms,
                };
                transitioned.push(rec.clone());
                continue;
            }
            if ctx.terminal_node_ids.contains(&rec.task_node_id) {
                rec.state = DecisionLifecycleState::AutoInvalidatedStale {
                    stale_reason: StaleInvalidationReason::NodeAlreadyTerminal,
                    invalidated_at_ms: now_ms,
                };
                transitioned.push(rec.clone());
                continue;
            }
            if ctx.current_dag_revision != rec.expected_dag_revision {
                rec.state = DecisionLifecycleState::AutoInvalidatedStale {
                    stale_reason: StaleInvalidationReason::DagRevisionAdvanced {
                        expected: rec.expected_dag_revision,
                        actual: ctx.current_dag_revision,
                    },
                    invalidated_at_ms: now_ms,
                };
                transitioned.push(rec.clone());
                continue;
            }
            if ctx.context_sha256 != rec.context_sha256 {
                rec.state = DecisionLifecycleState::AutoInvalidatedStale {
                    stale_reason: StaleInvalidationReason::ContextFingerprintChanged,
                    invalidated_at_ms: now_ms,
                };
                transitioned.push(rec.clone());
                continue;
            }
        }

        if now_ms >= expires_at_ms {
            rec.state = DecisionLifecycleState::AutoResolvedOnTimeout {
                applied_fallback: rec.timeout_fallback.clone(),
                expired_at_ms: now_ms,
            };
            transitioned.push(rec.clone());
        }
    }
    transitioned
}

/// Project the only records the Studio inbox may render as live human todos:
/// `PendingOwner` cards whose TTL has not elapsed at `now_ms`. Everything else
/// (resolved, auto-fallback, stale-invalidated, expired) is excluded, so the
/// front end can never show a zombie question.
pub fn pending_owner_decisions(
    decisions: &BTreeMap<String, StoredRedlineDecision>,
    now_ms: i64,
) -> Vec<&StoredRedlineDecision> {
    decisions
        .values()
        .filter(|rec| match rec.state {
            DecisionLifecycleState::PendingOwner { expires_at_ms, .. } => now_ms < expires_at_ms,
            _ => false,
        })
        .collect()
}

/// Active optimistic memos whose default is still applied (the owner can
/// overturn them with one click until rework supersedes them).
pub fn active_optimistic_memos(
    memos: &BTreeMap<String, OptimisticDecisionMemo>,
) -> Vec<&OptimisticDecisionMemo> {
    memos
        .values()
        .filter(|memo| matches!(memo.status, MemoStatus::ActiveDefaultApplied))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::router::scoped_directive::{
        build_validated_scoped_directive, guard_legacy_broadcast_disabled, DirectiveOriginKind,
        EmitDirectiveInput, RouterTurnReceipt,
    };

    #[test]
    fn blocks_wildcard_broadcast_and_enforces_exact_unicast_directive() {
        let mut bound = BTreeSet::new();
        bound.insert("/workspace/proj-alpha".to_owned());
        bound.insert("/workspace/proj-beta".to_owned());
        let mut reserved = BTreeSet::new();
        reserved.insert("/workspace/_router_home".to_owned());

        // 1. 旧广播入口无论传 all 还是 include_workers=true 均被硬拦截
        assert!(guard_legacy_broadcast_disabled(&["all".into()], false)
            .unwrap_err()
            .contains("Broadcast or wildcard target"));
        assert!(
            guard_legacy_broadcast_disabled(&["/workspace/proj-alpha".into()], true)
                .unwrap_err()
                .contains("include_workers=true")
        );

        // 2. 通配符目标直接报错
        let bad = build_validated_scoped_directive(
            EmitDirectiveInput {
                owner_id: 7,
                source_router_conv_id: "conv-r0".into(),
                source_turn_id: "turn-1".into(),
                target_project_path: "*".into(),
                clean_objective: "Update button".into(),
                constraints: vec![],
                origin_kind: DirectiveOriginKind::GlobalRouterTriage,
                now_ms: 1_000,
            },
            &bound,
            &reserved,
        );
        assert!(bad.unwrap_err().contains("Broadcast or wildcard target"));

        // 3. 精准单播：记录其余未被打扰项目数量 = 1
        let (dir, receipt) = build_validated_scoped_directive(
            EmitDirectiveInput {
                owner_id: 7,
                source_router_conv_id: "conv-r0".into(),
                source_turn_id: "turn-1".into(),
                target_project_path: "/workspace/proj-alpha/".into(),
                clean_objective: "Enlarge login primary CTA button".into(),
                constraints: vec!["Only touch frontend/src/auth".into()],
                origin_kind: DirectiveOriginKind::GlobalRouterTriage,
                now_ms: 1_000,
            },
            &bound,
            &reserved,
        )
        .expect("unicast directive succeeds");

        assert_eq!(dir.target_project_path, "/workspace/proj-alpha");
        assert_eq!(
            receipt,
            RouterTurnReceipt::UnicastDirectiveEmitted {
                directive_id: dir.directive_id,
                target_project_path: "/workspace/proj-alpha".into(),
                untouched_project_count: 1,
                created_at_ms: 1_000,
            }
        );
    }

    #[test]
    fn worker_cannot_ask_human_and_duplicate_l3_reports_collapse_to_single_card() {
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();

        // L2 Worker 调用直接被拒
        let worker_err = evaluate_decision_proposal(
            1,
            CallerRole::TaskWorkerL2,
            DecisionProposal::Tier1Engineering {
                project_path: "/workspace/p1".into(),
                task_node_id: Some("n1".into()),
                chosen_solution: "btree".into(),
                rationale: "deterministic".into(),
            },
            &mut decisions,
            &mut memos,
            5_000,
        );
        assert!(worker_err
            .unwrap_err()
            .contains("TaskWorkerL2 is forbidden"));

        // L2 乐观默认先行：0 阻塞待办，生成可一键返工的 Memo
        let l2 = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            DecisionProposal::Tier2OptimisticDefault {
                project_path: "/workspace/p1".into(),
                dag_revision: 2,
                task_node_id: "ui-layout".into(),
                title: "Card density".into(),
                applied_default_option: "Compact".into(),
                alternative_options: vec![DecisionOption {
                    option_id: "spacious".into(),
                    label: "Spacious".into(),
                    impact_summary: "More padding".into(),
                }],
                rework_objective_template: "Switch card layout to {option_label}".into(),
            },
            &mut decisions,
            &mut memos,
            5_000,
        )
        .expect("L2 memo succeeds");
        assert!(decisions.is_empty());
        let GateEvaluationOutcome::OptimisticProceedWithMemo { memo_id, .. } = l2 else {
            panic!("expected memo outcome");
        };

        // 老板事后点击“改用 Spacious”：自动生成精准返工指令
        let rework_dir = trigger_optimistic_memo_rework(
            &mut memos,
            &memo_id,
            "spacious",
            "conv-r0".into(),
            9_000,
        )
        .expect("rework directive");
        assert_eq!(rework_dir.clean_objective, "Switch card layout to Spacious");

        // L3 红线：假设 L1 和 L0 先后触发同一议题 -> 物理上只存 1 张待办卡！
        let make_l3 = || DecisionProposal::Tier3Redline {
            project_path: "/workspace/p1".into(),
            coordinator_conv_id: "conv-c1".into(),
            task_node_id: "drop-col".into(),
            category: RedlineCategory::DestructiveDataDelete,
            redline_evidence: "DROP COLUMN legacy_blob (irreversible)".into(),
            question_title: "Drop legacy_blob column?".into(),
            options: vec![
                DecisionOption {
                    option_id: "keep".into(),
                    label: "Keep column".into(),
                    impact_summary: "Safe".into(),
                },
                DecisionOption {
                    option_id: "drop".into(),
                    label: "Drop column".into(),
                    impact_summary: "Frees 8GB".into(),
                },
            ],
            ttl_ms: 600_000,
            timeout_fallback: TimeoutFallbackAction::SkipAsSafeNoop {
                fallback_note: "Kept legacy_blob intact".into(),
            },
            expected_dag_revision: 2,
            context_sha256: "ctx-v2".into(),
        };

        let first = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            make_l3(),
            &mut decisions,
            &mut memos,
            10_000,
        )
        .unwrap();
        let second = evaluate_decision_proposal(
            1,
            CallerRole::GlobalRouterL0,
            make_l3(),
            &mut decisions,
            &mut memos,
            10_200,
        )
        .unwrap();

        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            first,
            GateEvaluationOutcome::SuspendNodeForRedline {
                deduplicated_existing: false,
                ..
            }
        ));
        assert!(matches!(
            second,
            GateEvaluationOutcome::SuspendNodeForRedline {
                deduplicated_existing: true,
                ..
            }
        ));

        // 验证 DAG 推进到 r3 时，未点确认的旧卡片自动撤回标为 Stale
        let mut stale_store = decisions.clone();
        let mut ctx_map = BTreeMap::new();
        ctx_map.insert(
            "/workspace/p1".to_owned(),
            ProjectLivenessContext {
                current_dag_revision: 3,
                context_sha256: "ctx-v2".into(),
                revoked_current_directive: false,
                terminal_node_ids: BTreeSet::new(),
            },
        );
        let swept_stale = sweep_stale_and_expired_decisions(&mut stale_store, &ctx_map, 20_000);
        assert_eq!(swept_stale.len(), 1);
        assert!(matches!(
            swept_stale[0].state,
            DecisionLifecycleState::AutoInvalidatedStale {
                stale_reason: StaleInvalidationReason::DagRevisionAdvanced {
                    expected: 2,
                    actual: 3
                },
                ..
            }
        ));

        // 验证老板一直没看电脑超时后，自动执行 SkipAsSafeNoop 兜底
        let mut ctx_same = BTreeMap::new();
        ctx_same.insert(
            "/workspace/p1".to_owned(),
            ProjectLivenessContext {
                current_dag_revision: 2,
                context_sha256: "ctx-v2".into(),
                revoked_current_directive: false,
                terminal_node_ids: BTreeSet::new(),
            },
        );
        let swept_exp =
            sweep_stale_and_expired_decisions(&mut decisions, &ctx_same, 10_000 + 600_001);
        assert_eq!(swept_exp.len(), 1);
        assert!(matches!(
            swept_exp[0].state,
            DecisionLifecycleState::AutoResolvedOnTimeout { .. }
        ));
    }

    /// The Studio inbox projection must only ever see live `PendingOwner`
    /// cards: resolved, stale and time-expired records are invisible.
    #[test]
    fn studio_inbox_projection_hides_expired_and_settled_cards() {
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();
        let proposal = DecisionProposal::Tier3Redline {
            project_path: "/workspace/p1".into(),
            coordinator_conv_id: "conv-c1".into(),
            task_node_id: "drop-col".into(),
            category: RedlineCategory::DestructiveDataDelete,
            redline_evidence: "DROP COLUMN legacy_blob (irreversible)".into(),
            question_title: "Drop legacy_blob column?".into(),
            options: vec![
                DecisionOption {
                    option_id: "keep".into(),
                    label: "Keep column".into(),
                    impact_summary: "Safe".into(),
                },
                DecisionOption {
                    option_id: "drop".into(),
                    label: "Drop column".into(),
                    impact_summary: "Frees 8GB".into(),
                },
            ],
            ttl_ms: MIN_REDLINE_TTL_MS,
            timeout_fallback: TimeoutFallbackAction::SkipAsSafeNoop {
                fallback_note: "Kept legacy_blob intact".into(),
            },
            expected_dag_revision: 2,
            context_sha256: "ctx-v2".into(),
        };
        let outcome = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            proposal,
            &mut decisions,
            &mut memos,
            10_000,
        )
        .unwrap();
        let GateEvaluationOutcome::SuspendNodeForRedline {
            decision_id,
            expires_at_ms,
            ..
        } = outcome
        else {
            panic!("expected redline suspension");
        };

        assert_eq!(pending_owner_decisions(&decisions, 10_000).len(), 1);
        assert_eq!(
            pending_owner_decisions(&decisions, expires_at_ms).len(),
            0,
            "an expired card must never be projected as a live todo"
        );

        resolve_redline_by_owner(&mut decisions, &decision_id, "keep", 11_000).unwrap();
        assert_eq!(pending_owner_decisions(&decisions, 11_001).len(), 0);
    }

    fn tier3(ttl_ms: i64, evidence: &str) -> DecisionProposal {
        DecisionProposal::Tier3Redline {
            project_path: "/workspace/p1".into(),
            coordinator_conv_id: "conv-c1".into(),
            task_node_id: "drop-col".into(),
            category: RedlineCategory::DestructiveDataDelete,
            redline_evidence: evidence.into(),
            question_title: "Drop legacy_blob column?".into(),
            options: vec![
                DecisionOption {
                    option_id: "keep".into(),
                    label: "Keep".into(),
                    impact_summary: "Safe".into(),
                },
                DecisionOption {
                    option_id: "drop".into(),
                    label: "Drop".into(),
                    impact_summary: "Frees 8GB".into(),
                },
            ],
            ttl_ms,
            timeout_fallback: TimeoutFallbackAction::SkipAsSafeNoop {
                fallback_note: "kept intact".into(),
            },
            expected_dag_revision: 2,
            context_sha256: "ctx-v2".into(),
        }
    }

    #[test]
    fn path_spellings_collapse_to_one_identity_and_traversal_is_rejected() {
        for spelling in [
            "/workspace/p1",
            "/workspace/p1/",
            "/workspace//p1",
            "/workspace/./p1",
        ] {
            assert_eq!(
                normalize_exact_project_path(spelling).unwrap(),
                "/workspace/p1",
                "{spelling}"
            );
        }
        assert_eq!(
            normalize_exact_project_path("proj\\sub").unwrap(),
            "proj/sub"
        );
        assert_eq!(normalize_exact_project_path("//").unwrap(), "/");
        for (bad, needle) in [
            ("", "cannot be empty"),
            ("  ", "cannot be empty"),
            ("*", "Broadcast or wildcard target"),
            ("all", "Broadcast or wildcard target"),
            ("ALL", "Broadcast or wildcard target"),
            (".", "Broadcast or wildcard target"),
            ("..", "Broadcast or wildcard target"),
            ("/a/../b", "Path traversal"),
            ("a/../b", "Path traversal"),
            ("a\\..\\b", "Path traversal"),
            ("wild*card", "Invalid wildcard"),
            ("what?", "Invalid wildcard"),
        ] {
            let err = normalize_exact_project_path(bad).unwrap_err();
            assert!(
                err.contains(needle),
                "must reject {bad:?} with {needle:?}, got {err:?}"
            );
        }
        // The same redline proposed under two spellings dedupes to one card.
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();
        let GateEvaluationOutcome::SuspendNodeForRedline { decision_id, .. } =
            evaluate_decision_proposal(
                1,
                CallerRole::ProjectCoordinatorL1,
                tier3(600_000, "DROP COLUMN legacy_blob"),
                &mut decisions,
                &mut memos,
                10_000,
            )
            .unwrap()
        else {
            panic!("redline")
        };
        let mut respelled = tier3(600_000, "DROP COLUMN legacy_blob");
        if let DecisionProposal::Tier3Redline { project_path, .. } = &mut respelled {
            *project_path = "/workspace//./p1/".into();
        }
        let second = evaluate_decision_proposal(
            1,
            CallerRole::GlobalRouterL0,
            respelled,
            &mut decisions,
            &mut memos,
            10_100,
        )
        .unwrap();
        assert_eq!(decisions.len(), 1, "respelling must not mint a second card");
        assert!(
            matches!(second, GateEvaluationOutcome::SuspendNodeForRedline { deduplicated_existing: true, decision_id: ref id, .. } if id == &decision_id)
        );
    }

    #[test]
    fn tier_validations_and_worker_rejection_cover_every_tier() {
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();
        let mut eval = |p: DecisionProposal, role: CallerRole| {
            evaluate_decision_proposal(1, role, p, &mut decisions, &mut memos, 5_000)
        };
        // Worker is rejected for every tier, before any field validation.
        assert!(eval(
            tier3(600_000, "DROP COLUMN legacy_blob"),
            CallerRole::TaskWorkerL2
        )
        .unwrap_err()
        .contains("TaskWorkerL2 is forbidden"));
        // Tier1 blanks.
        for (solution, rationale) in [("", "r"), ("s", "  "), (" ", " ")] {
            assert!(eval(
                DecisionProposal::Tier1Engineering {
                    project_path: "/workspace/p1".into(),
                    task_node_id: None,
                    chosen_solution: solution.into(),
                    rationale: rationale.into(),
                },
                CallerRole::ProjectCoordinatorL1
            )
            .unwrap_err()
            .contains("Tier1Engineering requires non-empty"));
        }
        assert!(eval(
            DecisionProposal::Tier1Engineering {
                project_path: "*".into(),
                task_node_id: None,
                chosen_solution: "s".into(),
                rationale: "r".into(),
            },
            CallerRole::ProjectCoordinatorL1
        )
        .unwrap_err()
        .contains("Broadcast or wildcard target"));
        // Tier2 blanks: identity fields, default, template, alternatives.
        let tier2 = |title: &str, task: &str, default: &str, alts: Vec<DecisionOption>| {
            DecisionProposal::Tier2OptimisticDefault {
                project_path: "/workspace/p1".into(),
                dag_revision: 1,
                task_node_id: task.into(),
                title: title.into(),
                applied_default_option: default.into(),
                alternative_options: alts,
                rework_objective_template: "Now {option_label}".into(),
            }
        };
        let one_alt = vec![DecisionOption {
            option_id: "a".into(),
            label: "A".into(),
            impact_summary: "i".into(),
        }];
        assert!(eval(
            tier2("", "n", "d", one_alt.clone()),
            CallerRole::ProjectCoordinatorL1
        )
        .unwrap_err()
        .contains("non-empty title and task_node_id"));
        assert!(eval(
            tier2("t", " ", "d", one_alt.clone()),
            CallerRole::ProjectCoordinatorL1
        )
        .unwrap_err()
        .contains("non-empty title and task_node_id"));
        assert!(eval(
            tier2("t", "n", " ", one_alt.clone()),
            CallerRole::ProjectCoordinatorL1
        )
        .unwrap_err()
        .contains("applied_default_option"));
        assert!(eval(
            tier2("t", "n", "d", vec![]),
            CallerRole::ProjectCoordinatorL1
        )
        .unwrap_err()
        .contains("alternative_options"));
        // Tier3: short evidence, identity blanks, dangling fallback option.
        assert!(
            eval(tier3(600_000, "short"), CallerRole::ProjectCoordinatorL1)
                .unwrap_err()
                .contains("concrete redline_evidence")
        );
        let mut dangling = tier3(600_000, "DROP COLUMN legacy_blob");
        if let DecisionProposal::Tier3Redline {
            timeout_fallback, ..
        } = &mut dangling
        {
            *timeout_fallback = TimeoutFallbackAction::ApplyConservativeOption {
                option_id: "ghost".into(),
            };
        }
        assert!(eval(dangling, CallerRole::ProjectCoordinatorL1)
            .unwrap_err()
            .contains("option_id 'ghost' not found"));
        assert!(
            decisions.is_empty() && memos.is_empty(),
            "rejected proposals store nothing"
        );
    }

    #[test]
    fn tier2_dedup_reports_the_stored_default_not_the_reproposal() {
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();
        let proposal = |default: &str| DecisionProposal::Tier2OptimisticDefault {
            project_path: "/workspace/p1".into(),
            dag_revision: 2,
            task_node_id: "ui".into(),
            title: "Density".into(),
            applied_default_option: default.into(),
            alternative_options: vec![DecisionOption {
                option_id: "roomy".into(),
                label: "Roomy".into(),
                impact_summary: "i".into(),
            }],
            rework_objective_template: "Use {option_label} ({option_id})".into(),
        };
        let first = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            proposal("Compact"),
            &mut decisions,
            &mut memos,
            5_000,
        )
        .unwrap();
        let second = evaluate_decision_proposal(
            1,
            CallerRole::GlobalRouterL0,
            proposal("Roomy"),
            &mut decisions,
            &mut memos,
            6_000,
        )
        .unwrap();
        assert_eq!(memos.len(), 1);
        let GateEvaluationOutcome::OptimisticProceedWithMemo {
            memo_id,
            applied_option,
        } = &second
        else {
            panic!("memo")
        };
        assert_eq!(
            applied_option, "Compact",
            "outcome must report the stored memo default"
        );
        assert_eq!(memos[memo_id].applied_default_option, "Compact");
        assert!(
            matches!(first, GateEvaluationOutcome::OptimisticProceedWithMemo { memo_id: ref a, .. } if a == memo_id)
        );
        // Rework is one-shot: a second rework of a superseded memo fails.
        let dir =
            trigger_optimistic_memo_rework(&mut memos, memo_id, "roomy", "conv-r".into(), 7_000)
                .unwrap();
        assert_eq!(dir.clean_objective, "Use Roomy (roomy)");
        assert!(trigger_optimistic_memo_rework(
            &mut memos,
            memo_id,
            "roomy",
            "conv-r".into(),
            8_000
        )
        .unwrap_err()
        .contains("already superseded"));
        assert!(trigger_optimistic_memo_rework(
            &mut memos,
            "memo:missing",
            "roomy",
            "conv-r".into(),
            8_000
        )
        .unwrap_err()
        .contains("not found"));
        assert!(active_optimistic_memos(&memos).is_empty());
    }

    #[test]
    fn redline_ttl_clamps_and_expired_dedup_settles_by_timeout_first() {
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();
        // Below-minimum TTL clamps up to the floor; above-maximum down to cap.
        let low = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            tier3(1, "DROP COLUMN legacy_blob"),
            &mut decisions,
            &mut memos,
            10_000,
        )
        .unwrap();
        let GateEvaluationOutcome::SuspendNodeForRedline {
            decision_id,
            expires_at_ms,
            ..
        } = low
        else {
            panic!("redline")
        };
        assert_eq!(expires_at_ms, 10_000 + MIN_REDLINE_TTL_MS);
        // Re-proposing after expiry settles the old card by its fallback
        // and suspends a fresh one — never a zombie with a past expiry.
        let fresh_at = expires_at_ms + 1;
        let again = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            tier3(1, "DROP COLUMN legacy_blob"),
            &mut decisions,
            &mut memos,
            fresh_at,
        )
        .unwrap();
        let GateEvaluationOutcome::SuspendNodeForRedline {
            decision_id: id2,
            deduplicated_existing,
            expires_at_ms: exp2,
        } = again
        else {
            panic!("redline")
        };
        assert_eq!(id2, decision_id, "same identity re-suspends");
        assert!(!deduplicated_existing);
        assert!(exp2 > fresh_at, "fresh card must be live");
        assert_eq!(decisions.len(), 1);
        assert!(matches!(
            decisions[&decision_id].state,
            DecisionLifecycleState::PendingOwner { .. }
        ));
    }

    #[test]
    fn resolve_and_sweep_state_machine_edges_and_precedence() {
        let mut decisions = BTreeMap::new();
        let mut memos = BTreeMap::new();
        let outcome = evaluate_decision_proposal(
            1,
            CallerRole::ProjectCoordinatorL1,
            tier3(MAX_REDLINE_TTL_MS + 1, "DROP COLUMN legacy_blob"),
            &mut decisions,
            &mut memos,
            10_000,
        )
        .unwrap();
        let GateEvaluationOutcome::SuspendNodeForRedline {
            decision_id,
            expires_at_ms,
            ..
        } = outcome
        else {
            panic!("redline")
        };
        assert_eq!(
            expires_at_ms,
            10_000 + MAX_REDLINE_TTL_MS,
            "ttl clamps at the cap"
        );
        // Resolve failures: unknown id, unknown option, at/after expiry.
        assert!(
            resolve_redline_by_owner(&mut decisions, "dec:nope", "keep", 11_000)
                .unwrap_err()
                .contains("not found")
        );
        assert!(
            resolve_redline_by_owner(&mut decisions, &decision_id, "ghost", 11_000)
                .unwrap_err()
                .contains("Option 'ghost' is not valid")
        );
        assert!(
            resolve_redline_by_owner(&mut decisions, &decision_id, "keep", expires_at_ms)
                .unwrap_err()
                .contains("already expired")
        );
        // Sweep precedence: revoked > terminal > dag > context > expiry.
        let ctx = |revoked: bool, terminal: bool, rev: u64, sha: &str| {
            let mut map = BTreeMap::new();
            let mut terms = BTreeSet::new();
            if terminal {
                terms.insert("drop-col".to_owned());
            }
            map.insert(
                "/workspace/p1".to_owned(),
                ProjectLivenessContext {
                    current_dag_revision: rev,
                    context_sha256: sha.into(),
                    revoked_current_directive: revoked,
                    terminal_node_ids: terms,
                },
            );
            map
        };
        let mut probe = decisions.clone();
        let swept = sweep_stale_and_expired_decisions(
            &mut probe,
            &ctx(true, true, 99, "other"),
            expires_at_ms + 1,
        );
        assert!(matches!(
            swept[0].state,
            DecisionLifecycleState::AutoInvalidatedStale {
                stale_reason: StaleInvalidationReason::DirectiveRevoked,
                ..
            }
        ));
        let mut probe = decisions.clone();
        let swept = sweep_stale_and_expired_decisions(
            &mut probe,
            &ctx(false, true, 99, "other"),
            expires_at_ms + 1,
        );
        assert!(matches!(
            swept[0].state,
            DecisionLifecycleState::AutoInvalidatedStale {
                stale_reason: StaleInvalidationReason::NodeAlreadyTerminal,
                ..
            }
        ));
        let mut probe = decisions.clone();
        let swept = sweep_stale_and_expired_decisions(
            &mut probe,
            &ctx(false, false, 99, "other"),
            expires_at_ms + 1,
        );
        assert!(matches!(
            swept[0].state,
            DecisionLifecycleState::AutoInvalidatedStale {
                stale_reason: StaleInvalidationReason::DagRevisionAdvanced {
                    expected: 2,
                    actual: 99
                },
                ..
            }
        ));
        let mut probe = decisions.clone();
        let swept = sweep_stale_and_expired_decisions(
            &mut probe,
            &ctx(false, false, 2, "other"),
            expires_at_ms + 1,
        );
        assert!(matches!(
            swept[0].state,
            DecisionLifecycleState::AutoInvalidatedStale {
                stale_reason: StaleInvalidationReason::ContextFingerprintChanged,
                ..
            }
        ));
        // Unknown project context: only expiry applies; sweep is idempotent.
        let mut probe = decisions.clone();
        assert!(
            sweep_stale_and_expired_decisions(&mut probe, &BTreeMap::new(), expires_at_ms - 1)
                .is_empty()
        );
        let swept = sweep_stale_and_expired_decisions(&mut probe, &BTreeMap::new(), expires_at_ms);
        assert_eq!(swept.len(), 1);
        assert!(
            sweep_stale_and_expired_decisions(&mut probe, &BTreeMap::new(), expires_at_ms + 5)
                .is_empty(),
            "second sweep transitions nothing"
        );
        // Successful resolve is terminal and cannot be repeated.
        let resolved =
            resolve_redline_by_owner(&mut decisions, &decision_id, "drop", 12_000).unwrap();
        assert!(
            matches!(resolved.state, DecisionLifecycleState::ResolvedByOwner { chosen_option_id, resolved_at_ms: 12_000 } if chosen_option_id == "drop")
        );
        assert!(
            resolve_redline_by_owner(&mut decisions, &decision_id, "keep", 12_001)
                .unwrap_err()
                .contains("is no longer pending")
        );
    }

    #[test]
    fn directive_revocation_is_idempotent_and_validated() {
        use crate::router::scoped_directive::mark_directive_revoked;
        let mut bound = BTreeSet::new();
        bound.insert("/workspace/p1".to_owned());
        let (mut dir, _) = build_validated_scoped_directive(
            EmitDirectiveInput {
                owner_id: 1,
                source_router_conv_id: "c".into(),
                source_turn_id: "t".into(),
                target_project_path: "/workspace/p1".into(),
                clean_objective: "Do work".into(),
                constraints: vec!["  keep  ".into(), " ".into()],
                origin_kind: DirectiveOriginKind::GlobalRouterTriage,
                now_ms: 100,
            },
            &bound,
            &BTreeSet::new(),
        )
        .unwrap();
        // Constraints are cleaned; objective trimming is consistent.
        assert_eq!(dir.constraints, vec!["keep".to_owned()]);
        assert_eq!(
            mark_directive_revoked(&mut dir, "  ", 200).unwrap_err(),
            "revoke reason cannot be empty"
        );
        let first = mark_directive_revoked(&mut dir, "owner revoked", 200).unwrap();
        // Second revoke (even with another reason/time) keeps the first.
        let second = mark_directive_revoked(&mut dir, "different reason", 999).unwrap();
        assert_eq!(first, second);
        assert_eq!(dir.revoked_at_ms, Some(200));
        assert_eq!(dir.revoke_reason.as_deref(), Some("owner revoked"));
        // Unbound and reserved targets are rejected at build time.
        let build = |target: &str| {
            build_validated_scoped_directive(
                EmitDirectiveInput {
                    owner_id: 1,
                    source_router_conv_id: "c".into(),
                    source_turn_id: "t".into(),
                    target_project_path: target.into(),
                    clean_objective: "Do".into(),
                    constraints: vec![],
                    origin_kind: DirectiveOriginKind::GlobalRouterTriage,
                    now_ms: 1,
                },
                &bound,
                &BTreeSet::from(["/workspace/sys".to_owned()]),
            )
        };
        assert!(build("/workspace/unbound")
            .unwrap_err()
            .contains("not registered"));
        assert!(build("/workspace/sys")
            .unwrap_err()
            .contains("Reserved system workspace"));
        assert!(
            build("/workspace/p1/../p1")
                .unwrap_err()
                .contains("Path traversal"),
            "traversal respelling rejected"
        );
    }
}
