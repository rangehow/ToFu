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

use crate::channels::reporting::{DecisionChoice, ReportEnvelope};
use crate::router::digest_messages::normalize_language;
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
            // Resolved decisions (by owner or already-settled timeout fallback)
            // are immutable so answered questions are never overwritten or re-asked.
            if let Some(existing) = decisions.get_mut(&decision_id) {
                match &existing.state {
                    DecisionLifecycleState::PendingOwner { expires_at_ms, .. } => {
                        if now_ms < *expires_at_ms {
                            return Ok(GateEvaluationOutcome::SuspendNodeForRedline {
                                decision_id,
                                deduplicated_existing: true,
                                expires_at_ms: *expires_at_ms,
                            });
                        }
                        existing.state = DecisionLifecycleState::AutoResolvedOnTimeout {
                            applied_fallback: existing.timeout_fallback.clone(),
                            expired_at_ms: now_ms,
                        };
                    }
                    DecisionLifecycleState::ResolvedByOwner {
                        chosen_option_id, ..
                    } => {
                        return Ok(GateEvaluationOutcome::SilentAutonomousProceed {
                            audit_id: decision_id,
                            chosen_solution: chosen_option_id.clone(),
                        });
                    }
                    DecisionLifecycleState::AutoResolvedOnTimeout {
                        applied_fallback, ..
                    } => {
                        return Ok(GateEvaluationOutcome::SilentAutonomousProceed {
                            audit_id: decision_id,
                            chosen_solution: format!("{applied_fallback:?}"),
                        });
                    }
                    _ => {}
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
    resolve_redline_by_owner_inner(decisions, None, decision_id, chosen_option_id, now_ms)
}

/// Owner-scoped variant of [`resolve_redline_by_owner`] verifying `rec.owner_id == owner_id`.
pub fn resolve_redline_by_owner_for(
    decisions: &mut BTreeMap<String, StoredRedlineDecision>,
    owner_id: i64,
    decision_id: &str,
    chosen_option_id: &str,
    now_ms: i64,
) -> Result<StoredRedlineDecision, String> {
    resolve_redline_by_owner_inner(
        decisions,
        Some(owner_id),
        decision_id,
        chosen_option_id,
        now_ms,
    )
}

fn resolve_redline_by_owner_inner(
    decisions: &mut BTreeMap<String, StoredRedlineDecision>,
    expected_owner_id: Option<i64>,
    decision_id: &str,
    chosen_option_id: &str,
    now_ms: i64,
) -> Result<StoredRedlineDecision, String> {
    let rec = decisions
        .get_mut(decision_id)
        .ok_or_else(|| format!("Decision '{decision_id}' not found"))?;
    if let Some(owner_id) = expected_owner_id {
        if rec.owner_id != owner_id {
            return Err(format!(
                "Decision '{decision_id}' does not belong to owner {owner_id}"
            ));
        }
    }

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
    trigger_optimistic_memo_rework_inner(
        memos,
        None,
        memo_id,
        chosen_option_id,
        source_router_conv_id,
        now_ms,
    )
}

/// Owner-scoped variant of [`trigger_optimistic_memo_rework`] verifying `memo.owner_id == owner_id`.
pub fn trigger_optimistic_memo_rework_for(
    memos: &mut BTreeMap<String, OptimisticDecisionMemo>,
    owner_id: i64,
    memo_id: &str,
    chosen_option_id: &str,
    source_router_conv_id: String,
    now_ms: i64,
) -> Result<ScopedDirective, String> {
    trigger_optimistic_memo_rework_inner(
        memos,
        Some(owner_id),
        memo_id,
        chosen_option_id,
        source_router_conv_id,
        now_ms,
    )
}

fn trigger_optimistic_memo_rework_inner(
    memos: &mut BTreeMap<String, OptimisticDecisionMemo>,
    expected_owner_id: Option<i64>,
    memo_id: &str,
    chosen_option_id: &str,
    source_router_conv_id: String,
    now_ms: i64,
) -> Result<ScopedDirective, String> {
    let memo = memos
        .get_mut(memo_id)
        .ok_or_else(|| format!("Memo '{memo_id}' not found"))?;
    if let Some(owner_id) = expected_owner_id {
        if memo.owner_id != owner_id {
            return Err(format!(
                "Memo '{memo_id}' does not belong to owner {owner_id}"
            ));
        }
    }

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

impl StoredRedlineDecision {
    /// Convert a pending Tier-3 redline decision into a clean, owner-facing
    /// [`ReportEnvelope::DecisionRequest`] (one-sentence problem + recommended
    /// option + one-sentence reply instruction).
    pub fn to_report_envelope(&self, lang: &str) -> ReportEnvelope {
        let is_en = normalize_language(Some(lang)) == "en";
        let project = self
            .project_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.project_path);
        let preferred_id = match &self.timeout_fallback {
            TimeoutFallbackAction::ApplyConservativeOption { option_id } => {
                Some(option_id.as_str())
            }
            _ => None,
        };
        let recommended_opt = preferred_id
            .and_then(|pid| self.options.iter().find(|o| o.option_id == pid))
            .or_else(|| self.options.first());
        let recommended = recommended_opt
            .map(|o| DecisionChoice {
                code: o.option_id.clone(),
                label: o.label.clone(),
                rationale: o.impact_summary.clone(),
            })
            .unwrap_or_else(|| DecisionChoice {
                code: "approve".to_string(),
                label: if is_en { "Approve" } else { "同意" }.to_string(),
                rationale: String::new(),
            });
        let alternatives: Vec<DecisionChoice> = self
            .options
            .iter()
            .filter(|o| o.option_id != recommended.code)
            .map(|o| DecisionChoice {
                code: o.option_id.clone(),
                label: o.label.clone(),
                rationale: o.impact_summary.clone(),
            })
            .collect();
        let expires_at_ms = match self.state {
            DecisionLifecycleState::PendingOwner { expires_at_ms, .. } => Some(expires_at_ms),
            _ => None,
        };
        let reply_instruction = if is_en {
            format!(
                "Reply \"{}\" to adopt the recommendation, or another option code.",
                recommended.code
            )
        } else {
            format!(
                "回复「{}」采用推荐方案，或回复对应选项编号。",
                recommended.code
            )
        };
        ReportEnvelope::decision_request(
            lang,
            project,
            self.question_title.clone(),
            self.redline_evidence.clone(),
            true,
            recommended,
            alternatives,
            reply_instruction,
            expires_at_ms,
        )
    }
}

impl OptimisticDecisionMemo {
    /// Convert a non-blocking Tier-2 optimistic default memo into a concise
    /// [`ReportEnvelope::DecisionRequest`] (`blocking = false`).
    pub fn to_report_envelope(&self, lang: &str) -> ReportEnvelope {
        let is_en = normalize_language(Some(lang)) == "en";
        let project = self
            .project_path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.project_path);
        let alternatives: Vec<DecisionChoice> = self
            .alternative_options
            .iter()
            .map(|o| DecisionChoice {
                code: o.option_id.clone(),
                label: o.label.clone(),
                rationale: o.impact_summary.clone(),
            })
            .collect();
        let problem = if is_en {
            format!(
                "Proceeding with default \"{}\" without blocking.",
                self.applied_default_option
            )
        } else {
            format!(
                "已先按默认方案「{}」继续推进，未阻塞。",
                self.applied_default_option
            )
        };
        let reply_instruction = if is_en {
            "No action needed to keep the default; reply an alternative code to rework.".to_string()
        } else {
            "认可默认方案无需回复；如需改选请直接回复备选编号。".to_string()
        };
        ReportEnvelope::decision_request(
            lang,
            project,
            self.title.clone(),
            problem,
            false,
            DecisionChoice {
                code: "default".to_string(),
                label: self.applied_default_option.clone(),
                rationale: String::new(),
            },
            alternatives,
            reply_instruction,
            None,
        )
    }
}

#[cfg(test)]
#[path = "decision_gate_tests.rs"]
mod tests;
