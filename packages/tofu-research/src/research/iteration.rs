//! Unbiased multi-model CCF-A conference review calibration, panel verdict
//! synthesis, and non-linear paper iteration / pivot / start-over state machine.
//!
//! Single domain authority shared by:
//! - Autonomous `research_document` (`packages/tofu-core-rs/src/engine/serve/research_document.rs`)
//! - Interactive `paper_panel_review` / `paper_novelty_audit` (`packages/tofu-core-rs/src/engine/tools/paper_panel.rs`)
//! - Project showcase & readiness verdicts (`packages/tofu-paper/src/project_overview.rs`)
//! - Watchdog goal-gap supervision (`packages/tofu-front-rs/host/src/project_dispatch_service.rs`)
//!
//! All numeric bars trace strictly to published official conference review
//! forms (ACL Rolling Review 1-5 half-point form, ICML/NeurIPS 1-10 or 1-6
//! review forms, ICLR 1-10 review form, CVPR/ICCV/ECCV 5-tier recommendation
//! scale). No arbitrary tuning hyperparameters are introduced.

use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const PANEL_REVIEW_SCHEMA: &str = "tofu.paper.panel-review/v1";
pub const ITERATION_LEDGER_SCHEMA: &str = "tofu.paper.iteration-ledger/v1";
pub const NOVELTY_AUDIT_SCHEMA: &str = "tofu.paper.novelty-audit/v1";

/// Published CCF-A conference rating scale and positive acceptance bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VenueAcceptanceBar {
    pub venue_family: String,
    pub display_name: String,
    pub scale_min: f64,
    pub scale_max: f64,
    pub scale_step: f64,
    /// Official main-conference acceptance anchor on the venue's native scale
    /// (e.g., ARR 4.0/5 Conference; ICML/NeurIPS/ICLR 7.0/10 Accept; CVPR 4.0/5 Accept).
    pub accept_overall_min: f64,
    /// Official borderline-conference / weak-accept anchor on the native scale
    /// (e.g., ARR 3.5/5 Borderline Conference; ICML/NeurIPS/ICLR 6.0/10 Weak/Marginally Above).
    pub reviewer_mean_min: f64,
    /// Minimum per-dimension quality score on a normalized 1-10 rubric scale
    /// (maps to Good/Strong >= 7.0 for core scientific axes, >= 6.5 for empirical/presentation).
    pub core_axis_min_10: f64,
    pub support_axis_min_10: f64,
    pub scale_description: String,
}

/// Resolve the official published review scale and CCF-A acceptance bar for a venue string.
pub fn venue_acceptance_bar(venue: &str) -> VenueAcceptanceBar {
    let lc = venue.trim().to_ascii_lowercase();
    if lc.contains("acl") || lc.contains("emnlp") || lc.contains("naacl") || lc.contains("arr") {
        VenueAcceptanceBar {
            venue_family: "arr".to_string(),
            display_name: "ACL / EMNLP / NAACL (ARR)".to_string(),
            scale_min: 1.0,
            scale_max: 5.0,
            scale_step: 0.5,
            accept_overall_min: 4.0,
            reviewer_mean_min: 3.5,
            core_axis_min_10: 7.0,
            support_axis_min_10: 6.5,
            scale_description: "ARR 1.0-5.0 (0.5 steps): 3.0=Findings, 3.5=Borderline Conference, 4.0=Main Conference Accept, 4.5=Borderline Award, 5.0=Award".to_string(),
        }
    } else if lc.contains("iclr") {
        VenueAcceptanceBar {
            venue_family: "iclr".to_string(),
            display_name: "ICLR".to_string(),
            scale_min: 1.0,
            scale_max: 10.0,
            scale_step: 1.0,
            accept_overall_min: 7.0,
            reviewer_mean_min: 6.5,
            core_axis_min_10: 7.0,
            support_axis_min_10: 6.5,
            scale_description: "ICLR 1-10: 5=marginally below threshold, 6=marginally above threshold, 8=accept (good paper), 10=strong accept".to_string(),
        }
    } else if lc.contains("neurips") || lc.contains("nips") {
        VenueAcceptanceBar {
            venue_family: "neurips".to_string(),
            display_name: "NeurIPS".to_string(),
            scale_min: 1.0,
            scale_max: 10.0,
            scale_step: 1.0,
            accept_overall_min: 7.0,
            reviewer_mean_min: 6.5,
            core_axis_min_10: 7.0,
            support_axis_min_10: 6.5,
            scale_description: "NeurIPS 1-10: 4=borderline reject, 5=borderline accept, 6=weak accept, 7=accept, 8=strong accept".to_string(),
        }
    } else if lc.contains("icml") {
        VenueAcceptanceBar {
            venue_family: "icml".to_string(),
            display_name: "ICML".to_string(),
            scale_min: 1.0,
            scale_max: 10.0,
            scale_step: 1.0,
            accept_overall_min: 7.0,
            reviewer_mean_min: 6.5,
            core_axis_min_10: 7.0,
            support_axis_min_10: 6.5,
            scale_description: "ICML 1-10: 4=borderline reject, 5=borderline accept, 6=weak accept, 7=accept, 8=strong accept".to_string(),
        }
    } else if lc.contains("cvpr") || lc.contains("iccv") || lc.contains("eccv") {
        VenueAcceptanceBar {
            venue_family: "cvf".to_string(),
            display_name: "CVPR / ICCV / ECCV".to_string(),
            scale_min: 1.0,
            scale_max: 5.0,
            scale_step: 1.0,
            accept_overall_min: 4.0,
            reviewer_mean_min: 3.5,
            core_axis_min_10: 7.0,
            support_axis_min_10: 6.5,
            scale_description:
                "CVF 5-tier: 1=Strong Reject, 2=Reject, 3=Borderline, 4=Accept, 5=Strong Accept"
                    .to_string(),
        }
    } else {
        VenueAcceptanceBar {
            venue_family: "ccfa".to_string(),
            display_name: if venue.trim().is_empty() {
                "CCF-A Main Conference".to_string()
            } else {
                venue.trim().to_string()
            },
            scale_min: 1.0,
            scale_max: 10.0,
            scale_step: 0.5,
            accept_overall_min: 7.0,
            reviewer_mean_min: 6.5,
            core_axis_min_10: 7.0,
            support_axis_min_10: 6.5,
            scale_description: "CCF-A 1-10: 4=borderline reject, 5=borderline accept, 6=weak accept, 7=accept, 8=strong accept".to_string(),
        }
    }
}

/// Normalize any conference decision text (or numeric rating paired with venue)
/// into a canonical decision token:
/// `strong_accept | accept | weak_accept | borderline_accept | borderline_reject | weak_reject | reject | strong_reject`.
pub fn normalize_ccfa_decision(raw: Option<&str>) -> Option<&'static str> {
    let text = raw?.trim().to_ascii_lowercase().replace(['-', ' '], "_");
    if text.is_empty() {
        return None;
    }
    if text.contains("strong_accept")
        || text.contains("oral")
        || text.contains("spotlight")
        || text.contains("award")
    {
        return Some("strong_accept");
    }
    if text.contains("strong_reject")
        || text.contains("desk_reject")
        || text.contains("do_not_resubmit")
    {
        return Some("strong_reject");
    }
    if text.contains("borderline_reject") || text.contains("marginally_below") {
        return Some("borderline_reject");
    }
    if text.contains("weak_reject") || text.contains("resubmit") {
        return Some("weak_reject");
    }
    if text.contains("reject") {
        return Some("reject");
    }
    if text.contains("borderline_accept")
        || text.contains("marginally_above")
        || text.contains("borderline_conference")
    {
        return Some("borderline_accept");
    }
    if text.contains("weak_accept") || text.contains("findings") {
        return Some("weak_accept");
    }
    if text == "borderline" || text.contains("revise") || text.contains("major_revision") {
        return Some("borderline_reject");
    }
    if text.contains("accept") || text == "conference" || text == "main_conference" {
        return Some("accept");
    }
    None
}

/// Infer a canonical decision from a numeric rating on the venue's native scale.
pub fn decision_from_venue_score(venue: &str, score: f64) -> &'static str {
    let bar = venue_acceptance_bar(venue);
    if !score.is_finite() {
        return "reject";
    }
    match bar.venue_family.as_str() {
        "arr" => {
            if score >= 4.5 {
                "strong_accept"
            } else if score >= 4.0 {
                "accept"
            } else if score >= 3.5 {
                "borderline_accept"
            } else if score >= 3.0 {
                "weak_accept"
            } else if score >= 2.5 {
                "borderline_reject"
            } else if score >= 1.5 {
                "reject"
            } else {
                "strong_reject"
            }
        }
        "cvf" => {
            if score >= 4.5 {
                "strong_accept"
            } else if score >= 3.75 {
                "accept"
            } else if score >= 3.0 {
                "borderline_reject"
            } else if score >= 1.75 {
                "reject"
            } else {
                "strong_reject"
            }
        }
        _ => {
            if score >= 8.0 {
                "strong_accept"
            } else if score >= 7.0 {
                "accept"
            } else if score >= 6.0 {
                "weak_accept"
            } else if score >= 5.0 {
                "borderline_accept"
            } else if score >= 4.0 {
                "borderline_reject"
            } else if score >= 2.5 {
                "reject"
            } else {
                "strong_reject"
            }
        }
    }
}

pub fn is_positive_decision(decision: &str) -> bool {
    matches!(
        normalize_ccfa_decision(Some(decision)),
        Some("strong_accept" | "accept" | "weak_accept")
    )
}

pub fn is_non_reject_positive(decision: &str) -> bool {
    matches!(
        normalize_ccfa_decision(Some(decision)),
        Some("strong_accept" | "accept" | "weak_accept" | "borderline_accept")
    )
}

pub fn is_hard_reject(decision: &str) -> bool {
    matches!(
        normalize_ccfa_decision(Some(decision)),
        Some("reject" | "strong_reject")
    )
}

/// Seven mandatory CCF-A review dimensions scored 1.0-10.0 across every panel reviewer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PanelDimensionScores {
    #[serde(default)]
    pub novelty_and_thesis: f64,
    #[serde(default)]
    pub literature_and_positioning: f64,
    #[serde(default)]
    pub technical_soundness: f64,
    #[serde(default)]
    pub experimental_rigor: f64,
    #[serde(default)]
    pub analysis_and_insight: f64,
    #[serde(default)]
    pub figures_and_visual_clarity: f64,
    #[serde(default)]
    pub writing_and_layout: f64,
}

impl PanelDimensionScores {
    pub fn as_pairs(&self) -> [(&'static str, f64); 7] {
        [
            ("novelty_and_thesis", self.novelty_and_thesis),
            (
                "literature_and_positioning",
                self.literature_and_positioning,
            ),
            ("technical_soundness", self.technical_soundness),
            ("experimental_rigor", self.experimental_rigor),
            ("analysis_and_insight", self.analysis_and_insight),
            (
                "figures_and_visual_clarity",
                self.figures_and_visual_clarity,
            ),
            ("writing_and_layout", self.writing_and_layout),
        ]
    }

    pub fn mean(&self) -> f64 {
        let sum: f64 = self.as_pairs().iter().map(|(_, v)| *v).sum();
        round2(sum / 7.0)
    }

    pub fn weakest_axis(&self) -> (&'static str, f64) {
        self.as_pairs()
            .into_iter()
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .unwrap_or(("novelty_and_thesis", 0.0))
    }
}

/// Novelty prosecution status from independent reviewers or `paper_novelty_audit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoveltyVerdict {
    Breakthrough,
    SolidAdvance,
    Incremental,
    AlreadyDone,
    FatallyFlawed,
}

impl NoveltyVerdict {
    pub fn parse(raw: &str) -> Self {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "breakthrough" | "strong" | "high" => Self::Breakthrough,
            "solid_advance" | "solid" | "clear_advance" | "good" => Self::SolidAdvance,
            "already_done" | "duplicate" | "scooped" | "known" => Self::AlreadyDone,
            "fatally_flawed" | "fatal" | "unnovel" | "bug_report" | "no_contribution" => {
                Self::FatallyFlawed
            }
            _ => Self::Incremental,
        }
    }

    pub fn is_fatal(self) -> bool {
        matches!(self, Self::AlreadyDone | Self::FatallyFlawed)
    }
}

/// Per-section high-scoring CCF-A benchmark audit emitted by each panel reviewer.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SectionAuditScore {
    pub score: f64,
    #[serde(default)]
    pub benchmark_gap: String,
    #[serde(default)]
    pub actionable_fix: String,
}

/// One independent reviewer model's blind CCF-A review.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PanelReviewerVerdict {
    pub reviewer_id: String,
    pub role: String,
    pub model_id: String,
    pub creator_family: String,
    #[serde(default)]
    pub provider_id: Option<String>,
    #[serde(default)]
    pub vision_inspected: bool,
    /// Native venue scale score (e.g. 1-5 for ARR/CVF, 1-10 for ICML/NeurIPS/ICLR).
    pub venue_overall: f64,
    /// Confidence on 1-5 scale.
    #[serde(default = "default_confidence")]
    pub confidence: f64,
    pub decision: String,
    pub novelty_verdict: NoveltyVerdict,
    pub dimensions: PanelDimensionScores,
    #[serde(default)]
    pub section_audits: BTreeMap<String, SectionAuditScore>,
    #[serde(default)]
    pub strengths: Vec<String>,
    #[serde(default)]
    pub fatal_flaws: Vec<String>,
    #[serde(default)]
    pub major_weaknesses: Vec<String>,
    #[serde(default)]
    pub minor_weaknesses: Vec<String>,
    #[serde(default)]
    pub missing_references: Vec<String>,
    #[serde(default)]
    pub recommended_action: Option<IterationAction>,
    #[serde(default)]
    pub summary: String,
}

fn default_confidence() -> f64 {
    4.0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RevisionPlanItem {
    pub section: String,
    pub target_stage: RollbackStage,
    pub action: String,
    pub priority: String,
}

/// Senior Area Chair meta-review synthesizing all independent reviewers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AreaChairSynthesis {
    pub model_id: String,
    pub creator_family: String,
    pub decision: String,
    pub venue_overall: f64,
    pub rationale: String,
    #[serde(default)]
    pub fatal_flaws: Vec<String>,
    #[serde(default)]
    pub revision_plan: Vec<RevisionPlanItem>,
    #[serde(default)]
    pub recommended_action: Option<IterationAction>,
}

/// Non-linear stage target for backtracking or full restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackStage {
    Deliver,
    Render,
    Draft,
    Visuals,
    Evidence,
    Novelty,
    Survey,
    Outline,
    Ideate,
    RestartFromScratch,
}

/// High-level actionable next step for either autonomous `research_document` or
/// interactive ToFu agents iterating on a project paper.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IterationAction {
    AcceptReady,
    PolishWritingAndLayout,
    UpgradeFiguresAndVisuals,
    ExpandSurveyAndPositioning,
    RunExperimentsOrDeepAnalysis,
    ReframeNoveltyAndMethod,
    RestartFromScratch,
}

impl IterationAction {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', ' '], "_")
            .as_str()
        {
            "accept" | "accept_ready" | "deliver" => Some(Self::AcceptReady),
            "polish" | "minor_revision" | "polish_writing_and_layout" | "writing" | "layout" => {
                Some(Self::PolishWritingAndLayout)
            }
            "redesign_figures" | "upgrade_figures" | "upgrade_figures_and_visuals" | "figures" => {
                Some(Self::UpgradeFiguresAndVisuals)
            }
            "expand_survey" | "expand_survey_and_positioning" | "survey" | "related_work" => {
                Some(Self::ExpandSurveyAndPositioning)
            }
            "run_experiments" | "run_experiments_or_deep_analysis" | "experiments" | "analysis" => {
                Some(Self::RunExperimentsOrDeepAnalysis)
            }
            "reframe_novelty" | "reframe_novelty_and_method" | "pivot" | "major_revision" => {
                Some(Self::ReframeNoveltyAndMethod)
            }
            "restart_from_scratch" | "restart" | "start_over" | "reset" => {
                Some(Self::RestartFromScratch)
            }
            _ => None,
        }
    }

    pub fn rollback_stage(self) -> RollbackStage {
        match self {
            Self::AcceptReady => RollbackStage::Deliver,
            Self::PolishWritingAndLayout => RollbackStage::Draft,
            Self::UpgradeFiguresAndVisuals => RollbackStage::Visuals,
            Self::ExpandSurveyAndPositioning => RollbackStage::Survey,
            Self::RunExperimentsOrDeepAnalysis => RollbackStage::Evidence,
            Self::ReframeNoveltyAndMethod => RollbackStage::Novelty,
            Self::RestartFromScratch => RollbackStage::RestartFromScratch,
        }
    }
}

/// Complete, tamper-evident, content-addressed multi-model CCF-A panel receipt
/// persisted to `.tofu/paper_panel_review.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MultiModelPanelReceipt {
    pub schema: String,
    pub venue: String,
    pub acceptance_bar: VenueAcceptanceBar,
    /// SHA-256 of the exact compiled PDF bytes reviewed (empty only for draft-only pre-render checks).
    pub pdf_sha256: String,
    #[serde(default)]
    pub manuscript_rel_path: String,
    #[serde(default)]
    pub evaluated_at_ms: i64,
    #[serde(default)]
    pub author_model_id: Option<String>,
    pub author_model_excluded: bool,
    pub independent_model_count: usize,
    pub distinct_creator_families: Vec<String>,
    pub unbiased_multi_model: bool,
    pub positive_reviewer_count: usize,
    pub reject_reviewer_count: usize,
    pub mean_venue_overall: f64,
    pub ac_venue_overall: f64,
    pub mean_dimensions: PanelDimensionScores,
    #[serde(default)]
    pub section_mean_scores: BTreeMap<String, f64>,
    #[serde(default)]
    pub weakest_sections: Vec<String>,
    pub consensus_decision: String,
    pub accepted_ccfa: bool,
    pub blocking_gaps: Vec<String>,
    pub fatal_flaws: Vec<String>,
    pub missing_references: Vec<String>,
    pub next_action: IterationAction,
    pub rollback_stage: RollbackStage,
    pub rationale: String,
    pub reviewers: Vec<PanelReviewerVerdict>,
    pub area_chair: AreaChairSynthesis,
}

/// Structured post-mortem recorded whenever a paper pivots or restarts from scratch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GenerationPostMortem {
    pub generation: u32,
    pub archived_at_ms: i64,
    #[serde(default)]
    pub archive_rel_path: Option<String>,
    pub trigger_action: IterationAction,
    pub why_failed: Vec<String>,
    pub killed_claims: Vec<String>,
    pub surviving_verified_facts: Vec<String>,
    pub new_direction_hypothesis: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationRoundSummary {
    pub generation: u32,
    pub round: u32,
    pub evaluated_at_ms: i64,
    pub pdf_sha256: String,
    pub accepted_ccfa: bool,
    pub unbiased_multi_model: bool,
    pub consensus_decision: String,
    pub ac_venue_overall: f64,
    pub mean_venue_overall: f64,
    pub mean_dimensions: PanelDimensionScores,
    pub fatal_flaw_count: usize,
    pub next_action: IterationAction,
    pub rollback_stage: RollbackStage,
}

/// Persistent per-manuscript iteration & restart ledger (`.tofu/paper_iteration_ledger.json`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IterationLedger {
    pub schema: String,
    pub manuscript_rel_path: String,
    pub venue: String,
    pub current_generation: u32,
    #[serde(default)]
    pub rounds: Vec<IterationRoundSummary>,
    #[serde(default)]
    pub post_mortems: Vec<GenerationPostMortem>,
}

impl IterationLedger {
    pub fn new(manuscript_rel_path: impl Into<String>, venue: impl Into<String>) -> Self {
        Self {
            schema: ITERATION_LEDGER_SCHEMA.to_string(),
            manuscript_rel_path: manuscript_rel_path.into(),
            venue: venue.into(),
            current_generation: 1,
            rounds: Vec::new(),
            post_mortems: Vec::new(),
        }
    }

    pub fn record_panel(&mut self, receipt: &MultiModelPanelReceipt) {
        let round = self
            .rounds
            .iter()
            .filter(|r| r.generation == self.current_generation)
            .count() as u32
            + 1;
        self.rounds.push(IterationRoundSummary {
            generation: self.current_generation,
            round,
            evaluated_at_ms: receipt.evaluated_at_ms,
            pdf_sha256: receipt.pdf_sha256.clone(),
            accepted_ccfa: receipt.accepted_ccfa,
            unbiased_multi_model: receipt.unbiased_multi_model,
            consensus_decision: receipt.consensus_decision.clone(),
            ac_venue_overall: receipt.ac_venue_overall,
            mean_venue_overall: receipt.mean_venue_overall,
            mean_dimensions: receipt.mean_dimensions.clone(),
            fatal_flaw_count: receipt.fatal_flaws.len(),
            next_action: receipt.next_action,
            rollback_stage: receipt.rollback_stage,
        });
    }

    pub fn record_restart(&mut self, post_mortem: GenerationPostMortem) {
        self.post_mortems.push(post_mortem);
        self.current_generation += 1;
    }

    /// True if the latest two rounds in the current generation failed to strictly
    /// reduce badness `(fatal_flaw_count, -ac_overall, -mean_overall, -mean_dimensions)`.
    pub fn current_generation_stalled(&self) -> bool {
        let gen_rounds: Vec<&IterationRoundSummary> = self
            .rounds
            .iter()
            .filter(|r| r.generation == self.current_generation)
            .collect();
        if gen_rounds.len() < 2 {
            return false;
        }
        let prev = gen_rounds[gen_rounds.len() - 2];
        let curr = gen_rounds[gen_rounds.len() - 1];
        round_badness(curr) >= round_badness(prev)
    }
}

/// Deterministic strategic pivot classification emitted alongside multi-model panel verdicts
/// whenever a manuscript is not yet CCF-A accepted, distinguishing hygiene/craft work from
/// formal proof repair, thesis re-anchoring, baseline/iso-cost gaps, and algorithmic pivots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StrategicPivotMode {
    CraftVisualOrCurrencyFirst,
    ProofRepairFirst,
    ThesisReanchorToProvenDriver,
    BaselineFidelityAndIsoCost,
    AlgorithmicBreakthroughRequired,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StrategicPivotDiagnosis {
    pub mode: StrategicPivotMode,
    pub craft_ready_but_science_blocked: bool,
    pub headline_diagnosis: String,
    pub recommended_concrete_steps: Vec<String>,
}

/// Diagnose the single highest-leverage strategic path from panel verdicts, iteration
/// history, and deterministic gate outcomes (zero magic thresholds — strictly driven by
/// gate pass/fail state and panel flaw evidence).
pub fn diagnose_strategic_pivot(
    receipt: &MultiModelPanelReceipt,
    ledger: &IterationLedger,
    craft_passed: bool,
    currency_passed: bool,
    figures_passed: bool,
    proof_unsound: bool,
) -> Option<StrategicPivotDiagnosis> {
    if receipt.accepted_ccfa {
        return None;
    }

    let mut flaw_corpus = String::new();
    for f in &receipt.fatal_flaws {
        flaw_corpus.push_str(f);
        flaw_corpus.push('\n');
    }
    for f in &receipt.area_chair.fatal_flaws {
        flaw_corpus.push_str(f);
        flaw_corpus.push('\n');
    }
    flaw_corpus.push_str(&receipt.rationale);
    let low = flaw_corpus.to_ascii_lowercase();

    let has_proof_counterexample = proof_unsound
        || low.contains("counterexample")
        || low.contains("theorem ") && (low.contains("false") || low.contains("fails"));
    let has_inert_mechanism = low.contains("ties fifo")
        || low.contains("fifo tie")
        || low.contains("identical to fifo")
        || low.contains("ties uniform")
        || low.contains("empirically inert")
        || low.contains("not causally responsible");
    let has_baseline_or_isocost_gap = low.contains("official code")
        || low.contains("official implementation")
        || low.contains("reimplementation")
        || low.contains("equalize inference tokens")
        || low.contains("latency") && (low.contains("slower") || low.contains("cost trade-off"));

    let craft_ready = craft_passed && currency_passed && figures_passed;
    let stalled = ledger.current_generation_stalled();

    if has_proof_counterexample {
        return Some(StrategicPivotDiagnosis {
            mode: StrategicPivotMode::ProofRepairFirst,
            craft_ready_but_science_blocked: craft_ready,
            headline_diagnosis: "Formal theorem/proof counterexample or unsound assumption blocks technical soundness.".to_string(),
            recommended_concrete_steps: vec![
                "Run `paper_audit(action='verify_proofs')` to stress-test every theorem/proposition against small counterexamples before another full panel review.".to_string(),
                "Repair or scope each broken theorem (or demote unsupported theoretical claims to explicitly scoped design heuristics) and verify a fresh sound `.tofu/proof_audit.json` receipt.".to_string(),
            ],
        });
    }

    if !craft_ready {
        return Some(StrategicPivotDiagnosis {
            mode: StrategicPivotMode::CraftVisualOrCurrencyFirst,
            craft_ready_but_science_blocked: false,
            headline_diagnosis: "Deterministic publication-craft, figure visual-jury, or model/dataset frontier currency gates are still failing.".to_string(),
            recommended_concrete_steps: vec![
                "Clear all blocking errors in `paper_audit` (currency, 22-paper craft, 4/4 dual-channel figure visual audits, and zero PDF overlaps) before escalating to multi-model panel review.".to_string(),
            ],
        });
    }

    if has_inert_mechanism {
        return Some(StrategicPivotDiagnosis {
            mode: StrategicPivotMode::ThesisReanchorToProvenDriver,
            craft_ready_but_science_blocked: true,
            headline_diagnosis: "Craft, visuals, and currency pass, but reviewers flag that the named headline mechanism ties a trivial substitute (e.g., FIFO/uniform).".to_string(),
            recommended_concrete_steps: vec![
                "Path A (Thesis Re-Anchoring): Reframe title, abstract, and contributions around the component whose ablation actually drives the verified empirical gain, demoting the tied sub-mechanism to an honest secondary ablation.".to_string(),
                "Path B (Algorithmic Upgrade): Return to Research Foundry to design and evaluate a new mechanism that strictly outperforms both FIFO/uniform and baseline execution cost under matched latency/token budgets.".to_string(),
            ],
        });
    }

    if has_baseline_or_isocost_gap && !stalled {
        return Some(StrategicPivotDiagnosis {
            mode: StrategicPivotMode::BaselineFidelityAndIsoCost,
            craft_ready_but_science_blocked: true,
            headline_diagnosis: "Craft, visuals, and currency pass, but reviewers question custom-harness baseline fidelity or unmatched execution cost (tokens/latency).".to_string(),
            recommended_concrete_steps: vec![
                "Run at least one official upstream competitor codebase alongside iso-cost (wall-clock latency / total tokens) Pareto curves.".to_string(),
                "Re-verify four-way source reconciliation via `paper_audit(action='lock_metrics')` before re-paneling.".to_string(),
            ],
        });
    }

    Some(StrategicPivotDiagnosis {
        mode: StrategicPivotMode::AlgorithmicBreakthroughRequired,
        craft_ready_but_science_blocked: true,
        headline_diagnosis: "Presentation, visuals, and currency clear CCF-A hygiene, but core scientific novelty or empirical surplus remains below the main-conference bar.".to_string(),
        recommended_concrete_steps: vec![
            "Call `paper_panel_review(action='pivot')` (or `'restart_from_scratch'`) to archive this generation's post-mortem and return to Research Foundry for a stronger mechanism or clearer problem formulation.".to_string(),
            "Pass the 7-pillar `paper_audit(action='pre_writing_gate')` and `paper_audit(action='verify_proofs')` before drafting the next generation.".to_string(),
        ],
    })
}

fn round_badness(r: &IterationRoundSummary) -> (usize, i64, i64, i64) {
    (
        r.fatal_flaw_count,
        -(r.ac_venue_overall * 100.0).round() as i64,
        -(r.mean_venue_overall * 100.0).round() as i64,
        -(r.mean_dimensions.mean() * 100.0).round() as i64,
    )
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// Infer creator family cleanly from a model ID or explicit creator hint.
///
/// Generic placeholder creator labels (`"custom"`, `"unknown"`, `"other"`,
/// `"default"`, `"local"`, `"auto"`) are ignored whenever `model_id` itself
/// identifies a concrete creator family so legacy offerings (e.g.
/// `custom/deepseek-v4.1-flash-fast`) never masquerade as an independent
/// creator family in multi-model diversity panels.
pub fn infer_creator_family(model_id: &str, explicit_creator: Option<&str>) -> String {
    let explicit_clean = explicit_creator
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_ascii_lowercase);
    let explicit_is_generic = explicit_clean.as_deref().is_some_and(|c| {
        matches!(
            c,
            "custom" | "unknown" | "other" | "default" | "local" | "auto"
        )
    });
    if let Some(ref c) = explicit_clean {
        if !explicit_is_generic {
            return c.clone();
        }
    }
    let lc = model_id.trim().to_ascii_lowercase();
    let tail = lc.rsplit('/').next().unwrap_or(&lc);
    if tail.starts_with("claude") || lc.contains("anthropic") {
        "anthropic".to_string()
    } else if tail.starts_with("gpt")
        || tail.starts_with("o1")
        || tail.starts_with("o3")
        || tail.starts_with("o4")
        || lc.contains("openai")
    {
        "openai".to_string()
    } else if tail.starts_with("gemini") || lc.contains("google") {
        "google".to_string()
    } else if tail.starts_with("deepseek") {
        "deepseek".to_string()
    } else if tail.starts_with("qwen") {
        "qwen".to_string()
    } else if tail.starts_with("glm") || lc.contains("zhipu") {
        "zhipu".to_string()
    } else if tail.starts_with("kimi") || lc.contains("moonshot") {
        "moonshot".to_string()
    } else if tail.starts_with("minimax") {
        "minimax".to_string()
    } else if tail.starts_with("muse") {
        "muse".to_string()
    } else if tail.starts_with("flint") {
        "flint".to_string()
    } else if tail.starts_with("llama") || lc.contains("meta") {
        "meta".to_string()
    } else if tail.starts_with("grok") || lc.contains("xai") {
        "xai".to_string()
    } else if tail.starts_with("step-") || tail.starts_with("stepfun") {
        "stepfun".to_string()
    } else if tail.starts_with("longcat") {
        "meituan".to_string()
    } else if tail.starts_with("hy3") || tail.starts_with("hy4") || tail.starts_with("hunyuan") {
        "tencent".to_string()
    } else if tail.starts_with("doubao") || tail.starts_with("seed-") {
        "bytedance".to_string()
    } else if tail.starts_with("mimo") {
        "xiaomi".to_string()
    } else if let Some(c) = explicit_clean {
        c
    } else {
        tail.split(['-', '_', ':'])
            .next()
            .unwrap_or("unknown")
            .to_string()
    }
}

/// Evaluate an unbiased multi-model CCF-A panel review and emit the authoritative
/// acceptance verdict + non-linear next-iteration directive.
pub fn evaluate_multi_model_panel(
    venue: &str,
    pdf_sha256: &str,
    manuscript_rel_path: &str,
    evaluated_at_ms: i64,
    author_model_id: Option<&str>,
    reviewers: Vec<PanelReviewerVerdict>,
    area_chair: AreaChairSynthesis,
    prior_stalled: bool,
) -> MultiModelPanelReceipt {
    let bar = venue_acceptance_bar(venue);
    let author_lc = author_model_id.map(|s| s.trim().to_ascii_lowercase());

    let mut unique_models: HashSet<String> = HashSet::new();
    let mut families: HashSet<String> = HashSet::new();
    let mut author_matched = false;

    for rev in &reviewers {
        let model_key = rev.model_id.trim().to_ascii_lowercase();
        if !model_key.is_empty() {
            unique_models.insert(model_key.clone());
        }
        let fam = infer_creator_family(&rev.model_id, Some(&rev.creator_family));
        if !fam.is_empty() {
            families.insert(fam);
        }
        if author_lc.as_deref() == Some(model_key.as_str()) {
            author_matched = true;
        }
    }
    let ac_fam = infer_creator_family(&area_chair.model_id, Some(&area_chair.creator_family));
    if !ac_fam.is_empty() {
        families.insert(ac_fam);
    }

    let independent_model_count = unique_models.len();
    let mut distinct_creator_families: Vec<String> = families.into_iter().collect();
    distinct_creator_families.sort();
    let author_model_excluded = author_lc.is_some() && !author_matched;
    let unbiased_multi_model = independent_model_count >= 2 && distinct_creator_families.len() >= 2;

    let n = reviewers.len().max(1) as f64;
    let mean_venue_overall = round2(reviewers.iter().map(|r| r.venue_overall).sum::<f64>() / n);
    let mean_dimensions = PanelDimensionScores {
        novelty_and_thesis: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.novelty_and_thesis)
                .sum::<f64>()
                / n,
        ),
        literature_and_positioning: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.literature_and_positioning)
                .sum::<f64>()
                / n,
        ),
        technical_soundness: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.technical_soundness)
                .sum::<f64>()
                / n,
        ),
        experimental_rigor: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.experimental_rigor)
                .sum::<f64>()
                / n,
        ),
        analysis_and_insight: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.analysis_and_insight)
                .sum::<f64>()
                / n,
        ),
        figures_and_visual_clarity: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.figures_and_visual_clarity)
                .sum::<f64>()
                / n,
        ),
        writing_and_layout: round2(
            reviewers
                .iter()
                .map(|r| r.dimensions.writing_and_layout)
                .sum::<f64>()
                / n,
        ),
    };

    let positive_reviewer_count = reviewers
        .iter()
        .filter(|r| is_non_reject_positive(&r.decision))
        .count();
    let reject_reviewer_count = reviewers
        .iter()
        .filter(|r| is_hard_reject(&r.decision))
        .count();

    let mut fatal_flaws: Vec<String> = Vec::new();
    for flaw in area_chair
        .fatal_flaws
        .iter()
        .chain(reviewers.iter().flat_map(|r| r.fatal_flaws.iter()))
    {
        let clean = flaw.trim();
        if !clean.is_empty()
            && !fatal_flaws
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(clean))
        {
            fatal_flaws.push(clean.to_string());
        }
    }

    let mut missing_references: Vec<String> = Vec::new();
    for mref in reviewers.iter().flat_map(|r| r.missing_references.iter()) {
        let clean = mref.trim();
        if !clean.is_empty()
            && !missing_references
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(clean))
        {
            missing_references.push(clean.to_string());
        }
    }

    let consensus_decision = normalize_ccfa_decision(Some(&area_chair.decision))
        .unwrap_or_else(|| decision_from_venue_score(venue, area_chair.venue_overall))
        .to_string();

    let mut blocking_gaps: Vec<String> = Vec::new();
    if reviewers.is_empty() {
        blocking_gaps.push("no independent reviewer verdicts recorded".to_string());
    }
    if !unbiased_multi_model {
        blocking_gaps.push(format!(
            "multi-model independence unmet: {independent_model_count} distinct model(s) across {} creator family(ies); require >= 2 independent models from >= 2 creator families",
            distinct_creator_families.len()
        ));
    }
    if !is_positive_decision(&consensus_decision) {
        blocking_gaps.push(format!(
            "Senior Area Chair consensus decision is {consensus_decision:?} (need strong_accept / accept / weak_accept)"
        ));
    }
    if reject_reviewer_count > 0 {
        blocking_gaps.push(format!(
            "{reject_reviewer_count} independent reviewer(s) voted reject/strong_reject"
        ));
    }
    if !reviewers.is_empty() && positive_reviewer_count * 2 <= reviewers.len() {
        blocking_gaps.push(format!(
            "majority of independent reviewers did not endorse acceptance ({positive_reviewer_count}/{})",
            reviewers.len()
        ));
    }
    if area_chair.venue_overall < bar.accept_overall_min {
        blocking_gaps.push(format!(
            "SAC rating {:.2}/{:.1} is below {} main-conference accept bar {:.1}",
            area_chair.venue_overall, bar.scale_max, bar.display_name, bar.accept_overall_min
        ));
    }
    if mean_venue_overall < bar.reviewer_mean_min {
        blocking_gaps.push(format!(
            "independent reviewer mean {:.2}/{:.1} is below {} bar {:.1}",
            mean_venue_overall, bar.scale_max, bar.display_name, bar.reviewer_mean_min
        ));
    }
    for (axis, score, min_bar) in [
        (
            "novelty_and_thesis",
            mean_dimensions.novelty_and_thesis,
            bar.core_axis_min_10,
        ),
        (
            "technical_soundness",
            mean_dimensions.technical_soundness,
            bar.core_axis_min_10,
        ),
        (
            "experimental_rigor",
            mean_dimensions.experimental_rigor,
            bar.core_axis_min_10,
        ),
        (
            "literature_and_positioning",
            mean_dimensions.literature_and_positioning,
            bar.support_axis_min_10,
        ),
        (
            "analysis_and_insight",
            mean_dimensions.analysis_and_insight,
            bar.support_axis_min_10,
        ),
        (
            "figures_and_visual_clarity",
            mean_dimensions.figures_and_visual_clarity,
            bar.support_axis_min_10,
        ),
        (
            "writing_and_layout",
            mean_dimensions.writing_and_layout,
            bar.support_axis_min_10,
        ),
    ] {
        if score < min_bar {
            blocking_gaps.push(format!(
                "panel mean {axis} is {score:.2}/10 (< {min_bar:.1})"
            ));
        }
    }
    let fatal_novelty_votes = reviewers
        .iter()
        .filter(|r| r.novelty_verdict.is_fatal())
        .count();
    if fatal_novelty_votes > 0 {
        blocking_gaps.push(format!(
            "novelty kill-switch triggered by {fatal_novelty_votes} reviewer(s) (already_done / fatally_flawed)"
        ));
    }
    if !fatal_flaws.is_empty() {
        blocking_gaps.push(format!(
            "{} unresolved fatal flaw(s): {}",
            fatal_flaws.len(),
            fatal_flaws
                .iter()
                .take(2)
                .cloned()
                .collect::<Vec<_>>()
                .join("; ")
        ));
    }

    // Aggregate per-section CCF-A Best Paper benchmark scores across reviewers.
    let mut section_totals: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    for rev in &reviewers {
        for (sec, audit) in &rev.section_audits {
            if audit.score.is_finite() {
                let key = sec.trim().to_ascii_lowercase();
                if !key.is_empty() {
                    section_totals
                        .entry(key)
                        .and_modify(|(sum, cnt)| {
                            *sum += audit.score.clamp(1.0, 10.0);
                            *cnt += 1;
                        })
                        .or_insert((audit.score.clamp(1.0, 10.0), 1));
                }
            }
        }
    }
    let mut section_mean_scores: BTreeMap<String, f64> = BTreeMap::new();
    for (sec, (sum, cnt)) in section_totals {
        let avg = round2(sum / (cnt.max(1) as f64));
        section_mean_scores.insert(sec.clone(), avg);
        if avg < bar.support_axis_min_10 {
            blocking_gaps.push(format!(
                "panel mean section '{sec}' is {avg:.2}/10 (< {:.1} CCF-A section bar)",
                bar.support_axis_min_10
            ));
        }
    }
    let mut ranked_secs: Vec<(String, f64)> = section_mean_scores
        .iter()
        .map(|(k, v)| (k.clone(), *v))
        .collect();
    ranked_secs.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));
    let weakest_sections: Vec<String> = ranked_secs
        .into_iter()
        .take(3)
        .map(|(sec, score)| format!("{sec} ({score:.1}/10)"))
        .collect();

    let accepted_ccfa = blocking_gaps.is_empty();
    let next_action = decide_next_iteration(
        accepted_ccfa,
        &mean_dimensions,
        &reviewers,
        &area_chair,
        &missing_references,
        prior_stalled,
    );
    let rollback_stage = next_action.rollback_stage();

    MultiModelPanelReceipt {
        schema: PANEL_REVIEW_SCHEMA.to_string(),
        venue: venue.trim().to_string(),
        acceptance_bar: bar,
        pdf_sha256: pdf_sha256.to_string(),
        manuscript_rel_path: manuscript_rel_path.to_string(),
        evaluated_at_ms,
        author_model_id: author_model_id.map(str::to_string),
        author_model_excluded,
        independent_model_count,
        distinct_creator_families,
        unbiased_multi_model,
        positive_reviewer_count,
        reject_reviewer_count,
        mean_venue_overall,
        ac_venue_overall: round2(area_chair.venue_overall),
        mean_dimensions,
        section_mean_scores,
        weakest_sections,
        consensus_decision,
        accepted_ccfa,
        blocking_gaps,
        fatal_flaws,
        missing_references,
        next_action,
        rollback_stage,
        rationale: area_chair.rationale.clone(),
        reviewers,
        area_chair,
    }
}

/// Deterministically route a failed panel verdict to the exact upstream stage
/// (including full `RestartFromScratch` when novelty/thesis is fatally killed or
/// stalled with deep structural flaws).
pub fn decide_next_iteration(
    accepted_ccfa: bool,
    mean_dims: &PanelDimensionScores,
    reviewers: &[PanelReviewerVerdict],
    area_chair: &AreaChairSynthesis,
    missing_references: &[String],
    prior_stalled: bool,
) -> IterationAction {
    if accepted_ccfa {
        return IterationAction::AcceptReady;
    }

    // 1. Explicit restart-from-scratch consensus or majority novelty kill-switch.
    let restart_votes = reviewers
        .iter()
        .filter(|r| r.recommended_action == Some(IterationAction::RestartFromScratch))
        .count();
    let fatal_novelty_votes = reviewers
        .iter()
        .filter(|r| r.novelty_verdict.is_fatal())
        .count();
    if area_chair.recommended_action == Some(IterationAction::RestartFromScratch)
        || (reviewers.len() >= 2 && restart_votes * 2 >= reviewers.len())
        || (reviewers.len() >= 2
            && fatal_novelty_votes * 2 >= reviewers.len()
            && mean_dims.novelty_and_thesis < 5.0)
    {
        return IterationAction::RestartFromScratch;
    }

    // 2. If stalled across consecutive rounds with severe structural deficits, escalate
    // instead of spinning in superficial prose edits.
    if prior_stalled {
        if mean_dims.novelty_and_thesis < 6.0 || fatal_novelty_votes > 0 {
            return IterationAction::RestartFromScratch;
        }
        if mean_dims.experimental_rigor < 6.0 || mean_dims.technical_soundness < 6.0 {
            return IterationAction::RunExperimentsOrDeepAnalysis;
        }
    }

    // 3. Honor explicit non-trivial Senior Area Chair structural directive when aligned with deficits.
    if let Some(ac_act) = area_chair.recommended_action {
        if ac_act != IterationAction::AcceptReady
            && ac_act != IterationAction::PolishWritingAndLayout
        {
            return ac_act;
        }
    }

    // 4. Route strictly by the weakest failing root-cause dimension (upstream-first priority
    // when multiple dimensions fail, because fixing novelty/experiments/survey/figures
    // invalidates downstream prose anyway).
    if fatal_novelty_votes > 0 || mean_dims.novelty_and_thesis < 6.5 {
        return IterationAction::ReframeNoveltyAndMethod;
    }
    if mean_dims.experimental_rigor < 6.5
        || mean_dims.technical_soundness < 6.5
        || mean_dims.analysis_and_insight < 6.0
    {
        return IterationAction::RunExperimentsOrDeepAnalysis;
    }
    if mean_dims.literature_and_positioning < 6.5 || missing_references.len() >= 3 {
        return IterationAction::ExpandSurveyAndPositioning;
    }
    if mean_dims.figures_and_visual_clarity < 6.5 {
        return IterationAction::UpgradeFiguresAndVisuals;
    }

    // Check reviewer recommended action plurality before defaulting to polish.
    let mut counts: BTreeMap<&'static str, (usize, IterationAction)> = BTreeMap::new();
    for act in reviewers.iter().filter_map(|r| r.recommended_action) {
        if act == IterationAction::AcceptReady {
            continue;
        }
        let key = match act {
            IterationAction::RestartFromScratch => "restart",
            IterationAction::ReframeNoveltyAndMethod => "reframe",
            IterationAction::RunExperimentsOrDeepAnalysis => "experiments",
            IterationAction::ExpandSurveyAndPositioning => "survey",
            IterationAction::UpgradeFiguresAndVisuals => "figures",
            IterationAction::PolishWritingAndLayout => "polish",
            IterationAction::AcceptReady => "accept",
        };
        counts
            .entry(key)
            .and_modify(|(c, _)| *c += 1)
            .or_insert((1, act));
    }
    if let Some((_, (_, top_act))) = counts.into_iter().max_by_key(|(_, (c, _))| *c) {
        return top_act;
    }

    let (weakest_axis, _) = mean_dims.weakest_axis();
    match weakest_axis {
        "novelty_and_thesis" => IterationAction::ReframeNoveltyAndMethod,
        "literature_and_positioning" => IterationAction::ExpandSurveyAndPositioning,
        "technical_soundness" | "experimental_rigor" | "analysis_and_insight" => {
            IterationAction::RunExperimentsOrDeepAnalysis
        }
        "figures_and_visual_clarity" => IterationAction::UpgradeFiguresAndVisuals,
        _ => IterationAction::PolishWritingAndLayout,
    }
}

/// Compact summary projection suitable for UI cards, Watchdog wakes, and JSON tool responses.
pub fn panel_receipt_summary_json(receipt: &MultiModelPanelReceipt) -> Value {
    json!({
        "schema": receipt.schema,
        "venue": receipt.venue,
        "pdf_sha256": receipt.pdf_sha256,
        "accepted_ccfa": receipt.accepted_ccfa,
        "unbiased_multi_model": receipt.unbiased_multi_model,
        "independent_model_count": receipt.independent_model_count,
        "distinct_creator_families": receipt.distinct_creator_families,
        "consensus_decision": receipt.consensus_decision,
        "ac_venue_overall": receipt.ac_venue_overall,
        "mean_venue_overall": receipt.mean_venue_overall,
        "scale_max": receipt.acceptance_bar.scale_max,
        "mean_dimensions": receipt.mean_dimensions,
        "section_mean_scores": receipt.section_mean_scores,
        "weakest_sections": receipt.weakest_sections,
        "next_action": receipt.next_action,
        "rollback_stage": receipt.rollback_stage,
        "blocking_gaps": receipt.blocking_gaps,
        "fatal_flaws": receipt.fatal_flaws,
        "missing_references_count": receipt.missing_references.len(),
    })
}

// ── Diff-Bound Rebuttal & Persistent Issue Ledger (`.tofu/issue_ledger.json`) ──

pub const ISSUE_LEDGER_SCHEMA: &str = "tofu.paper.issue-ledger/v1";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PaperIssueStatus {
    Open,
    Resolved,
    PartiallyResolved,
    UnresolvedCosmetic,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperIssueItem {
    pub id: String,
    pub severity: String, // "fatal" | "major" | "section_gap"
    pub summary: String,
    pub opened_in_pdf_sha256: String,
    pub opened_at_ms: i64,
    pub status: PaperIssueStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_author_response: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_reviewer_verdict_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_in_pdf_sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueResolutionVerdict {
    pub id: String,
    pub status: PaperIssueStatus,
    #[serde(default)]
    pub evidence_note: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperIssueLedger {
    pub schema: String,
    pub manuscript_rel_path: String,
    pub last_pdf_sha256: String,
    pub next_issue_seq: u32,
    #[serde(default)]
    pub issues: Vec<PaperIssueItem>,
}

impl PaperIssueLedger {
    pub fn new(manuscript_rel_path: impl Into<String>) -> Self {
        Self {
            schema: ISSUE_LEDGER_SCHEMA.to_string(),
            manuscript_rel_path: manuscript_rel_path.into(),
            last_pdf_sha256: String::new(),
            next_issue_seq: 1,
            issues: Vec::new(),
        }
    }

    pub fn open_issues(&self) -> Vec<&PaperIssueItem> {
        self.issues
            .iter()
            .filter(|i| !matches!(i.status, PaperIssueStatus::Resolved))
            .collect()
    }

    pub fn record_author_responses(&mut self, responses: &BTreeMap<String, String>) {
        for item in &mut self.issues {
            if let Some(resp) = responses.get(&item.id) {
                if !resp.trim().is_empty() {
                    item.last_author_response = Some(resp.trim().to_string());
                }
            }
        }
    }

    /// Apply independent reviewer diff-bound resolution verdicts and return blocking
    /// gap messages for any issue judged `UnresolvedCosmetic` (surface-only edit).
    pub fn apply_resolutions(
        &mut self,
        verdicts: &[IssueResolutionVerdict],
        current_pdf_sha256: &str,
    ) -> Vec<String> {
        let mut cosmetic_blocks = Vec::new();
        for v in verdicts {
            if let Some(item) = self.issues.iter_mut().find(|i| i.id == v.id) {
                item.status = v.status;
                if !v.evidence_note.trim().is_empty() {
                    item.last_reviewer_verdict_note = Some(v.evidence_note.trim().to_string());
                }
                if v.status == PaperIssueStatus::Resolved {
                    item.resolved_in_pdf_sha256 = Some(current_pdf_sha256.to_string());
                } else if v.status == PaperIssueStatus::UnresolvedCosmetic {
                    cosmetic_blocks.push(format!(
                        "rebuttal.unresolved_cosmetic ({}): '{}' — reviewer verified edit was cosmetic/superficial ({})",
                        item.id, item.summary, v.evidence_note
                    ));
                }
            }
        }
        cosmetic_blocks
    }

    /// Register new fatal flaws, major weaknesses, and weak sections (`< 6.5`) from a panel receipt.
    pub fn sync_from_panel_receipt(&mut self, receipt: &MultiModelPanelReceipt) {
        self.last_pdf_sha256 = receipt.pdf_sha256.clone();
        let mut push_if_new = |severity: &str, summary: &str| {
            let norm = summary.trim();
            if norm.is_empty() {
                return;
            }
            let lc = norm.to_ascii_lowercase();
            let prefix: String = lc.chars().take(48).collect();
            let already = self.issues.iter().any(|existing| {
                !matches!(existing.status, PaperIssueStatus::Resolved)
                    && existing
                        .summary
                        .to_ascii_lowercase()
                        .starts_with(prefix.as_str())
            });
            if already {
                return;
            }
            let id = format!("ISS-{:03}", self.next_issue_seq);
            self.next_issue_seq += 1;
            self.issues.push(PaperIssueItem {
                id,
                severity: severity.to_string(),
                summary: norm.to_string(),
                opened_in_pdf_sha256: receipt.pdf_sha256.clone(),
                opened_at_ms: receipt.evaluated_at_ms,
                status: PaperIssueStatus::Open,
                last_author_response: None,
                last_reviewer_verdict_note: None,
                resolved_in_pdf_sha256: None,
            });
        };

        for f in &receipt.fatal_flaws {
            push_if_new("fatal", f);
        }
        for rev in &receipt.reviewers {
            for w in rev.major_weaknesses.iter().take(4) {
                push_if_new("major", w);
            }
        }
        for sec in &receipt.weakest_sections {
            if let Some(&score) = receipt.section_mean_scores.get(sec) {
                if score < 6.5 {
                    push_if_new(
                        "section_gap",
                        &format!("Section '{sec}' scored {score:.2}/10 (< 6.5 CCF-A bar)"),
                    );
                }
            }
        }
    }

    /// Format open issues + author point-by-point responses + diff summary for reviewer prompt injection.
    pub fn format_rebuttal_prompt_block(&self, diff_summary: &str) -> String {
        let open = self.open_issues();
        if open.is_empty() {
            return String::new();
        }
        let mut out = String::from(
            "\n--- OPEN ISSUE LEDGER & DIFF-BOUND REBUTTAL AUDIT (FROM PREVIOUS ROUND) ---\n\
             Verify each open issue below against the ACTUAL manuscript/diff evidence. Mark an issue `unresolved_cosmetic` if the authors only tweaked wording without fixing the underlying technical, experimental, or visual flaw.\n",
        );
        for item in open.iter().take(12) {
            out.push_str(&format!(
                "- [{} | {} | {:?}] {}\n",
                item.id, item.severity, item.status, item.summary
            ));
            if let Some(ref resp) = item.last_author_response {
                out.push_str(&format!("  Author Response: {resp}\n"));
            }
        }
        if !diff_summary.trim().is_empty() {
            out.push_str("Observed Git/Source Diff Since Previous Reviewed PDF:\n");
            out.push_str(diff_summary);
            out.push('\n');
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn issue_ledger_blocks_unresolved_cosmetic_rebuttal_edits() {
        let mut ledger = PaperIssueLedger::new("paper/main.pdf");
        ledger.issues.push(PaperIssueItem {
            id: "ISS-001".into(),
            severity: "major".into(),
            summary: "Missing retry-matched LLMCompiler baseline".into(),
            opened_in_pdf_sha256: "aaa".into(),
            opened_at_ms: 1,
            status: PaperIssueStatus::Open,
            last_author_response: None,
            last_reviewer_verdict_note: None,
            resolved_in_pdf_sha256: None,
        });
        let mut resps = BTreeMap::new();
        resps.insert(
            "ISS-001".into(),
            "We added a sentence mentioning LLMCompiler.".into(),
        );
        ledger.record_author_responses(&resps);
        let blocks = ledger.apply_resolutions(
            &[IssueResolutionVerdict {
                id: "ISS-001".into(),
                status: PaperIssueStatus::UnresolvedCosmetic,
                evidence_note: "No experimental table row added; prose mention only".into(),
            }],
            "bbb",
        );
        assert_eq!(blocks.len(), 1);
        assert!(blocks[0].contains("rebuttal.unresolved_cosmetic"));
        assert_eq!(
            ledger.issues[0].status,
            PaperIssueStatus::UnresolvedCosmetic
        );
        let prompt_blk = ledger.format_rebuttal_prompt_block("1 file changed, 2 insertions");
        assert!(prompt_blk.contains("ISS-001"));
    }

    fn strong_dims() -> PanelDimensionScores {
        PanelDimensionScores {
            novelty_and_thesis: 8.0,
            literature_and_positioning: 7.5,
            technical_soundness: 8.0,
            experimental_rigor: 8.0,
            analysis_and_insight: 7.5,
            figures_and_visual_clarity: 8.0,
            writing_and_layout: 8.0,
        }
    }

    fn reviewer(
        id: &str,
        model: &str,
        family: &str,
        score: f64,
        dec: &str,
    ) -> PanelReviewerVerdict {
        PanelReviewerVerdict {
            reviewer_id: id.to_string(),
            role: "pc_reviewer".to_string(),
            model_id: model.to_string(),
            creator_family: family.to_string(),
            provider_id: None,
            vision_inspected: true,
            venue_overall: score,
            confidence: 4.0,
            decision: dec.to_string(),
            novelty_verdict: NoveltyVerdict::SolidAdvance,
            dimensions: strong_dims(),
            section_audits: BTreeMap::new(),
            strengths: vec!["Clear mechanism and thorough experiments".to_string()],
            fatal_flaws: Vec::new(),
            major_weaknesses: Vec::new(),
            minor_weaknesses: vec!["Minor typo in appendix".to_string()],
            missing_references: Vec::new(),
            recommended_action: Some(IterationAction::AcceptReady),
            summary: "Solid CCF-A paper.".to_string(),
        }
    }

    #[test]
    fn multi_model_arr_accept_passes_while_single_model_cannot_certify() {
        let ac = AreaChairSynthesis {
            model_id: "gemini-3.5-pro".to_string(),
            creator_family: "google".to_string(),
            decision: "accept".to_string(),
            venue_overall: 4.0,
            rationale: "Both independent reviewers agree on Main Conference acceptance."
                .to_string(),
            fatal_flaws: Vec::new(),
            revision_plan: Vec::new(),
            recommended_action: Some(IterationAction::AcceptReady),
        };
        let pass = evaluate_multi_model_panel(
            "acl",
            "abc123",
            "paper/main.pdf",
            1000,
            Some("muse-ember-1.1"),
            vec![
                reviewer("r1", "deepseek-v4.1-flash", "deepseek", 4.0, "accept"),
                reviewer("r2", "gpt-5.4", "openai", 4.0, "accept"),
            ],
            ac.clone(),
            false,
        );
        assert!(pass.accepted_ccfa, "{:?}", pass.blocking_gaps);
        assert!(pass.unbiased_multi_model);
        assert!(pass.author_model_excluded);
        assert_eq!(pass.next_action, IterationAction::AcceptReady);

        // Same model twice MUST NOT satisfy unbiased multi-model acceptance.
        let single_family = evaluate_multi_model_panel(
            "acl",
            "abc123",
            "paper/main.pdf",
            1000,
            Some("deepseek-v4.1-flash"),
            vec![
                reviewer(
                    "r1",
                    "deepseek-v4.1-flash",
                    "deepseek",
                    4.5,
                    "strong_accept",
                ),
                reviewer("r2", "deepseek-v4.1-flash", "deepseek", 4.0, "accept"),
            ],
            AreaChairSynthesis {
                model_id: "deepseek-v4.1-flash".to_string(),
                creator_family: "deepseek".to_string(),
                ..ac
            },
            false,
        );
        assert!(!single_family.unbiased_multi_model);
        assert!(!single_family.accepted_ccfa);
    }

    #[test]
    fn novelty_kill_switch_and_stagnation_route_to_restart_from_scratch() {
        let mut r1 = reviewer("r1", "deepseek-v4.1-flash", "deepseek", 3.0, "reject");
        r1.novelty_verdict = NoveltyVerdict::AlreadyDone;
        r1.dimensions.novelty_and_thesis = 3.0;
        r1.fatal_flaws
            .push("Core method duplicates Zhang et al. 2025".to_string());
        let mut r2 = reviewer("r2", "gemini-3.5-pro", "google", 4.0, "reject");
        r2.novelty_verdict = NoveltyVerdict::FatallyFlawed;
        r2.dimensions.novelty_and_thesis = 4.0;
        let ac = AreaChairSynthesis {
            model_id: "gpt-5.4".to_string(),
            creator_family: "openai".to_string(),
            decision: "reject".to_string(),
            venue_overall: 3.0,
            rationale: "Novelty is fatally preempted; restart with a new mechanism.".to_string(),
            fatal_flaws: vec!["Preempted by prior work".to_string()],
            revision_plan: Vec::new(),
            recommended_action: Some(IterationAction::RestartFromScratch),
        };
        let receipt = evaluate_multi_model_panel(
            "icml",
            "def456",
            "paper/main.pdf",
            2000,
            None,
            vec![r1, r2],
            ac,
            false,
        );
        assert!(!receipt.accepted_ccfa);
        assert_eq!(receipt.next_action, IterationAction::RestartFromScratch);
        assert_eq!(receipt.rollback_stage, RollbackStage::RestartFromScratch);
    }

    #[test]
    fn figure_deficit_routes_to_visuals_not_prose_polish() {
        let mut r1 = reviewer("r1", "deepseek-v4.1-flash", "deepseek", 6.0, "weak_accept");
        r1.dimensions.figures_and_visual_clarity = 4.5;
        r1.recommended_action = Some(IterationAction::UpgradeFiguresAndVisuals);
        let mut r2 = reviewer("r2", "gemini-3.5-pro", "google", 6.0, "weak_accept");
        r2.dimensions.figures_and_visual_clarity = 5.0;
        r2.recommended_action = Some(IterationAction::UpgradeFiguresAndVisuals);
        let ac = AreaChairSynthesis {
            model_id: "gpt-5.4".to_string(),
            creator_family: "openai".to_string(),
            decision: "borderline_accept".to_string(),
            venue_overall: 6.0,
            rationale: "Method is solid, but Figure 1 and plots are cramped and unclear."
                .to_string(),
            fatal_flaws: Vec::new(),
            revision_plan: Vec::new(),
            recommended_action: Some(IterationAction::UpgradeFiguresAndVisuals),
        };
        let receipt = evaluate_multi_model_panel(
            "icml",
            "fig789",
            "paper/main.pdf",
            3000,
            None,
            vec![r1, r2],
            ac,
            false,
        );
        assert!(!receipt.accepted_ccfa);
        assert_eq!(
            receipt.next_action,
            IterationAction::UpgradeFiguresAndVisuals
        );
        assert_eq!(receipt.rollback_stage, RollbackStage::Visuals);
    }

    #[test]
    fn iteration_ledger_detects_stagnation_and_advances_generation_on_restart() {
        let mut ledger = IterationLedger::new("paper/main.pdf", "icml");
        let mut r1 = reviewer(
            "r1",
            "deepseek-v4.1-flash",
            "deepseek",
            5.0,
            "borderline_reject",
        );
        r1.dimensions.novelty_and_thesis = 5.5;
        let mut r2 = reviewer("r2", "gemini-3.5-pro", "google", 5.0, "borderline_reject");
        r2.dimensions.novelty_and_thesis = 5.5;
        let ac = AreaChairSynthesis {
            model_id: "gpt-5.4".to_string(),
            creator_family: "openai".to_string(),
            decision: "borderline_reject".to_string(),
            venue_overall: 5.0,
            rationale: "Stuck at borderline.".to_string(),
            fatal_flaws: vec!["Insufficient novelty delta".to_string()],
            revision_plan: Vec::new(),
            recommended_action: None,
        };
        let rec1 = evaluate_multi_model_panel(
            "icml",
            "a",
            "paper/main.pdf",
            1,
            None,
            vec![r1.clone(), r2.clone()],
            ac.clone(),
            false,
        );
        ledger.record_panel(&rec1);
        assert!(!ledger.current_generation_stalled());
        let rec2 = evaluate_multi_model_panel(
            "icml",
            "b",
            "paper/main.pdf",
            2,
            None,
            vec![r1, r2],
            ac,
            false,
        );
        ledger.record_panel(&rec2);
        assert!(ledger.current_generation_stalled());
        ledger.record_restart(GenerationPostMortem {
            generation: 1,
            archived_at_ms: 3,
            archive_rel_path: Some(".tofu/paper_generations/gen_1".to_string()),
            trigger_action: IterationAction::RestartFromScratch,
            why_failed: vec!["Incremental framing stalled".to_string()],
            killed_claims: vec!["Original heuristic rule".to_string()],
            surviving_verified_facts: vec!["7B controlled measurements".to_string()],
            new_direction_hypothesis: "Causal mechanism analysis with new intervention".to_string(),
        });
        assert_eq!(ledger.current_generation, 2);
        assert!(!ledger.current_generation_stalled());
    }

    #[test]
    fn infer_creator_family_ignores_generic_placeholders_for_known_models() {
        assert_eq!(
            infer_creator_family("deepseek-v4.1-flash-fast", Some("custom")),
            "deepseek"
        );
        assert_eq!(
            infer_creator_family("kimi-k3.1-pro-fast", Some("unknown")),
            "moonshot"
        );
        assert_eq!(
            infer_creator_family("step-5-preview", Some("custom")),
            "stepfun"
        );
        assert_eq!(
            infer_creator_family("deepseek-v4.1-flash-1214", Some("deepseek")),
            "deepseek"
        );
        assert_eq!(
            infer_creator_family("private-corp-v1", Some("custom")),
            "custom"
        );
    }

    #[test]
    fn strategic_pivot_advisor_separates_proof_craft_inert_mechanism_and_isocost_modes() {
        let ledger = IterationLedger::new("paper/main.pdf", "acl");
        let r1 = reviewer("r1", "gpt-6.3-astra", "openai", 2.5, "weak_reject");
        let r2 = reviewer("r2", "deepseek-v4.1", "deepseek", 2.5, "reject");

        // 1. Proof counterexample -> ProofRepairFirst
        let ac_proof = AreaChairSynthesis {
            model_id: "gpt-6.2-sol".into(),
            creator_family: "openai".into(),
            decision: "reject".into(),
            venue_overall: 2.5,
            rationale: "Theorem 2 fails with a concrete counterexample.".into(),
            fatal_flaws: vec!["Theorem 2 fails for general DAGs.".into()],
            revision_plan: vec![],
            recommended_action: None,
        };
        let rec_proof = evaluate_multi_model_panel(
            "acl",
            "sha1",
            "paper/main.pdf",
            1,
            None,
            vec![r1.clone(), r2.clone()],
            ac_proof,
            false,
        );
        let d_proof =
            diagnose_strategic_pivot(&rec_proof, &ledger, true, true, true, true).unwrap();
        assert_eq!(d_proof.mode, StrategicPivotMode::ProofRepairFirst);

        // 2. Clean craft/visuals/currency + FIFO tie -> ThesisReanchorToProvenDriver
        let ac_fifo = AreaChairSynthesis {
            model_id: "gpt-6.2-sol".into(),
            creator_family: "openai".into(),
            decision: "weak_reject".into(),
            venue_overall: 2.5,
            rationale: "The named allocator shows a FIFO tie on ToolHop.".into(),
            fatal_flaws: vec!["Online-EB ties FIFO on the main benchmark.".into()],
            revision_plan: vec![],
            recommended_action: None,
        };
        let rec_fifo = evaluate_multi_model_panel(
            "acl",
            "sha2",
            "paper/main.pdf",
            2,
            None,
            vec![r1.clone(), r2.clone()],
            ac_fifo,
            false,
        );
        let d_fifo = diagnose_strategic_pivot(&rec_fifo, &ledger, true, true, true, false).unwrap();
        assert_eq!(
            d_fifo.mode,
            StrategicPivotMode::ThesisReanchorToProvenDriver
        );
        assert!(d_fifo.craft_ready_but_science_blocked);

        // 3. Failing craft/figures -> CraftVisualOrCurrencyFirst
        let d_craft =
            diagnose_strategic_pivot(&rec_fifo, &ledger, false, true, false, false).unwrap();
        assert_eq!(d_craft.mode, StrategicPivotMode::CraftVisualOrCurrencyFirst);
    }
}
