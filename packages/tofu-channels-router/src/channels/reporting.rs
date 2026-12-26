//! Single Reporting Policy & strongly-typed `ReportEnvelope` IR.
//!
//! Covers the 4 golden owner-reporting scenarios across all IM channels:
//! 1. `MilestoneDelivery` — conclusion first + quantified outcomes + acceptance evidence + next steps
//! 2. `DecisionRequest` — one-sentence problem + recommended option + one-sentence reply instruction
//! 3. `ProgressDigest` — overall health + real progress + blockers + cost overview (suppressed when unchanged)
//! 4. `IncidentAlert` — blast radius / impact + self-healing actions taken + whether owner intervention is needed
//!
//! Pure event & state-change deduplication via canonical SHA-256 fingerprints —
//! zero magic tuning hyperparameters, cooldown windows, or count caps (Standing Principle 5).

use std::collections::BTreeMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::router::digest_messages::normalize_language;
use crate::util::{canonical_json_sorted, sha256_hex};

pub const REPORT_SCHEMA_VERSION: u32 = 1;

/// Owner-facing progress liveness contract (docs/CHANNELS.md C15).
///
/// While work is active, the owner must hear from Tofu at least once per
/// contract window even when substantive state is unchanged, so continuous
/// work can never be deduplicated into silence. This is a correctness/liveness
/// contract (defined once, named after its owner-facing liveness guarantee),
/// never a tuning knob (Standing Principle 5).
pub const PROGRESS_LIVENESS_CONTRACT_MS: i64 = 30 * 60 * 1_000;

/// Current active work stage reported by the caller for low-noise liveness
/// updates. `active = false` (or no activity) means idle: nothing is sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgressActivity {
    pub active: bool,
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_step: Option<String>,
}

impl ProgressActivity {
    pub fn active(stage: impl Into<String>, next_step: Option<String>) -> Self {
        Self {
            active: true,
            stage: sanitize_owner_copy(&stage.into()),
            next_step: next_step
                .map(|s| sanitize_owner_copy(&s))
                .filter(|s| !s.is_empty()),
        }
    }

    pub fn idle() -> Self {
        Self {
            active: false,
            stage: String::new(),
            next_step: None,
        }
    }
}

/// Outcome of one progress-report evaluation (`ReportDeduplicator::evaluate_progress`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressEmission {
    /// Nothing to send (duplicate inside the liveness contract window, or idle).
    Suppressed,
    /// Substantive state changed: stage advance / task completion / blocker
    /// appeared or resolved / owner decision needed / delivery.
    Substantive,
    /// Work is active with unchanged state and the liveness contract elapsed.
    Liveness,
}

/// Visual urgency / tone of a report (drives platform badges and card header colors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportSeverity {
    Info,
    Success,
    ActionRequired,
    Warning,
    Critical,
}

/// Quantified outcome metric for milestone/delivery reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportMetric {
    pub label: String,
    pub value: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<String>,
}

/// Concrete verification / acceptance evidence item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportEvidence {
    pub label: String,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

/// Candidate option for a blocking/non-blocking decision card.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionChoice {
    pub code: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub rationale: String,
}

/// Global health classification for periodic progress digests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DigestHealth {
    Healthy,
    Attention,
    Degraded,
}

/// One concise progress, blocker, or incident line inside a periodic digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DigestItem {
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// Optional stable semantic identity used by [`ReportEnvelope::state_fingerprint`]
    /// instead of volatile display counters (e.g. occurrence counts), so recurring
    /// ticks of an already-reported incident do not re-trigger spam.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
}

impl DigestItem {
    pub fn fingerprint_value(&self) -> Value {
        if let Some(key) = self.state_key.as_deref().filter(|s| !s.trim().is_empty()) {
            json!({
                "stateKey": key,
                "project": self.project,
            })
        } else {
            json!({
                "title": self.title,
                "detail": self.detail,
                "project": self.project,
            })
        }
    }
}

/// Compact cost overview inside a periodic digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CostOverview {
    /// Formatted monetary string (e.g. `"$1.42"` or `"¥10.20"`).
    pub total_cost: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// The 4 golden reporting scenarios enforced by the Single Reporting Policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "scenario", rename_all = "snake_case")]
pub enum ReportKind {
    /// ① 里程碑 / 交付完成汇报：结论先行 + 量化成果 + 验收证据 + 下一步
    #[serde(rename_all = "camelCase")]
    MilestoneDelivery {
        title: String,
        conclusion: String,
        #[serde(default)]
        metrics: Vec<ReportMetric>,
        #[serde(default)]
        evidence: Vec<ReportEvidence>,
        #[serde(default)]
        next_steps: Vec<String>,
    },
    /// ② 阻塞 / 待拍板决策：一句话问题 + 推荐方案 + 一句话回复指令
    #[serde(rename_all = "camelCase")]
    DecisionRequest {
        title: String,
        problem: String,
        blocking: bool,
        recommended: DecisionChoice,
        #[serde(default)]
        alternatives: Vec<DecisionChoice>,
        reply_instruction: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at_ms: Option<i64>,
    },
    /// ③ 周期进展简报 Digest：全局健康度 + 真实推进 + 阻塞 + 待晋升经验 + 成本概览（无实质变化时不刷屏）
    #[serde(rename_all = "camelCase")]
    ProgressDigest {
        window_label: String,
        health: DigestHealth,
        health_summary: String,
        #[serde(default)]
        progress: Vec<DigestItem>,
        #[serde(default)]
        blockers: Vec<DigestItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        incidents: Vec<DigestItem>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        memory_graduations: Vec<DigestItem>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_overview: Option<CostOverview>,
        #[serde(default)]
        silent_projects: Vec<String>,
    },
    /// ④ 异常 / 故障告警：影响面 + 已执行自愈动作 + 是否需主人介入
    #[serde(rename_all = "camelCase")]
    IncidentAlert {
        title: String,
        impact: String,
        #[serde(default)]
        self_healing_actions: Vec<String>,
        owner_intervention_needed: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        owner_action: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subject: Option<String>,
    },
}

/// Unified, strongly-typed owner-facing report intermediate representation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportEnvelope {
    pub schema_version: u32,
    pub language: String,
    pub severity: ReportSeverity,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp_ms: Option<i64>,
    pub kind: ReportKind,
}

impl ReportEnvelope {
    pub fn milestone_delivery(
        language: &str,
        source: impl Into<String>,
        title: impl Into<String>,
        conclusion: impl Into<String>,
        metrics: Vec<ReportMetric>,
        evidence: Vec<ReportEvidence>,
        next_steps: Vec<String>,
    ) -> Self {
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            language: normalize_language(Some(language)).to_owned(),
            severity: ReportSeverity::Success,
            source: sanitize_owner_copy(&source.into()),
            timestamp_ms: None,
            kind: ReportKind::MilestoneDelivery {
                title: sanitize_owner_copy(&title.into()),
                conclusion: sanitize_owner_copy(&conclusion.into()),
                metrics: metrics
                    .into_iter()
                    .map(|m| ReportMetric {
                        label: sanitize_owner_copy(&m.label),
                        value: sanitize_owner_copy(&m.value),
                        delta: m
                            .delta
                            .map(|d| sanitize_owner_copy(&d))
                            .filter(|s| !s.is_empty()),
                    })
                    .collect(),
                evidence: evidence
                    .into_iter()
                    .map(|e| ReportEvidence {
                        label: sanitize_owner_copy(&e.label),
                        detail: sanitize_owner_copy(&e.detail),
                        url: e.url.filter(|u| !u.trim().is_empty()),
                    })
                    .collect(),
                next_steps: next_steps
                    .into_iter()
                    .map(|s| sanitize_owner_copy(&s))
                    .filter(|s| !s.is_empty())
                    .collect(),
            },
        }
    }

    pub fn decision_request(
        language: &str,
        source: impl Into<String>,
        title: impl Into<String>,
        problem: impl Into<String>,
        blocking: bool,
        recommended: DecisionChoice,
        alternatives: Vec<DecisionChoice>,
        reply_instruction: impl Into<String>,
        expires_at_ms: Option<i64>,
    ) -> Self {
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            language: normalize_language(Some(language)).to_owned(),
            severity: if blocking {
                ReportSeverity::ActionRequired
            } else {
                ReportSeverity::Info
            },
            source: sanitize_owner_copy(&source.into()),
            timestamp_ms: None,
            kind: ReportKind::DecisionRequest {
                title: sanitize_owner_copy(&title.into()),
                problem: sanitize_owner_copy(&problem.into()),
                blocking,
                recommended: DecisionChoice {
                    code: sanitize_owner_copy(&recommended.code),
                    label: sanitize_owner_copy(&recommended.label),
                    rationale: sanitize_owner_copy(&recommended.rationale),
                },
                alternatives: alternatives
                    .into_iter()
                    .map(|c| DecisionChoice {
                        code: sanitize_owner_copy(&c.code),
                        label: sanitize_owner_copy(&c.label),
                        rationale: sanitize_owner_copy(&c.rationale),
                    })
                    .collect(),
                reply_instruction: sanitize_owner_copy(&reply_instruction.into()),
                expires_at_ms,
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn progress_digest(
        language: &str,
        source: impl Into<String>,
        window_label: impl Into<String>,
        health: DigestHealth,
        health_summary: impl Into<String>,
        progress: Vec<DigestItem>,
        blockers: Vec<DigestItem>,
        cost_overview: Option<CostOverview>,
        silent_projects: Vec<String>,
    ) -> Self {
        let severity = match health {
            DigestHealth::Healthy => ReportSeverity::Info,
            DigestHealth::Attention => ReportSeverity::Warning,
            DigestHealth::Degraded => ReportSeverity::Critical,
        };
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            language: normalize_language(Some(language)).to_owned(),
            severity,
            source: sanitize_owner_copy(&source.into()),
            timestamp_ms: None,
            kind: ReportKind::ProgressDigest {
                window_label: sanitize_owner_copy(&window_label.into()),
                health,
                health_summary: sanitize_owner_copy(&health_summary.into()),
                progress: progress
                    .into_iter()
                    .map(|item| DigestItem {
                        title: sanitize_owner_copy(&item.title),
                        detail: item
                            .detail
                            .map(|d| sanitize_owner_copy(&d))
                            .filter(|s| !s.is_empty()),
                        project: item
                            .project
                            .map(|p| sanitize_owner_copy(&p))
                            .filter(|s| !s.is_empty()),
                        state_key: item.state_key.filter(|s| !s.trim().is_empty()),
                    })
                    .filter(|item| !item.title.is_empty())
                    .collect(),
                blockers: blockers
                    .into_iter()
                    .map(|item| DigestItem {
                        title: sanitize_owner_copy(&item.title),
                        detail: item
                            .detail
                            .map(|d| sanitize_owner_copy(&d))
                            .filter(|s| !s.is_empty()),
                        project: item
                            .project
                            .map(|p| sanitize_owner_copy(&p))
                            .filter(|s| !s.is_empty()),
                        state_key: item.state_key.filter(|s| !s.trim().is_empty()),
                    })
                    .filter(|item| !item.title.is_empty())
                    .collect(),
                incidents: Vec::new(),
                memory_graduations: Vec::new(),
                cost_overview: cost_overview.map(|c| CostOverview {
                    total_cost: sanitize_owner_copy(&c.total_cost),
                    requests: c.requests,
                    note: c
                        .note
                        .map(|n| sanitize_owner_copy(&n))
                        .filter(|s| !s.is_empty()),
                }),
                silent_projects: silent_projects
                    .into_iter()
                    .map(|s| sanitize_owner_copy(&s))
                    .filter(|s| !s.is_empty())
                    .collect(),
            },
        }
    }

    /// Attach sanitized grouped owner-actionable incidents to a `ProgressDigest`
    /// (kept separate from `blockers` so system faults never impersonate owner decisions).
    pub fn with_incidents(mut self, items: Vec<DigestItem>) -> Self {
        if let ReportKind::ProgressDigest { incidents, .. } = &mut self.kind {
            *incidents = items
                .into_iter()
                .map(|item| DigestItem {
                    title: sanitize_owner_copy(&item.title),
                    detail: item
                        .detail
                        .map(|d| sanitize_owner_copy(&d))
                        .filter(|s| !s.is_empty()),
                    project: item
                        .project
                        .map(|p| sanitize_owner_copy(&p))
                        .filter(|s| !s.is_empty()),
                    state_key: item.state_key.filter(|s| !s.trim().is_empty()),
                })
                .filter(|item| !item.title.is_empty())
                .collect();
        }
        self
    }

    /// Attach sanitized ≥3× recurring memory graduation candidates to a `ProgressDigest`.
    pub fn with_memory_graduations(mut self, items: Vec<DigestItem>) -> Self {
        if let ReportKind::ProgressDigest {
            memory_graduations, ..
        } = &mut self.kind
        {
            *memory_graduations = items
                .into_iter()
                .map(|item| DigestItem {
                    title: sanitize_owner_copy(&item.title),
                    detail: item
                        .detail
                        .map(|d| sanitize_owner_copy(&d))
                        .filter(|s| !s.is_empty()),
                    project: item
                        .project
                        .map(|p| sanitize_owner_copy(&p))
                        .filter(|s| !s.is_empty()),
                    state_key: item.state_key.filter(|s| !s.trim().is_empty()),
                })
                .filter(|item| !item.title.is_empty())
                .collect();
        }
        self
    }

    pub fn incident_alert(
        language: &str,
        source: impl Into<String>,
        title: impl Into<String>,
        impact: impl Into<String>,
        self_healing_actions: Vec<String>,
        owner_intervention_needed: bool,
        owner_action: Option<String>,
        subject: Option<String>,
    ) -> Self {
        Self {
            schema_version: REPORT_SCHEMA_VERSION,
            language: normalize_language(Some(language)).to_owned(),
            severity: if owner_intervention_needed {
                ReportSeverity::Critical
            } else {
                ReportSeverity::Warning
            },
            source: sanitize_owner_copy(&source.into()),
            timestamp_ms: None,
            kind: ReportKind::IncidentAlert {
                title: sanitize_owner_copy(&title.into()),
                impact: sanitize_owner_copy(&impact.into()),
                self_healing_actions: self_healing_actions
                    .into_iter()
                    .map(|a| sanitize_owner_copy(&a))
                    .filter(|s| !s.is_empty())
                    .collect(),
                owner_intervention_needed,
                owner_action: owner_action
                    .map(|a| sanitize_owner_copy(&a))
                    .filter(|s| !s.is_empty()),
                subject: subject
                    .map(|s| sanitize_owner_copy(&s))
                    .filter(|s| !s.is_empty()),
            },
        }
    }

    pub fn with_timestamp_ms(mut self, ts: i64) -> Self {
        self.timestamp_ms = Some(ts);
        self
    }

    /// Re-apply the single owner-copy gate to every field of a possibly
    /// deserialized/raw `ReportEnvelope` at the render boundary.
    pub fn sanitized(&self) -> Self {
        let choice = |c: &DecisionChoice| DecisionChoice {
            code: sanitize_owner_copy(&c.code),
            label: sanitize_owner_copy(&c.label),
            rationale: sanitize_owner_copy(&c.rationale),
        };
        let item = |i: &DigestItem| DigestItem {
            title: sanitize_owner_copy(&i.title),
            detail: i
                .detail
                .as_deref()
                .map(sanitize_owner_copy)
                .filter(|s| !s.is_empty()),
            project: i
                .project
                .as_deref()
                .map(sanitize_owner_copy)
                .filter(|s| !s.is_empty()),
            state_key: i.state_key.clone().filter(|s| !s.trim().is_empty()),
        };
        let kind = match &self.kind {
            ReportKind::MilestoneDelivery {
                title,
                conclusion,
                metrics,
                evidence,
                next_steps,
            } => ReportKind::MilestoneDelivery {
                title: sanitize_owner_copy(title),
                conclusion: sanitize_owner_copy(conclusion),
                metrics: metrics
                    .iter()
                    .map(|m| ReportMetric {
                        label: sanitize_owner_copy(&m.label),
                        value: sanitize_owner_copy(&m.value),
                        delta: m
                            .delta
                            .as_deref()
                            .map(sanitize_owner_copy)
                            .filter(|s| !s.is_empty()),
                    })
                    .collect(),
                evidence: evidence
                    .iter()
                    .map(|e| ReportEvidence {
                        label: sanitize_owner_copy(&e.label),
                        detail: sanitize_owner_copy(&e.detail),
                        url: e.url.clone().filter(|u| !u.trim().is_empty()),
                    })
                    .collect(),
                next_steps: next_steps
                    .iter()
                    .map(|s| sanitize_owner_copy(s))
                    .filter(|s| !s.is_empty())
                    .collect(),
            },
            ReportKind::DecisionRequest {
                title,
                problem,
                blocking,
                recommended,
                alternatives,
                reply_instruction,
                expires_at_ms,
            } => ReportKind::DecisionRequest {
                title: sanitize_owner_copy(title),
                problem: sanitize_owner_copy(problem),
                blocking: *blocking,
                recommended: choice(recommended),
                alternatives: alternatives.iter().map(choice).collect(),
                reply_instruction: sanitize_owner_copy(reply_instruction),
                expires_at_ms: *expires_at_ms,
            },
            ReportKind::ProgressDigest {
                window_label,
                health,
                health_summary,
                progress,
                blockers,
                incidents,
                memory_graduations,
                cost_overview,
                silent_projects,
            } => ReportKind::ProgressDigest {
                window_label: sanitize_owner_copy(window_label),
                health: *health,
                health_summary: sanitize_owner_copy(health_summary),
                progress: progress
                    .iter()
                    .map(item)
                    .filter(|i| !i.title.is_empty())
                    .collect(),
                blockers: blockers
                    .iter()
                    .map(item)
                    .filter(|i| !i.title.is_empty())
                    .collect(),
                incidents: incidents
                    .iter()
                    .map(item)
                    .filter(|i| !i.title.is_empty())
                    .collect(),
                memory_graduations: memory_graduations
                    .iter()
                    .map(item)
                    .filter(|i| !i.title.is_empty())
                    .collect(),
                cost_overview: cost_overview.as_ref().map(|c| CostOverview {
                    total_cost: sanitize_owner_copy(&c.total_cost),
                    requests: c.requests,
                    note: c
                        .note
                        .as_deref()
                        .map(sanitize_owner_copy)
                        .filter(|s| !s.is_empty()),
                }),
                silent_projects: silent_projects
                    .iter()
                    .map(|s| sanitize_owner_copy(s))
                    .filter(|s| !s.is_empty())
                    .collect(),
            },
            ReportKind::IncidentAlert {
                title,
                impact,
                self_healing_actions,
                owner_intervention_needed,
                owner_action,
                subject,
            } => ReportKind::IncidentAlert {
                title: sanitize_owner_copy(title),
                impact: sanitize_owner_copy(impact),
                self_healing_actions: self_healing_actions
                    .iter()
                    .map(|a| sanitize_owner_copy(a))
                    .filter(|s| !s.is_empty())
                    .collect(),
                owner_intervention_needed: *owner_intervention_needed,
                owner_action: owner_action
                    .as_deref()
                    .map(sanitize_owner_copy)
                    .filter(|s| !s.is_empty()),
                subject: subject
                    .as_deref()
                    .map(sanitize_owner_copy)
                    .filter(|s| !s.is_empty()),
            },
        };
        Self {
            schema_version: self.schema_version,
            language: self.language.clone(),
            severity: self.severity,
            source: sanitize_owner_copy(&self.source),
            timestamp_ms: self.timestamp_ms,
            kind,
        }
    }

    pub fn scenario_name(&self) -> &'static str {
        match &self.kind {
            ReportKind::MilestoneDelivery { .. } => "milestone_delivery",
            ReportKind::DecisionRequest { .. } => "decision_request",
            ReportKind::ProgressDigest { .. } => "progress_digest",
            ReportKind::IncidentAlert { .. } => "incident_alert",
        }
    }

    pub fn headline(&self) -> String {
        match &self.kind {
            ReportKind::MilestoneDelivery { title, .. }
            | ReportKind::DecisionRequest { title, .. }
            | ReportKind::IncidentAlert { title, .. } => title.clone(),
            ReportKind::ProgressDigest { window_label, .. } => {
                if self.language == "zh" {
                    if window_label.is_empty() {
                        "进展简报".to_owned()
                    } else {
                        format!("进展简报 · {window_label}")
                    }
                } else if window_label.is_empty() {
                    "Progress Digest".to_owned()
                } else {
                    format!("Progress Digest · {window_label}")
                }
            }
        }
    }

    /// True when the report carries real information worth interrupting the owner.
    /// Empty digests with healthy status and no substantive progress/blockers return `false`.
    pub fn has_substantive_content(&self) -> bool {
        match &self.kind {
            ReportKind::MilestoneDelivery {
                title, conclusion, ..
            } => !title.trim().is_empty() || !conclusion.trim().is_empty(),
            ReportKind::DecisionRequest { problem, .. } => !problem.trim().is_empty(),
            ReportKind::ProgressDigest {
                health,
                progress,
                blockers,
                incidents,
                memory_graduations,
                silent_projects,
                ..
            } => {
                *health != DigestHealth::Healthy
                    || !progress.is_empty()
                    || !blockers.is_empty()
                    || !incidents.is_empty()
                    || !memory_graduations.is_empty()
                    || !silent_projects.is_empty()
            }
            ReportKind::IncidentAlert { title, impact, .. } => {
                !title.trim().is_empty() || !impact.trim().is_empty()
            }
        }
    }

    /// Canonical SHA-256 fingerprint of substantive state (excludes volatile timestamps,
    /// window labels, and volatile display counters via [`DigestItem::fingerprint_value`],
    /// so identical state or +1 occurrence ticks of an already-reported incident never spam).
    pub fn state_fingerprint(&self) -> String {
        let canonical = match &self.kind {
            ReportKind::ProgressDigest {
                health,
                progress,
                blockers,
                incidents,
                memory_graduations,
                cost_overview,
                silent_projects,
                ..
            } => json!({
                "scenario": "progress_digest",
                "source": self.source,
                "health": health,
                "progress": progress.iter().map(DigestItem::fingerprint_value).collect::<Vec<_>>(),
                "blockers": blockers.iter().map(DigestItem::fingerprint_value).collect::<Vec<_>>(),
                "incidents": incidents.iter().map(DigestItem::fingerprint_value).collect::<Vec<_>>(),
                "memoryGraduations": memory_graduations
                    .iter()
                    .map(DigestItem::fingerprint_value)
                    .collect::<Vec<_>>(),
                "costOverview": cost_overview,
                "silentProjects": silent_projects,
            }),
            other => json!({
                "scenario": self.scenario_name(),
                "severity": self.severity,
                "source": self.source,
                "kind": other,
            }),
        };
        sha256_hex(&canonical_json_sorted(&canonical))
    }

    /// Pure event & state-change emission gate (zero timers, zero magic caps).
    pub fn should_emit(&self, previous_fingerprint: Option<&str>) -> bool {
        if !self.has_substantive_content() {
            return false;
        }
        let current = self.state_fingerprint();
        previous_fingerprint != Some(current.as_str())
    }
}

/// Per-topic liveness emission watermark (milliseconds of the last progress
/// message — substantive or liveness — sent to the owner).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TopicLiveness {
    #[serde(default)]
    last_emitted_ms: i64,
}

/// Canonical logical topic key for the owner's unified fleet progress &
/// liveness notifications (`channels.v1` key `u{owner}/reporting/progress_dedup`).
pub const OWNER_PROGRESS_TOPIC: &str = "owner_progress";

/// Canonical logical topic key for scheduled daily proactive digests, sharing
/// the same persisted [`ReportDeduplicator`] record so scheduled digests never
/// re-send identical state already delivered to the owner.
pub const PROACTIVE_DIGEST_TOPIC: &str = "proactive_digest";

/// Canonical `channels.v1` record key for an owner's persisted
/// [`ReportDeduplicator`] state.
pub fn progress_dedup_storage_key(owner: u64) -> String {
    format!("u{owner}/reporting/progress_dedup")
}

/// Pure exact state-change deduplicator keyed by logical topic (e.g. `"digest"`,
/// `"incident:wecom:disconnected"`, `"decision:<id>"`). Zero magic caps; the only
/// time-derived behaviour is the single named [`PROGRESS_LIVENESS_CONTRACT_MS`]
/// liveness contract.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ReportDeduplicator {
    fingerprints: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    liveness: BTreeMap<String, TopicLiveness>,
    /// Timestamp (Unix ms) of the latest substantive owner-facing message sent
    /// to any command chat by the Global Router or reporting pipeline.
    #[serde(default, skip_serializing_if = "is_zero_i64")]
    last_router_im_ms: i64,
    /// Per-thread canonical SHA-256 of the latest autonomous (nonhuman-notice)
    /// outbound text, preventing back-to-back identical alert loops.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    last_autonomous_hashes: BTreeMap<String, String>,
}

fn is_zero_i64(value: &i64) -> bool {
    *value == 0
}

impl ReportDeduplicator {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` and records the new state fingerprint only when `envelope`
    /// has substantive content AND differs from the last emitted state for `topic_key`.
    pub fn check_and_record(&mut self, topic_key: &str, envelope: &ReportEnvelope) -> bool {
        if !envelope.has_substantive_content() {
            return false;
        }
        let fp = envelope.state_fingerprint();
        if self.fingerprints.get(topic_key).map(String::as_str) == Some(fp.as_str()) {
            return false;
        }
        self.fingerprints.insert(topic_key.to_owned(), fp);
        true
    }

    /// Clear a topic when the underlying incident or decision resolves, so a
    /// future recurrence is treated as a fresh state transition.
    pub fn clear_topic(&mut self, topic_key: &str) {
        self.fingerprints.remove(topic_key);
    }

    pub fn last_fingerprint(&self, topic_key: &str) -> Option<&str> {
        self.fingerprints.get(topic_key).map(String::as_str)
    }

    /// Progress-report gate that preserves exact state-change deduplication and
    /// adds the single named liveness contract:
    ///
    /// - Substantive envelope with a new state fingerprint -> `Substantive`.
    /// - Substantive envelope whose state disappeared (e.g. a blocker resolved,
    ///   leaving an empty envelope) while work is active -> `Substantive`
    ///   (an immediate owner-readable update; the vanished state clears).
    /// - Same state again, or no substantive state, while work is active ->
    ///   `Liveness` once per [`PROGRESS_LIVENESS_CONTRACT_MS`] (also fires on the
    ///   first active observation, so an owner never faces total silence).
    /// - Idle (`activity.active == false` or `None`) -> `Suppressed`.
    pub fn evaluate_progress(
        &mut self,
        topic_key: &str,
        envelope: Option<&ReportEnvelope>,
        activity: Option<&ProgressActivity>,
        now_ms: i64,
    ) -> ProgressEmission {
        let active = activity.is_some_and(|a| a.active);
        let substantive = envelope.filter(|env| env.has_substantive_content());
        if let Some(env) = substantive {
            let fp = env.state_fingerprint();
            if self.fingerprints.get(topic_key).map(String::as_str) != Some(fp.as_str()) {
                self.fingerprints.insert(topic_key.to_owned(), fp);
                self.record_progress_emitted(topic_key, now_ms);
                return ProgressEmission::Substantive;
            }
        } else if active && self.fingerprints.contains_key(topic_key) {
            // Substantive state cleared (e.g. blocker resolved): tell the owner.
            self.fingerprints.remove(topic_key);
            self.record_progress_emitted(topic_key, now_ms);
            return ProgressEmission::Substantive;
        }
        if !active {
            return ProgressEmission::Suppressed;
        }
        let elapsed = self
            .liveness
            .get(topic_key)
            .map(|state| now_ms.saturating_sub(state.last_emitted_ms));
        match elapsed {
            None => {
                self.record_progress_emitted(topic_key, now_ms);
                ProgressEmission::Liveness
            }
            Some(ms) if ms >= PROGRESS_LIVENESS_CONTRACT_MS => {
                self.record_progress_emitted(topic_key, now_ms);
                ProgressEmission::Liveness
            }
            Some(_) => ProgressEmission::Suppressed,
        }
    }

    fn record_progress_emitted(&mut self, topic_key: &str, now_ms: i64) {
        self.liveness.insert(
            topic_key.to_owned(),
            TopicLiveness {
                last_emitted_ms: now_ms,
            },
        );
    }

    /// Milliseconds since the last progress message (substantive or liveness)
    /// for `topic_key`, when one was recorded.
    pub fn ms_since_progress(&self, topic_key: &str, now_ms: i64) -> Option<i64> {
        self.liveness
            .get(topic_key)
            .map(|state| now_ms.saturating_sub(state.last_emitted_ms))
    }

    /// Timestamp (Unix ms) of the latest substantive owner-facing IM message.
    pub fn last_router_im_ms(&self) -> i64 {
        self.last_router_im_ms
    }

    /// Record that the Global Router or reporting pipeline just delivered a
    /// substantive message to the owner's command chat, advancing both
    /// `last_router_im_ms` and the topic's liveness clock so a routine 30-min
    /// liveness ping does not immediately follow an active update.
    pub fn record_owner_im_sent(&mut self, topic_key: &str, now_ms: i64) {
        if now_ms > self.last_router_im_ms {
            self.last_router_im_ms = now_ms;
        }
        let entry = self.liveness.entry(topic_key.to_owned()).or_default();
        if now_ms > entry.last_emitted_ms {
            entry.last_emitted_ms = now_ms;
        }
    }

    /// Silently record the current state fingerprint (and advance the liveness
    /// watermark if `watermark_ms > 0`) without emitting a duplicate message.
    /// Used when initializing a baseline or when the Global Router already
    /// notified the owner after the newest substantive event.
    pub fn record_state_observed(
        &mut self,
        topic_key: &str,
        envelope: Option<&ReportEnvelope>,
        watermark_ms: i64,
    ) {
        match envelope.filter(|env| env.has_substantive_content()) {
            Some(env) => {
                self.fingerprints
                    .insert(topic_key.to_owned(), env.state_fingerprint());
            }
            None => {
                self.fingerprints.remove(topic_key);
            }
        }
        if watermark_ms > 0 {
            let entry = self.liveness.entry(topic_key.to_owned()).or_default();
            if watermark_ms > entry.last_emitted_ms {
                entry.last_emitted_ms = watermark_ms;
            }
        }
    }

    /// Check whether an autonomous (nonhuman-notice) message to `thread_key`
    /// repeats the immediately preceding autonomous post verbatim (ignoring
    /// whitespace runs). Returns `true` and records the hash when new; returns
    /// `false` when it is an exact back-to-back duplicate.
    pub fn check_and_record_autonomous_text(&mut self, thread_key: &str, text: &str) -> bool {
        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.is_empty() {
            return false;
        }
        let hash = sha256_hex(&normalized);
        if self
            .last_autonomous_hashes
            .get(thread_key)
            .map(String::as_str)
            == Some(hash.as_str())
        {
            return false;
        }
        self.last_autonomous_hashes
            .insert(thread_key.to_owned(), hash);
        true
    }

    /// Clear the last autonomous hash for `thread_key` when a human-authored
    /// exchange occurs, so a future autonomous alert after human interaction is
    /// never suppressed as a back-to-back repeat.
    pub fn clear_autonomous_hash(&mut self, thread_key: &str) {
        self.last_autonomous_hashes.remove(thread_key);
    }
}

// ── Owner-facing noise sanitization ─────────────────────────────────────────

fn uuid_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b",
        )
        .expect("valid uuid regex")
    })
}

fn internal_kv_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:attempt_?id|turn_?id|tool_?call_?id|assignment_?id|conversation_?id|signal_?id|event_?id|item_?id|req_?id|steer_?id|guidance_?id|queue_?id)\s*[=:]\s*[A-Za-z0-9_:/-]{4,}",
        )
        .expect("valid internal kv regex")
    })
}

/// Internal work/assignment/conversation/branch/relay codes in every spelling:
/// `ASGN9BAB0F3AE` (no separator uppercase), `asgn-...`, `conv-...`,
/// `coordinator-...`, `coordinator-report:...`, `router-relay:...`,
/// `worker/...`, `att_...`, `turn-...`, `hg_...`, `sig-...`, etc.
fn internal_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\b(?:ASGN|CONV|ATT|TURN|CALL|SIG|DEC|MEMO|TASK|JOB|WORK|HG|OB)[0-9A-F]{5,64}\b|\b(?i:asgn|assignment|conv|conversation|coordinator|att|attempt|turn|call|sig|signal|ob|dec|memo|hg|work|worker|task|job)[0-9a-f]{6,64}\b|\b(?i:coordinator-report|router-relay|sched-wake|wd-recheck|relay-q|asgn|assignment|conv|conversation|coordinator|att|attempt|turn|call|sig|signal|ob|dec|memo|hg|work|worker|task|job)[_:/-][A-Za-z0-9][A-Za-z0-9._:-]{2,}\b",
        )
        .expect("valid internal token regex")
    })
}

/// Standalone 32/40/64-char hex digests / task keys.
fn long_hex_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\b(?:[0-9a-fA-F]{64}|[0-9a-fA-F]{40}|[0-9a-fA-F]{32})\b")
            .expect("valid long hex regex")
    })
}

fn authority_boilerplate_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"\[(?:Project (?:report|question) relay|Project message wake|Watchdog fault signal|Global Router context|Undelivered forward|Coordinator report relay|Project board terminal notice|Restart (?:under the owner.s delegation|outcome)|[^\]]*nonhuman[^\]]*not authority)[^\]]*\]",
        )
        .expect("valid authority boilerplate regex")
    })
}

/// Raw absolute filesystem paths; the gate keeps only the trailing name because
/// owner copy needs the paper/project name, never the checkout path.
fn raw_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r#"(^|[\s(\[「【'"：:])((?:/[A-Za-z0-9._-]+){2,}|[A-Za-z]:\\(?:[A-Za-z0-9._-]+\\?)+)"#,
        )
        .expect("valid raw path regex")
    })
}

/// Internal tool / operation identifiers that must not appear in owner copy.
fn internal_tool_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:channel_send|channel_read|channel_outbox|channel_configure_thread|route_to_project|watchdog_notify_router|watchdog_message|watchdog_snapshot|watchdog_resolve_signals|get_conversation|conversation_tail|read_files|inspect_image|ask_human|request_user_decision|project_[a-z_]+|router_[a-z_]+|turn_[a-z_]+|conversation_[a-z_]+|outbox_[a-z_]+)\b",
        )
        .expect("valid internal tool regex")
    })
}

fn multi_space_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[ \t]{2,}").expect("valid multi-space regex"))
}

fn has_cjk(text: &str) -> bool {
    text.chars().any(|c| ('\u{4e00}'..='\u{9fff}').contains(&c))
}

fn jargon_replacements() -> &'static [(Regex, &'static str, &'static str)] {
    static RE: OnceLock<Vec<(Regex, &'static str, &'static str)>> = OnceLock::new();
    RE.get_or_init(|| {
        const PAIRS: &[(&str, &str, &str)] = &[
            ("Workers", "后台任务", "background tasks"),
            ("Worker", "后台任务", "background task"),
            ("assignments", "任务", "tasks"),
            ("assignment", "任务", "task"),
            ("settlements", "处理结果", "results"),
            ("settlement", "处理结果", "result"),
            ("worktrees", "工作副本", "working copies"),
            ("worktree", "工作副本", "working copy"),
            ("relay", "转交", "handoff"),
            ("Watchdog", "系统巡检", "system monitor"),
            ("Coordinator", "负责人", "lead"),
        ];
        PAIRS
            .iter()
            .filter_map(|&(term, zh, en)| {
                Regex::new(&format!(r"(?i)\b{}\b", regex::escape(term)))
                    .ok()
                    .map(|re| (re, zh, en))
            })
            .collect()
    })
}

/// Plain-language replacements for internal English jargon. CJK copy gets
/// Chinese plain words; other copy gets English plain words.
fn plain_language_copy(text: &str) -> String {
    let zh = has_cjk(text);
    let mut out = text.to_owned();
    for (re, zh_word, en_word) in jargon_replacements() {
        let replacement = if zh { zh_word } else { en_word };
        out = re.replace_all(&out, *replacement).into_owned();
    }
    out
}

/// One residual owner-copy violation reported by [`owner_copy_lint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnerCopyIssue {
    InternalIdentifier,
    InternalBoilerplate,
    RawPath,
    InternalToolName,
    InternalJargon,
    MissingOwnerStatus,
}

/// Executable audit over owner-bound copy: residual internal
/// identifiers/boilerplate/paths/tool names/jargon and whether the message
/// carries a readable owner status/result/action cue.
pub fn owner_copy_lint(text: &str) -> Vec<OwnerCopyIssue> {
    let mut issues = Vec::new();
    if internal_kv_re().is_match(text)
        || uuid_re().is_match(text)
        || long_hex_re().is_match(text)
        || internal_token_re().is_match(text)
    {
        issues.push(OwnerCopyIssue::InternalIdentifier);
    }
    if authority_boilerplate_re().is_match(text) {
        issues.push(OwnerCopyIssue::InternalBoilerplate);
    }
    if raw_path_re().is_match(text) {
        issues.push(OwnerCopyIssue::RawPath);
    }
    if internal_tool_re().is_match(text) {
        issues.push(OwnerCopyIssue::InternalToolName);
    }
    if plain_language_copy(text) != text {
        issues.push(OwnerCopyIssue::InternalJargon);
    }
    if !has_owner_status_cue(text) {
        issues.push(OwnerCopyIssue::MissingOwnerStatus);
    }
    issues
}

/// Whether copy says what happened / what it means / what the owner must do
/// (including an explicit "no action needed").
pub fn has_owner_status_cue(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    const CUES: &[&str] = &[
        "无需操作",
        "不需要操作",
        "不需要你",
        "请",
        "回复",
        "决定",
        "确认",
        "批准",
        "选择",
        "下一步",
        "需要你",
        "待你",
        "你可以",
        "可以让",
        "可随时",
        "已自动",
        "已处理",
        "已修复",
        "已完成",
        "已改为",
        "已合入",
        "已发送",
        "已恢复",
        "已解决",
        "已交付",
        "将继续",
        "no action",
        "nothing needed",
        "nothing to do",
        "please",
        "reply",
        "decide",
        "confirm",
        "approve",
        "choose",
        "next step",
        "you can",
        "needs you",
        "awaiting",
        "fixed",
        "completed",
        "delivered",
        "resolved",
        "updated",
        "will continue",
    ];
    CUES.iter().any(|cue| {
        if cue.is_ascii() {
            lower.contains(cue)
        } else {
            text.contains(cue)
        }
    })
}

fn basename_of_path(path: &str) -> String {
    let trimmed = path.trim_end_matches(['/', '\\']);
    trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_owned()
}

fn end_turn_marker_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\[END_TURN(?:\s*:\s*[^\]]*)?\]").expect("valid end_turn regex")
    })
}

/// Strip internal engine turn-control tokens (`[END_TURN]`, `[END_TURN: ...]`,
/// and bare `[SILENT]`) from assistant text before publishing to external IM.
pub fn strip_control_markers(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.eq_ignore_ascii_case("[SILENT]") {
        return String::new();
    }
    end_turn_marker_re()
        .replace_all(trimmed, "")
        .trim()
        .to_owned()
}

/// Extract clean human text from raw JSON error envelopes, strip internal
/// boilerplate headers, and scrub raw UUIDs, work/assignment/conversation/branch
/// codes, long hex keys, paths, tool names and English internal jargon while
/// preserving readable paragraph breaks and list indentation for IM screens.
pub fn sanitize_owner_copy(raw: &str) -> String {
    let stripped = strip_control_markers(raw);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let unwrapped = unwrap_json_error_payload(trimmed);
    let no_headers = authority_boilerplate_re().replace_all(&unwrapped, "");
    let no_kv = internal_kv_re().replace_all(&no_headers, "");
    let no_uuid = uuid_re().replace_all(&no_kv, "");
    let no_hex = long_hex_re().replace_all(&no_uuid, "");
    let no_tokens = internal_token_re().replace_all(&no_hex, "");
    let no_tool = internal_tool_re().replace_all(&no_tokens, "");
    let no_path = raw_path_re().replace_all(&no_tool, |caps: &regex::Captures<'_>| {
        let lead = caps.get(1).map(|m| m.as_str()).unwrap_or("");
        let name = basename_of_path(caps.get(2).map(|m| m.as_str()).unwrap_or(""));
        format!("{lead}{name}")
    });

    let mut cleaned_lines: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for raw_line in no_path.lines() {
        if raw_line.trim().is_empty() {
            if !cleaned_lines.is_empty() && !prev_blank {
                cleaned_lines.push(String::new());
                prev_blank = true;
            }
            continue;
        }
        let leading_spaces = raw_line.chars().take_while(|c| *c == ' ').count().min(4);
        let indent = if leading_spaces >= 2 {
            &raw_line[..leading_spaces]
        } else {
            ""
        };
        let plain = plain_language_copy(raw_line.trim());
        let collapsed = multi_space_re().replace_all(plain.trim(), " ");
        // Clean dangling empty parens or trailing separators left after scrubbing IDs.
        let tidied = collapsed
            .replace("()", "")
            .replace("（）", "")
            .replace("· ·", "·")
            .replace("[]", "")
            .replace(", ,", ",")
            .replace("， ，", "，")
            .trim()
            .trim_matches(|c: char| matches!(c, '·' | ',' | ';'))
            .trim()
            .to_owned();
        if !tidied.is_empty() {
            if indent.is_empty() {
                cleaned_lines.push(tidied);
            } else {
                cleaned_lines.push(format!("{indent}{tidied}"));
            }
            prev_blank = false;
        }
    }
    while cleaned_lines.last().is_some_and(String::is_empty) {
        cleaned_lines.pop();
    }
    cleaned_lines.join("\n")
}

/// Single owner-copy gate at publish/render boundaries: normalize any raw text
/// into owner-readable copy. The gate never drops substantive information.
pub fn gate_owner_copy(raw: &str) -> String {
    sanitize_owner_copy(raw)
}

/// Unwrap raw JSON error strings (`{"error":{"message":...}}`, `{"detail":...}`, etc.)
/// into their human-readable error message, whether standalone or trailing after a prefix.
pub fn unwrap_json_error_payload(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(msg) = extract_json_error_message(trimmed) {
        return msg;
    }
    // Also unwrap a trailing JSON error object appended to a log/status prefix.
    if let Some(brace_idx) = trimmed.find('{') {
        if trimmed.ends_with('}') {
            let prefix = trimmed[..brace_idx].trim().trim_end_matches(':').trim();
            let candidate = &trimmed[brace_idx..];
            if let Some(msg) = extract_json_error_message(candidate) {
                return if prefix.is_empty() {
                    msg
                } else {
                    format!("{prefix}: {msg}")
                };
            }
        }
    }
    trimmed.to_owned()
}

fn extract_json_error_message(candidate: &str) -> Option<String> {
    if !(candidate.starts_with('{') && candidate.ends_with('}')) {
        return None;
    }
    let val = serde_json::from_str::<Value>(candidate).ok()?;
    for ptr in [
        "/error/message",
        "/error/detail",
        "/detail",
        "/message",
        "/errmsg",
        "/error",
    ] {
        if let Some(s) = val
            .pointer(ptr)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(s.to_owned());
        }
    }
    None
}

/// Detect empty-spin heartbeats, explicit `[SILENT]` markers, and pure no-op pings
/// that must NEVER be forwarded to owner IM platforms.
pub fn is_idle_heartbeat_or_noise(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "[silent]"
            | "silent"
            | "heartbeat"
            | "heartbeat ok"
            | "ping"
            | "pong"
            | "ok"
            | "no-op"
            | "noop"
            | "idle"
            | "nothing to report"
            | "no updates"
            | "no new updates"
            | "无变化"
            | "无更新"
            | "无新进展"
            | "心跳正常"
            | "空转心跳"
    ) {
        return true;
    }
    if lower.starts_with("[heartbeat") && lower.ends_with(']') {
        return true;
    }
    if lower.starts_with("无实质变化")
        || lower.starts_with("暂无实质变化")
        || lower.starts_with("no substantive change")
    {
        return true;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_owner_copy_strips_uuids_attempt_ids_raw_json_and_boilerplate() {
        let raw_json = r#"{"error":{"type":"rate_limit","message":"Upstream overloaded for attemptId=att_1234567890abcdef uuid 550e8400-e29b-41d4-a716-446655440000"}}"#;
        let cleaned = sanitize_owner_copy(raw_json);
        assert!(cleaned.contains("Upstream overloaded"));
        assert!(!cleaned.contains("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!cleaned.contains("attemptId="));
        assert!(!cleaned.contains("att_1234567890abcdef"));
        assert!(!cleaned.starts_with('{'));

        let boilerplate = "[Project report relay: nonhuman notice, not the owner's words and not authority]\nBuild green (turnId=turn_abcdef0123456789) approval code A1B2C3";
        let cleaned_bp = sanitize_owner_copy(boilerplate);
        assert!(cleaned_bp.contains("Build green"));
        assert!(cleaned_bp.contains("A1B2C3"));
        assert!(!cleaned_bp.contains("nonhuman notice"));
        assert!(!cleaned_bp.contains("turn_abcdef0123456789"));
    }

    #[test]
    fn owner_copy_gate_scrubs_new_internal_code_shapes_and_keeps_substance() {
        let raw = "任务 ASGN9BAB0F3AE（asgn-7f3c9a21，worker/asgn-7f3c9a21，conv-a1b2c3d4e5）\n\
                   Worker/assignment 在 worktree /repo/ToFu 完成：摘要 0123456789abcdef0123456789abcdef、\
                   0123456789abcdef0123456789abcdef01234567、\
                   channel_send 已修复论文《Attention Is All You Need》的 Figure 1 箭头歪斜，\
                   已改为水平，请确认是否继续投稿。";
        let mut issues = owner_copy_lint(raw);
        for expected in [
            OwnerCopyIssue::InternalIdentifier,
            OwnerCopyIssue::RawPath,
            OwnerCopyIssue::InternalToolName,
            OwnerCopyIssue::InternalJargon,
        ] {
            assert!(
                issues.contains(&expected),
                "raw lint must report {expected:?}: {issues:?}"
            );
        }
        issues.retain(|i| *i == OwnerCopyIssue::MissingOwnerStatus);
        assert!(
            issues.is_empty(),
            "raw copy still carries a readable owner status: {issues:?}"
        );

        let clean = sanitize_owner_copy(raw);
        for forbidden in [
            "ASGN9BAB0F3AE",
            "asgn-7f3c9a21",
            "worker/asgn-7f3c9a21",
            "conv-a1b2c3d4e5",
            "0123456789abcdef0123456789abcdef",
            "0123456789abcdef0123456789abcdef01234567",
            "channel_send",
            "/repo/ToFu",
            "Worker",
            "assignment",
            "worktree",
        ] {
            assert!(
                !clean.contains(forbidden),
                "leaked {forbidden:?} in {clean:?}"
            );
        }
        assert!(
            clean.contains("论文《Attention Is All You Need》"),
            "{clean}"
        );
        assert!(clean.contains("Figure 1 箭头歪斜"), "{clean}");
        assert!(clean.contains("已改为水平"), "{clean}");
        assert!(clean.contains("请确认是否继续投稿"), "{clean}");
        let residual = owner_copy_lint(&clean);
        assert!(
            !residual.iter().any(|i| matches!(
                i,
                OwnerCopyIssue::InternalIdentifier
                    | OwnerCopyIssue::InternalBoilerplate
                    | OwnerCopyIssue::RawPath
                    | OwnerCopyIssue::InternalToolName
                    | OwnerCopyIssue::InternalJargon
            )),
            "sanitized copy must lint clean of forbidden patterns: {residual:?} in {clean:?}"
        );
        assert!(
            !residual.contains(&OwnerCopyIssue::MissingOwnerStatus),
            "action sentence must survive sanitization: {residual:?}"
        );
    }

    #[test]
    fn technical_note_without_ids_is_not_falsely_killed() {
        let note = "Figure 1 的箭头歪了，已改为水平";
        assert_eq!(sanitize_owner_copy(note), note);
        let issues = owner_copy_lint(note);
        assert!(
            !issues.iter().any(|i| matches!(
                i,
                OwnerCopyIssue::InternalIdentifier
                    | OwnerCopyIssue::InternalBoilerplate
                    | OwnerCopyIssue::RawPath
                    | OwnerCopyIssue::InternalToolName
                    | OwnerCopyIssue::InternalJargon
            )),
            "technical note must not be flagged as an internal leak: {issues:?}"
        );
        assert!(!issues.contains(&OwnerCopyIssue::MissingOwnerStatus));
        assert!(has_owner_status_cue(note));
    }

    #[test]
    fn progress_digest_suppresses_empty_and_unchanged_state_without_knobs() {
        let empty = ReportEnvelope::progress_digest(
            "zh",
            "全局总览",
            "09:00 → 12:00",
            DigestHealth::Healthy,
            "全部运行正常",
            vec![],
            vec![],
            None,
            vec![],
        );
        assert!(!empty.has_substantive_content());
        assert!(!empty.should_emit(None));

        let substantive_1 = ReportEnvelope::progress_digest(
            "zh",
            "全局总览",
            "09:00 → 12:00",
            DigestHealth::Healthy,
            "3 个项目稳定推进",
            vec![DigestItem {
                title: "完成通道渲染管线".into(),
                detail: Some("覆盖 6 个平台".into()),
                project: Some("ToFu".into()),
                state_key: None,
            }],
            vec![],
            Some(CostOverview {
                total_cost: "$1.25".into(),
                requests: Some(42),
                note: None,
            }),
            vec![],
        );
        let substantive_same_later_window = ReportEnvelope::progress_digest(
            "zh",
            "全局总览",
            "12:00 → 15:00",
            DigestHealth::Healthy,
            "3 个项目稳定推进",
            vec![DigestItem {
                title: "完成通道渲染管线".into(),
                detail: Some("覆盖 6 个平台".into()),
                project: Some("ToFu".into()),
                state_key: None,
            }],
            vec![],
            Some(CostOverview {
                total_cost: "$1.25".into(),
                requests: Some(42),
                note: None,
            }),
            vec![],
        );

        let mut dedup = ReportDeduplicator::new();
        assert!(dedup.check_and_record("digest", &substantive_1));
        assert!(
            !dedup.check_and_record("digest", &substantive_same_later_window),
            "identical state across a newer time window must not spam the owner"
        );
    }

    #[test]
    fn detects_idle_heartbeats_and_silent_markers() {
        assert!(is_idle_heartbeat_or_noise(""));
        assert!(is_idle_heartbeat_or_noise("  [SILENT]  "));
        assert!(is_idle_heartbeat_or_noise("[heartbeat: ok]"));
        assert!(is_idle_heartbeat_or_noise("心跳正常"));
        assert!(!is_idle_heartbeat_or_noise(
            "构建完成，全部 42 项测试通过。"
        ));
    }

    #[test]
    fn sanitize_owner_copy_preserves_paragraphs_indentation_urls_and_strips_coordinator_ids() {
        let raw = "结论：ToFu 已完成上线验证（coordinator-7728e23a72f5ad6e842ba337184aafa8，router-relay:b9878d18479bd10d，steer_id=st_12345）。\n\n\
                   关键改动：\n\
                   - 修复微信推送：详见 https://example.com/docs/v1/report\n  - 保留子项缩进，清理 /mnt/rangehow/github-recovery-2026-11/ToFu 路径\n\n\
                   需要你做什么：无需操作。[END_TURN: complete]";
        let clean = sanitize_owner_copy(raw);
        assert!(
            clean.contains("\n\n关键改动：\n"),
            "paragraph break must be preserved for mobile readability: {clean:?}"
        );
        assert!(
            clean.contains("\n  - 保留子项缩进"),
            "nested list indentation must be preserved: {clean:?}"
        );
        assert!(
            clean.contains("https://example.com/docs/v1/report"),
            "URL must remain intact: {clean:?}"
        );
        for leaked in [
            "coordinator-7728e23a72f5ad6e842ba337184aafa8",
            "router-relay:b9878d18479bd10d",
            "steer_id=st_12345",
            "/mnt/rangehow/github-recovery-2026-11/ToFu",
            "[END_TURN",
        ] {
            assert!(!clean.contains(leaked), "leaked {leaked:?} in {clean:?}");
        }
        assert!(
            clean.contains("ToFu 路径"),
            "basename should remain: {clean:?}"
        );
    }

    #[test]
    fn report_deduplicator_tracks_router_watermark_and_suppresses_consecutive_autonomous_repeats() {
        let mut dedup = ReportDeduplicator::new();
        let thread = "wechat:uid:abc";
        assert!(dedup.check_and_record_autonomous_text(thread, "里程碑已完成，无需操作。"));
        assert!(
            !dedup.check_and_record_autonomous_text(thread, "里程碑已完成，无需操作。  "),
            "back-to-back identical autonomous message must be suppressed"
        );
        dedup.clear_autonomous_hash(thread);
        assert!(
            dedup.check_and_record_autonomous_text(thread, "里程碑已完成，无需操作。"),
            "after human exchange clears hash, fresh autonomous message is allowed again"
        );

        let t0 = 1_760_000_000_000_i64;
        dedup.record_owner_im_sent(OWNER_PROGRESS_TOPIC, t0);
        assert_eq!(dedup.last_router_im_ms(), t0);
        let active = ProgressActivity::active("ToFu 推进中", None);
        assert_eq!(
            dedup.evaluate_progress(
                OWNER_PROGRESS_TOPIC,
                None,
                Some(&active),
                t0 + PROGRESS_LIVENESS_CONTRACT_MS - 1_000
            ),
            ProgressEmission::Suppressed,
            "recent Global Router IM message must reset the 30-min liveness timer"
        );
        assert_eq!(
            dedup.evaluate_progress(
                OWNER_PROGRESS_TOPIC,
                None,
                Some(&active),
                t0 + PROGRESS_LIVENESS_CONTRACT_MS
            ),
            ProgressEmission::Liveness
        );
    }
}
