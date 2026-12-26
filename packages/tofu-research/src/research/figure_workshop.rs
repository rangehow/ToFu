//! Pure-domain contracts, prompt builders, region-level synthesis planning,
//! multi-model visual jury aggregation, and monotonic convergence logic for
//! ToFu's autonomous 4-stage Paper Figure Workshop.
//!
//! Zero network or process I/O lives here: `tofu-core-rs` drives model calls,
//! Chromium/PPTX rendering, and arXiv exemplar caching while reusing this
//! single authority for schemas, prompts, scoring, and convergence invariants.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use super::figure_assets::FigureVisualAsset;
use super::figure_exemplars::{
    format_exemplar_style_guide, normalize_figure_category, visual_jury_bars, FigureExemplarPack,
};

pub const FIGURE_WORKSHOP_MANIFEST_SCHEMA: &str = "tofu.paper.figure-workshop/v1";

/// Exploration track used for Stages 1–2 before vector synthesis & PPTX export.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FigureWorkshopTrack {
    /// Legacy zero-raster autonomous multimodal-LLM + pure-vector HTML/SVG scene loop.
    PureVector,
    /// Pre-authorized T2I concept exploration (e.g., Nano Banana with reference images)
    /// followed by Vision-to-Vector structural reconstruction into vector PDF + editable PPTX.
    HybridT2iToVector,
    /// Default hybrid track: vector typography/math/connectors combined with curated visual
    /// assets (open-license icons/photos fetched online, local workspace images, or T2I plates)
    /// embedded through `{{ASSET:<path>}}` placeholders.
    #[default]
    HybridVisualAssets,
}

impl FigureWorkshopTrack {
    pub fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
            return Self::HybridVisualAssets;
        };
        match raw.to_ascii_lowercase().replace(['-', ' '], "_").as_str() {
            "pure_vector" | "pure" | "vector" => Self::PureVector,
            "hybrid_t2i" | "hybrid_t2i_to_vector" | "t2i" | "t2i_to_vector" => {
                Self::HybridT2iToVector
            }
            "hybrid" | "hybrid_visual_assets" | "hybrid_assets" | "visual_assets" | "assets" => {
                Self::HybridVisualAssets
            }
            _ => Self::HybridVisualAssets,
        }
    }

    pub fn allows_visual_assets(self) -> bool {
        matches!(self, Self::HybridVisualAssets)
    }
}

/// One deliberately distinct visual composition paradigm assigned to a Stage 1 candidate
/// so parallel candidates explore orthogonal storytelling and layout structures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateStrategy {
    pub id: String,
    pub label: String,
    pub layout_directive: String,
    pub storytelling_focus: String,
}

/// Return K deliberately diverse visual strategies tailored to a figure category.
pub fn divergent_strategies_for_category(category: &str, count: usize) -> Vec<CandidateStrategy> {
    let cat = normalize_figure_category(Some(category));
    let pool: Vec<CandidateStrategy> = match cat {
        "problem_story" => vec![
            CandidateStrategy {
                id: "s1_worked_side_by_side".to_string(),
                label: "Qiguang-Style Worked Trace + Asymmetric 2-over-1 Bento".to_string(),
                layout_directive: "Asymmetric 2-over-1 composition (inspired by NeurIPS 2024 Oral 2410.05695 & ACL 2024 Oral 2405.16473): top-left (a) concrete worked input-to-output trace contrasting failure vs proposed; top-right (b) compact visual mechanism/operator bridge; full-width bottom (c) regime synthesis or quantitative payoff strip. NEVER use a cookie-cutter 3-equal-column card stack.".to_string(),
                storytelling_focus: "Lead with one unmistakable concrete worked example so a reviewer grasps the pain point and solution in 5 seconds without reading prose walls.".to_string(),
            },
            CandidateStrategy {
                id: "s2_equation_diff_and_delta_bars".to_string(),
                label: "SimPO-Style Inline Equation-Diff + Matched Delta Bars".to_string(),
                layout_directive: "Clean 42/58 horizontal split (inspired by NeurIPS 2024 Oral SimPO 2405.14734): left stacks baseline vs proposed {{MATH:...}} objectives/rules with color-coded inline term highlights showing the exact structural change; right shows matched paired delta-bar panels in the exact same two muted editorial hues.".to_string(),
                storytelling_focus: "Eliminate redundant text completely by contrasting the exact formal change directly beside its headline empirical gain.".to_string(),
            },
            CandidateStrategy {
                id: "s3_graph_delta_curve_triptych".to_string(),
                label: "Gated-Attention-Style Computation Graph + Delta Bars + Empirical Curve".to_string(),
                layout_directive: "Compact tri-modality hero (inspired by NeurIPS 2025 Best 2505.06708): left tight vertical computation/protocol graph with edge-mounted numbered gates; middle stacked downward/upward delta bars in muted Morandi hues; right real empirical trajectory or scaling curve with zero boxed arrows crossing data.".to_string(),
                storytelling_focus: "Unite architectural intervention point, ablation separation, and training/inference dynamics in one high-density zero-fluff figure.".to_string(),
            },
            CandidateStrategy {
                id: "s4_dialogue_or_protocol_loop".to_string(),
                label: "CollabLLM-Style Worked Trace Header + Closed Feedback Loop".to_string(),
                layout_directive: "Top strip displays one concrete worked query/dialogue/execution artifact (inspired by ICML 2025 Outstanding 2502.00640); main canvas below draws a clean closed-loop mechanism diagram with soft tinted inner evaluation block and color-coded feedback edges.".to_string(),
                storytelling_focus: "Ground multi-turn or iterative control algorithms in an immediate tangible trace.".to_string(),
            },
        ],
        "mechanism_explainer" => vec![
            CandidateStrategy {
                id: "s1_paired_trace".to_string(),
                label: "One subject, paired traces, directly labelled outcomes".to_string(),
                layout_directive: "Use a single open canvas. Draw the paper's subject once. Align comparable states on a shared scale and place the changed operation beside its outcome. Use direct labels and shape as well as color. If there is only one path, follow successive states of that path. Keep a schematic distinct from an observed example and from aggregate evidence; invent none of them.".to_string(),
                storytelling_focus: "At page scale the reader should be able to point to what changed, what stayed fixed, and why it matters.".to_string(),
            },
            CandidateStrategy {
                id: "s2_dual_panel_math_and_geometry".to_string(),
                label: "Symbolic Operator Diff + Shaded Phase/Boundary Geometry".to_string(),
                layout_directive: "Two side-by-side panels (inspired by 2410.05695 Fig. 3 & 2405.14734): (a) shaded structural equation/operator contrast highlighting the exact altered term with {{MATH:...}}; (b) geometric boundary or shaded multi-regime phase plot explaining why the mechanism works.".to_string(),
                storytelling_focus: "Bridge formal theory and geometric intuition cleanly without prose bloat.".to_string(),
            },
            CandidateStrategy {
                id: "s3_state_machine_protocol".to_string(),
                label: "Clean Horizontal State-Machine Protocol with Edge Legend".to_string(),
                layout_directive: "Single horizontal state-machine spine (inspired by 2505.06120 Fig. 3) with crisp rounded operator nodes, orthogonal color-coded outcome/feedback edges, and a single 1-line top legend bar decoding edge colors.".to_string(),
                storytelling_focus: "Clarify exact branching, gating, termination, and feedback transitions at a glance.".to_string(),
            },
            CandidateStrategy {
                id: "s4_operator_plus_matrix_anatomy".to_string(),
                label: "Operator graph and aligned state grids".to_string(),
                layout_directive: "Split a concrete data sequence through parallel operators; align their resulting grids, masks or bit-fields to show exact active vs pruned or gated cells.".to_string(),
                storytelling_focus: "Expose internal structure through geometry rather than prose.".to_string(),
            },
        ],
        "result_chart" => vec![
            CandidateStrategy {
                id: "s1_unified_multi_panel_grid".to_string(),
                label: "Diffusion-Memorization-Style Serif Multi-Panel Curves with Inset Collapse".to_string(),
                layout_directive: "Clean 1x2 or 1x3 open two-spine vector charts (inspired by NeurIPS 2025 Best 2505.17638): serif/LaTeX math tick labels, hairline 0.7pt spines, muted editorial palette, shaded uncertainty ribbons, inset zoom/collapse panel where helpful, and zero legends colliding with curves.".to_string(),
                storytelling_focus: "Maximize quantitative precision and cross-panel trend readability with Best-Paper typographic polish.".to_string(),
            },
            CandidateStrategy {
                id: "s2_main_plus_efficiency_pareto".to_string(),
                label: "NSA/SimPO-Style Delta Bars + Clean Pareto Frontier Pair".to_string(),
                layout_directive: "Left panel compares primary accuracy/quality bars in muted editorial hues with hairline strokes and direct delta/speedup annotations (no boxed arrows crossing bars); right panel plots quality-vs-cost Pareto frontier with direct end-labels and shaded optimal corner.".to_string(),
                storytelling_focus: "Tell both effectiveness and efficiency in one balanced publication figure.".to_string(),
            },
            CandidateStrategy {
                id: "s3_shaded_regime_map_and_slice".to_string(),
                label: "Qiguang-Style Pure-Vector Regime Map + Scaling Slice".to_string(),
                layout_directive: "Left panel presents a calibrated pure-vector regime heatmap (drawn with explicit vector SVG <rect> / patches.Rectangle cells — NEVER raster imshow() bitmaps) or shaded theoretical boundary plot (CFRB/PFRB/CIRB style); right panel zooms into the dominant scaling curve with direct labels and zero cluttered callout boxes.".to_string(),
                storytelling_focus: "Connect theoretical phase boundaries directly to empirical scaling dominance with zero embedded rasters.".to_string(),
            },
            CandidateStrategy {
                id: "s4_collabllm_small_multiples".to_string(),
                label: "CollabLLM-Style Framed Small-Multiples + Side Grouped Legend".to_string(),
                layout_directive: "Harmonized 1x3 small-multiples (inspired by ICML 2025 Outstanding 2502.00640 Fig. 4) with crisp charcoal-bordered muted pastel bars, direct numeric toppers, and a dedicated right-hand grouped legend block eliminating top legend crowding.".to_string(),
                storytelling_focus: "Enable effortless multi-metric ablation comparison with zero visual collisions.".to_string(),
            },
        ],
        _ => vec![
            CandidateStrategy {
                id: "s1_operator_and_visual_artifact".to_string(),
                label: "DeepSeek-NSA-Style Zoned Pipeline + Visual State Representation".to_string(),
                layout_directive: "Asymmetric pipeline + visual state anatomy (inspired by ACL 2025 Best 2502.11089): left 60% shows clean parallel/staged operators inside ultra-soft Morandi backdrop zones with crisp white modules; right 40% visualizes the concrete resulting token/mask/graph/cache structure.".to_string(),
                storytelling_focus: "Replace vague generic rectangles with unmistakable visual mechanics.".to_string(),
            },
            CandidateStrategy {
                id: "s2_bento_with_bottom_spine".to_string(),
                label: "Asymmetric 2-Over-1 Bento: Worked Traces + 3-Branch Directional Router + Positive-Lift Strip".to_string(),
                layout_directive: "Asymmetric 2-over-1 composition (inspired by 2507.01903, 2410.05695, and verified 8.2/10 CCF-A winners): top-left (a) 1-2 miniature visual state-transition traces (NOT multi-line text cards); top-right (b) single left-to-right 3-branch router or closed loop with <=2 short lines per pure-white node and {{MATH:...}} branch conditions on arrows into one Output node (NEVER a 2x2 grid of prose cards); bottom (c) pure-white paired bar chart oriented in a consistent positive-lift direction with >=13px vertical label spacing and zero vertical gridlines slicing bar-end percentage text.".to_string(),
                storytelling_focus: "Deliver instant 15-second architectural clarity and zero-overlap quantitative payoff with restrained academic typography.".to_string(),
            },
            CandidateStrategy {
                id: "s3_dual_loop_train_infer".to_string(),
                label: "Split Dual-Phase (Offline/Training vs. Online/Inference) Architecture".to_string(),
                layout_directive: "Two visually distinct soft-tinted horizontal bands separating Phase I and Phase II, joined by a crisp shared artifact/checkpoint handoff spine and dashed feedback arrows with top edge legend.".to_string(),
                storytelling_focus: "Eliminate ambiguity about what runs offline vs. online or during training vs. inference.".to_string(),
            },
            CandidateStrategy {
                id: "s4_example_threaded_architecture".to_string(),
                label: "Worked-Example Threaded System Architecture".to_string(),
                layout_directive: "Top strip threads one concrete example from raw input through intermediate transformed artifacts to final output; bottom modular architecture shows the exact operators producing each transformation.".to_string(),
                storytelling_focus: "Combine architectural rigor with effortless concrete comprehension.".to_string(),
            },
        ],
    };
    pool.into_iter().take(count.clamp(2, 4)).collect()
}

/// One region/component vote cast by a vision critic when comparing candidates side-by-side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegionVote {
    pub region: String,
    pub winning_candidate_id: String,
    pub rationale: String,
    #[serde(default)]
    pub keep_elements: Vec<String>,
    #[serde(default)]
    pub required_fixes: Vec<String>,
}

/// Per-candidate multi-dimensional score cast by one independent vision critic.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CandidateCriticScore {
    pub candidate_id: String,
    pub scientific_faithfulness_10: f64,
    pub blind_comprehension_10: f64,
    pub exemplar_aesthetics_10: f64,
    pub worked_example_intuition_10: f64,
    pub spatial_typography_10: f64,
    #[serde(default)]
    pub strongest_part: String,
    #[serde(default)]
    pub weakest_part: String,
}

impl CandidateCriticScore {
    pub fn composite_10(&self) -> f64 {
        let raw = 0.25 * self.scientific_faithfulness_10
            + 0.25 * self.blind_comprehension_10
            + 0.20 * self.exemplar_aesthetics_10
            + 0.15 * self.worked_example_intuition_10
            + 0.15 * self.spatial_typography_10;
        (raw * 100.0).round() / 100.0
    }
}

/// Full comparative jury ballot returned by one independent vision model family.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComparativeJuryBallot {
    pub judge_model: String,
    pub creator_family: String,
    pub vision_inspected: bool,
    pub candidate_scores: Vec<CandidateCriticScore>,
    pub region_votes: Vec<RegionVote>,
    pub overall_synthesis_guidance: String,
}

impl ComparativeJuryBallot {
    /// Compare like with like: a partial or duplicate ballot must not change
    /// either a candidate's denominator or the regional votes.
    pub fn covers(&self, ids: &[String]) -> bool {
        if !self.vision_inspected || ids.is_empty() || self.candidate_scores.len() != ids.len() {
            return false;
        }
        let mut pending: BTreeSet<_> = ids.iter().map(String::as_str).collect();
        self.candidate_scores.iter().all(|s| {
            pending.remove(s.candidate_id.as_str())
                && [
                    s.scientific_faithfulness_10,
                    s.blind_comprehension_10,
                    s.exemplar_aesthetics_10,
                    s.worked_example_intuition_10,
                    s.spatial_typography_10,
                ]
                .into_iter()
                .all(|v| (1.0..=10.0).contains(&v))
        })
    }
}

/// Concrete region-level directive telling the Synthesizer which parts from which
/// candidates to recombine into the unified Master Figure.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartSelectionDirective {
    pub region: String,
    pub source_candidate_id: String,
    pub vote_count: usize,
    pub keep_elements: Vec<String>,
    pub required_fixes: Vec<String>,
    pub rationale: String,
}

/// Aggregated cross-candidate synthesis blueprint produced by the Multi-Model Visual Jury.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartSelectionPlan {
    pub base_candidate_id: String,
    pub candidate_rankings: Vec<(String, f64)>,
    pub region_directives: Vec<PartSelectionDirective>,
    pub unifying_directives: Vec<String>,
    pub judge_count: usize,
    pub distinct_vision_families: usize,
}

/// One independent vision judge's verdict in the final Dual-Channel Visual Audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DualChannelJudgeVerdict {
    pub judge_model: String,
    pub creator_family: String,
    pub vision_inspected: bool,
    /// Channel 1: 15-second caption-free standalone comprehension.
    pub blind_comprehension_10: f64,
    /// Channel 1: standalone visual craft / anti-AI-slop / restraint.
    pub aesthetic_craft_10: f64,
    /// Channel 2: alignment with manuscript text, exact math, data & zero hallucinations.
    pub scientific_faithfulness_10: f64,
    /// Channel 2: visual hierarchy & polish compared directly against the exemplar pack.
    pub exemplar_alignment_10: f64,
    #[serde(default)]
    pub reconstructed_message: String,
    #[serde(default)]
    pub factual_mismatches: Vec<String>,
    #[serde(default)]
    pub visual_defects: Vec<String>,
    #[serde(default)]
    pub actionable_fixes: Vec<String>,
}

impl DualChannelJudgeVerdict {
    pub fn composite_10(&self) -> f64 {
        let raw = 0.25 * self.blind_comprehension_10
            + 0.25 * self.aesthetic_craft_10
            + 0.30 * self.scientific_faithfulness_10
            + 0.20 * self.exemplar_alignment_10;
        (raw * 100.0).round() / 100.0
    }
}

/// Consensus verdict across independent vision judges for one figure revision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DualChannelVisualConsensus {
    pub passed: bool,
    pub unbiased_multi_model: bool,
    pub judge_count: usize,
    pub distinct_vision_families: usize,
    pub mean_blind_comprehension_10: f64,
    pub mean_aesthetic_craft_10: f64,
    pub mean_scientific_faithfulness_10: f64,
    pub mean_exemplar_alignment_10: f64,
    pub composite_10: f64,
    pub blocking_reasons: Vec<String>,
    pub prioritized_fixes: Vec<String>,
    pub judges: Vec<DualChannelJudgeVerdict>,
}

/// Recorded metadata for one candidate produced in Stage 1 or Stage 2.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureCandidateRecord {
    pub candidate_id: String,
    pub stage: String,
    pub strategy_id: String,
    pub strategy_label: String,
    pub track: FigureWorkshopTrack,
    pub source_kind: String,
    pub artifact_path: String,
    pub preview_png: Option<String>,
    pub deterministic_ok: bool,
    #[serde(default)]
    pub deterministic_issues: Vec<String>,
    #[serde(default)]
    pub jury_composite_10: Option<f64>,
}

/// One revision step recorded during Stage 3–4 monotonic synthesis & refinement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SynthesisRevisionRecord {
    pub round: usize,
    pub pdf_path: String,
    pub preview_png: Option<String>,
    pub deterministic_ok: bool,
    pub deterministic_issues: Vec<String>,
    pub consensus: Option<DualChannelVisualConsensus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visual_audit_error: Option<String>,
    pub accepted_as_best: bool,
}

/// Complete durable workshop manifest written to `.tofu/figure_workshop/<stem>/manifest.json`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureWorkshopManifest {
    pub schema: String,
    pub figure_stem: String,
    pub figure_label: Option<String>,
    pub category: String,
    pub track: FigureWorkshopTrack,
    pub exemplar_pack_id: String,
    pub exemplar_papers_used: Vec<String>,
    pub exemplar_images_attached: Vec<String>,
    pub stage1_candidates: Vec<FigureCandidateRecord>,
    pub stage2_redrawn_candidates: Vec<FigureCandidateRecord>,
    pub jury_ballots: Vec<ComparativeJuryBallot>,
    pub part_selection_plan: Option<PartSelectionPlan>,
    pub synthesis_revisions: Vec<SynthesisRevisionRecord>,
    pub final_pdf_path: String,
    pub final_pdf_sha256: Option<String>,
    pub final_pptx_path: Option<String>,
    pub final_pptd_path: Option<String>,
    pub final_preview_png: Option<String>,
    pub final_visual_consensus: Option<DualChannelVisualConsensus>,
    /// Curated visual assets made available to the designers for this workshop run.
    #[serde(default)]
    pub visual_assets: Vec<FigureVisualAsset>,
    #[serde(default)]
    pub asset_manifest_path: Option<String>,
    #[serde(default)]
    pub asset_contact_sheet: Option<String>,
    pub passed: bool,
    pub generated_at_ms: i64,
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// Aggregate comparative multi-model jury ballots into a concrete `PartSelectionPlan`
/// that tells the Synthesizer which winning region/motif to borrow from each candidate.
pub fn aggregate_comparative_jury(
    ballots: &[ComparativeJuryBallot],
    valid_candidate_ids: &[String],
) -> Option<PartSelectionPlan> {
    if ballots.is_empty() || valid_candidate_ids.is_empty() {
        return None;
    }
    let valid_set: BTreeSet<&str> = valid_candidate_ids.iter().map(String::as_str).collect();
    let mut score_sums: BTreeMap<&str, f64> = BTreeMap::new();
    let mut judge_count = 0;
    let mut families: BTreeSet<String> = BTreeSet::new();
    // region_key -> candidate_id -> (votes, keep, fixes, rationales)
    let mut region_tally: BTreeMap<
        String,
        BTreeMap<String, (usize, Vec<String>, Vec<String>, Vec<String>)>,
    > = BTreeMap::new();
    let mut unifying_directives = Vec::new();

    for b in ballots.iter().filter(|b| b.covers(valid_candidate_ids)) {
        judge_count += 1;
        families.insert(b.creator_family.to_ascii_lowercase());
        if !b.overall_synthesis_guidance.trim().is_empty() {
            unifying_directives.push(format!(
                "[{}] {}",
                b.judge_model,
                b.overall_synthesis_guidance.trim()
            ));
        }
        for sc in &b.candidate_scores {
            *score_sums.entry(&sc.candidate_id).or_default() += sc.composite_10();
        }
        for rv in &b.region_votes {
            let reg = rv.region.trim().to_string();
            let cid = rv.winning_candidate_id.trim().to_string();
            if reg.is_empty() || !valid_set.contains(cid.as_str()) {
                continue;
            }
            let slot = region_tally
                .entry(reg)
                .or_default()
                .entry(cid)
                .or_insert_with(|| (0, Vec::new(), Vec::new(), Vec::new()));
            slot.0 += 1;
            for k in &rv.keep_elements {
                let kt = k.trim();
                if !kt.is_empty() && !slot.1.iter().any(|x| x == kt) {
                    slot.1.push(kt.to_string());
                }
            }
            for fx in &rv.required_fixes {
                let ft = fx.trim();
                if !ft.is_empty() && !slot.2.iter().any(|x| x == ft) {
                    slot.2.push(ft.to_string());
                }
            }
            if !rv.rationale.trim().is_empty() {
                slot.3.push(rv.rationale.trim().to_string());
            }
        }
    }

    if judge_count == 0 {
        return None;
    }
    let mut rankings: Vec<(String, f64)> = score_sums
        .into_iter()
        .map(|(cid, sum)| (cid.to_string(), round2(sum / judge_count as f64)))
        .collect();
    rankings.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    let base_candidate_id = rankings
        .first()
        .map(|(id, _)| id.clone())
        .unwrap_or_else(|| valid_candidate_ids[0].clone());

    let rank_lookup: BTreeMap<&str, f64> =
        rankings.iter().map(|(id, sc)| (id.as_str(), *sc)).collect();
    let mut region_directives = Vec::new();
    for (region, cand_map) in region_tally {
        if let Some((win_cid, (votes, keep, fixes, rationales))) =
            cand_map.into_iter().max_by(|a, b| {
                a.1 .0
                    .cmp(&b.1 .0)
                    .then_with(|| {
                        let sa = rank_lookup.get(a.0.as_str()).copied().unwrap_or(0.0);
                        let sb = rank_lookup.get(b.0.as_str()).copied().unwrap_or(0.0);
                        sa.total_cmp(&sb)
                    })
                    .then_with(|| b.0.cmp(&a.0))
            })
        {
            region_directives.push(PartSelectionDirective {
                region,
                source_candidate_id: win_cid,
                vote_count: votes,
                keep_elements: keep,
                required_fixes: fixes,
                rationale: rationales.join(" | "),
            });
        }
    }

    Some(PartSelectionPlan {
        base_candidate_id,
        candidate_rankings: rankings,
        region_directives,
        unifying_directives,
        judge_count,
        distinct_vision_families: families.len(),
    })
}

/// Aggregate dual-channel visual audit judge verdicts against the contract bars.
pub fn evaluate_dual_channel_visual_consensus(
    judges: Vec<DualChannelJudgeVerdict>,
    require_multi_family: bool,
) -> DualChannelVisualConsensus {
    let bars = visual_jury_bars();
    let valid_judges: Vec<DualChannelJudgeVerdict> =
        judges.into_iter().filter(|j| j.vision_inspected).collect();
    if valid_judges.is_empty() {
        return DualChannelVisualConsensus {
            passed: false,
            unbiased_multi_model: false,
            judge_count: 0,
            distinct_vision_families: 0,
            mean_blind_comprehension_10: 0.0,
            mean_aesthetic_craft_10: 0.0,
            mean_scientific_faithfulness_10: 0.0,
            mean_exemplar_alignment_10: 0.0,
            composite_10: 0.0,
            blocking_reasons: vec![
                "figure_visual_audit.no_vision_judge: zero vision-capable judges inspected the figure"
                    .to_string(),
            ],
            prioritized_fixes: Vec::new(),
            judges: Vec::new(),
        };
    }

    let n = valid_judges.len() as f64;
    let families: BTreeSet<String> = valid_judges
        .iter()
        .map(|j| j.creator_family.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();
    let mean_blind = round2(
        valid_judges
            .iter()
            .map(|j| j.blind_comprehension_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let mean_aes = round2(
        valid_judges
            .iter()
            .map(|j| j.aesthetic_craft_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let mean_faith = round2(
        valid_judges
            .iter()
            .map(|j| j.scientific_faithfulness_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let mean_exemp = round2(
        valid_judges
            .iter()
            .map(|j| j.exemplar_alignment_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let composite =
        round2(0.25 * mean_blind + 0.25 * mean_aes + 0.30 * mean_faith + 0.20 * mean_exemp);

    let mut blocking_reasons = Vec::new();
    let unbiased_multi_model = families.len() >= bars.min_independent_vision_families;
    if require_multi_family && !unbiased_multi_model {
        blocking_reasons.push(format!(
            "figure_visual_audit.insufficient_vision_diversity: {} distinct vision family/families (required >= {})",
            families.len(),
            bars.min_independent_vision_families
        ));
    }
    if mean_blind < bars.min_blind_comprehension_10 {
        blocking_reasons.push(format!(
            "figure_visual_audit.blind_comprehension_low: mean {:.2}/10 < {:.1}/10 bar",
            mean_blind, bars.min_blind_comprehension_10
        ));
    }
    if mean_aes < bars.min_aesthetic_craft_10 {
        blocking_reasons.push(format!(
            "figure_visual_audit.aesthetic_craft_low: mean {:.2}/10 < {:.1}/10 bar",
            mean_aes, bars.min_aesthetic_craft_10
        ));
    }
    if mean_faith < bars.min_scientific_faithfulness_10 {
        blocking_reasons.push(format!(
            "figure_visual_audit.scientific_faithfulness_low: mean {:.2}/10 < {:.1}/10 bar",
            mean_faith, bars.min_scientific_faithfulness_10
        ));
    }
    if mean_exemp < bars.min_exemplar_alignment_10 {
        blocking_reasons.push(format!(
            "figure_visual_audit.exemplar_alignment_low: mean {:.2}/10 < {:.1}/10 bar",
            mean_exemp, bars.min_exemplar_alignment_10
        ));
    }

    let mut prioritized_fixes = Vec::new();
    for j in &valid_judges {
        for m in &j.factual_mismatches {
            let t = m.trim();
            if !t.is_empty() {
                let entry = format!("[FACTUAL] {t}");
                if !prioritized_fixes.iter().any(|x| x == &entry) {
                    prioritized_fixes.push(entry);
                }
            }
        }
        for d in &j.visual_defects {
            let t = d.trim();
            if !t.is_empty() {
                let entry = format!("[VISUAL] {t}");
                if !prioritized_fixes.iter().any(|x| x == &entry) {
                    prioritized_fixes.push(entry);
                }
            }
        }
        for f in &j.actionable_fixes {
            let t = f.trim();
            if !t.is_empty() && !prioritized_fixes.iter().any(|x| x == t) {
                prioritized_fixes.push(t.to_string());
            }
        }
    }

    // Any verified factual mismatch across >= half of judges is a hard blocker.
    let judges_with_factual_errors = valid_judges
        .iter()
        .filter(|j| !j.factual_mismatches.is_empty())
        .count();
    if judges_with_factual_errors > 0 && judges_with_factual_errors * 2 >= valid_judges.len() {
        blocking_reasons.push(format!(
            "figure_visual_audit.factual_mismatch: {}/{} judges flagged manuscript-to-figure factual inconsistencies",
            judges_with_factual_errors,
            valid_judges.len()
        ));
    }

    DualChannelVisualConsensus {
        passed: blocking_reasons.is_empty(),
        unbiased_multi_model,
        judge_count: valid_judges.len(),
        distinct_vision_families: families.len(),
        mean_blind_comprehension_10: mean_blind,
        mean_aesthetic_craft_10: mean_aes,
        mean_scientific_faithfulness_10: mean_faith,
        mean_exemplar_alignment_10: mean_exemp,
        composite_10: composite,
        blocking_reasons,
        prioritized_fixes,
        judges: valid_judges,
    }
}

/// Deterministic clearance and then visual passage take priority. Within the same
/// tier, polish cannot buy a regression in comprehension or scientific fidelity.
pub fn is_monotonic_figure_improvement(
    prev_det_ok: bool,
    prev_consensus: Option<&DualChannelVisualConsensus>,
    next_det_ok: bool,
    next_consensus: Option<&DualChannelVisualConsensus>,
) -> bool {
    if prev_det_ok && !next_det_ok {
        return false;
    }
    if !prev_det_ok && next_det_ok {
        return true;
    }
    match (prev_consensus, next_consensus) {
        (None, Some(_)) => true,
        (Some(_), None) => false,
        (None, None) => false,
        (Some(p), Some(n)) => {
            if n.passed && !p.passed {
                return true;
            }
            if !n.passed && p.passed {
                return false;
            }
            if n.mean_blind_comprehension_10 < p.mean_blind_comprehension_10
                || n.mean_scientific_faithfulness_10 < p.mean_scientific_faithfulness_10
            {
                return false;
            }
            n.composite_10 > p.composite_10 + 0.05
                || (n.composite_10 >= p.composite_10 - 0.05
                    && n.blocking_reasons.len() < p.blocking_reasons.len())
        }
    }
}

/// Stage 1 prompt: paper-grounded divergent HTML+SVG candidate authoring
/// (hybrid vector typography + optional curated visual assets).
pub fn build_stage1_candidate_prompts(
    category: &str,
    strategy: &CandidateStrategy,
    figure_brief: &str,
    manuscript_excerpt: &str,
    width_mm: f64,
    height_mm: f64,
    pack: &FigureExemplarPack,
    asset_catalog: &str,
) -> (String, String) {
    let sys = format!(
        "You are a CCF-A Best Paper visual architect designing a publication-grade academic figure (vector typography/math/connectors plus optional curated visual material).\n\
         Output ONLY one raw JSON object: {{\"title\": string, \"design_rationale\": string, \"regions\": [string], \"html\": string}}.\n\
         STRICT TECHNICAL CONTRACT FOR `html`:\n\
         1. Self-contained HTML5 + CSS + inline SVG sized cleanly for exact print page {width_mm:.1}mm x {height_mm:.1}mm (`html,body{{margin:0;padding:0;width:{width_mm:.1}mm;height:{height_mm:.1}mm;overflow:hidden;background:#FFFFFF;}}`).\n\
         2. ZERO `<script>`, ZERO inline `on*` handlers, ZERO external URLs (`http://`, `https://`), ZERO external `<img src=...>` files. The ONLY allowed image sources are the supplied `{{{{ASSET:<path>}}}}` placeholders from the Visual Assets section below (when present) or self-contained inline SVG.\n\
         3. Render EVERY math expression, subscript, superscript, Greek symbol, and operator with `{{{{MATH:<latex>|<pt>|<hex>}}}}` (example: `{{{{MATH:\\mathcal{{L}}_{{\\text{{align}}}}|8.5|#1D4E6E}}}}`). NEVER write Unicode subscript hacks (`Dₘₐₓ`, `Rₜ`) or ASCII math (`>=`, `->`, `R_tot`, `O(1)`).\n\
         4. Use curated 24x24 flat duotone scientific icons via `{{{{ICON:<name>:<tone>:<px>}}}}` (e.g. `agent`, `llm`, `brain`, `shield_check`, `router`, `database`, `search`, `dag`, `gradient`, `bar_chart`, `line_chart`, `layers`, `sparkle`, `beaker`, `terminal`; tones: `neutral|cobalt|teal|crimson|amber|violet`), clean inline geometric `<svg>` illustrations, and/or the supplied visual assets. Top-venue figures pair crisp vector structure with real visual material (photos, icons, illustrative plates, concrete examples) rather than building every panel from featureless boxes; use assets where they genuinely sharpen comprehension.\n\
         5. Keep text crisp and scannable: every visible text block <= 20 words (single phrase, NEVER multi-sentence paragraphs), minimum font size >= 7.5pt (NEVER below 6pt), ZERO emoji (`✓`/`✗`/`🔥`/`🚀`), ZERO Tailwind rainbow KPI-card mosaics.\n\
         6. For paired bars, reclaim outer whitespace for longer axes and a clear panel gutter after measuring row names and value labels. Share a zero baseline and scale for comparable quantities. Choose finer ticks only if labels fit. Place brackets beyond the widest value or move the note to the caption. For a story or mechanism, make the subject itself the visual anchor. Show one example changing state across the diagram and link each intervention to its outcome. If assets are unavailable or generic, draw an original recognizable object in layered inline SVG, not a token icon next to a heading. Keep result charts data-first. Prefer open whitespace, shared alignment and direct labels to repeating bordered cards. Use low-chroma zones only to group related elements; never run arrows through text.\n\
         7. Structure the figure into clean named semantic regions/panels (`data-region=\"panel_a\"`, `data-region=\"panel_b\"`, etc.) so downstream region-level synthesis can inspect and recombine exact modules."
    );
    let style_block = format_exemplar_style_guide(pack, category);
    let asset_block = if asset_catalog.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{asset_catalog}")
    };
    let user = format!(
        "Figure Category: {cat}\n\
         Assigned Divergent Strategy: [{sid}] {slabel}\n\
         - Layout Directive: {slayout}\n\
         - Storytelling Focus: {sfocus}\n\n\
         Figure Goal & Requirements:\n{figure_brief}\n\n\
         {style_block}{asset_block}\n\
         Grounded Manuscript Excerpt (use ONLY real concepts, notation, and verified numbers from here):\n\
         {manuscript_excerpt}",
        cat = normalize_figure_category(Some(category)),
        sid = strategy.id,
        slabel = strategy.label,
        slayout = strategy.layout_directive,
        sfocus = strategy.storytelling_focus,
    );
    (sys, user)
}

/// Stage 2 prompt: exemplar-anchored visual redraw comparing Stage 1 candidate PNG
/// side-by-side against attached Qiguang Chen / custom exemplar reference PNGs.
pub fn build_stage2_redraw_prompts(
    category: &str,
    candidate_id: &str,
    figure_brief: &str,
    manuscript_excerpt: &str,
    stage1_html: &str,
    has_draft_image: bool,
    stage1_issues: &[String],
    width_mm: f64,
    height_mm: f64,
    pack: &FigureExemplarPack,
    attached_exemplar_labels: &[String],
    asset_catalog: &str,
) -> (String, String) {
    let sys = format!(
        "You are a senior NeurIPS/ACL/ICML Best Paper scientific illustrator redrawing a candidate figure by directly studying attached reference exemplar figures from {} ({}).\n\
         Stage-1 draft ({candidate_id}): {}. Reference exemplars in order: {}. A final asset contact sheet, if supplied, is material to draw from, not a draft or an exemplar.\n\
         TASK: Critically inspect the visual gap between our draft and the reference exemplars (visual rhythm, soft macro-stage zoning vs pure-white module hierarchy, concrete worked mini-example clarity, arrow cleanliness, breathing room, typographic contrast, use of real visual material, and 15-second standalone readability), then REDRAW an elevated HTML+SVG figure for exact print size {width_mm:.1}mm x {height_mm:.1}mm.\n\
         PRESERVE 100% of our paper's true mechanism, exact LaTeX notation (`{{{{MATH:...}}}}`), and verified numbers — transfer ONLY the visual craft, composition polish, and visual storytelling mastery of the exemplars (including embedding supplied `{{{{ASSET:<path>}}}}` visual assets or inline SVG where they strengthen the figure).\n\
         Output ONLY one raw JSON object: {{\"visual_gap_diagnosis\": [string], \"improvements_applied\": [string], \"regions\": [string], \"html\": string}}.\n\
         Keep ZERO `<script>`, ZERO external URLs, ZERO emoji/KPI cards, ZERO Unicode/ASCII math hacks, font >= 7.5pt, every text block <= 20 words, only supplied `{{{{ASSET:<path>}}}}` placeholders for imagery, and tag every panel/stage with `data-region=\"...\"`.",
        pack.author,
        pack.display_name,
        if has_draft_image { "first attachment" } else { "no draft image; use the source and diagnostics below" },
        if attached_exemplar_labels.is_empty() {
            "style grammar only (offline)".to_string()
        } else {
            attached_exemplar_labels.join(", ")
        },
    );
    let style_block = format_exemplar_style_guide(pack, category);
    let issue_block = if stage1_issues.is_empty() {
        "None (Stage 1 passed deterministic checks, focus on elevating visual artistry, clarity, and exemplar parity).".to_string()
    } else {
        stage1_issues.join("\n- ")
    };
    let asset_block = if asset_catalog.trim().is_empty() {
        String::new()
    } else {
        format!("\n\n{asset_catalog}")
    };
    let user = format!(
        "Figure Category: {cat}\n\
         Figure Goal:\n{figure_brief}\n\n\
         Stage-1 Deterministic Issues to Eliminate:\n- {issue_block}\n\n\
         {style_block}{asset_block}\n\
         Manuscript Context:\n{manuscript_excerpt}\n\n\
         Stage-1 HTML+SVG Draft to Redraw & Elevate:\n```html\n{stage1_html}\n```",
        cat = normalize_figure_category(Some(category)),
    );
    (sys, user)
}

/// Stage 3a prompt: independent comparative vision jury inspecting all Stage-2 candidates
/// side-by-side to score each candidate AND vote on region-by-region winners for recombination.
pub fn build_stage3_comparative_jury_prompts(
    category: &str,
    figure_brief: &str,
    manuscript_excerpt: &str,
    candidate_ids: &[String],
    pack: &FigureExemplarPack,
    attached_exemplar_labels: &[String],
) -> (String, String) {
    let sys = format!(
        "You are an independent CCF-A Visual Editor & Area Chair serving on a multi-model Figure Jury.\n\
         You are shown {n} candidate figures in exact order ({cids}), followed by reference exemplar figures from {} ({refs}).\n\
         Score every listed candidate exactly once. Evaluate the first comparison at the supplied size, before zooming in. PDF candidates are print-width proofs; raster concepts have no fixed print scale. Identify what is visible immediately and what requires hunting between a legend, chart and duplicated table. Prefer the clearest accurate reading path, not the most components.\n\
         A single candidate can win every region. Borrow a part only if it improves understanding without breaking scale, outcome order or meaning. Name redundant elements to remove before shrinking any labels.\n\
         Return ONLY one raw JSON object:\n\
         {{\n\
           \"candidate_scores\": [{{\n\
             \"candidate_id\": string,\n\
             \"scientific_faithfulness_10\": number (1..=10),\n\
             \"blind_comprehension_10\": number (1..=10),\n\
             \"exemplar_aesthetics_10\": number (1..=10),\n\
             \"worked_example_intuition_10\": number (1..=10),\n\
             \"spatial_typography_10\": number (1..=10),\n\
             \"strongest_part\": string,\n\
             \"weakest_part\": string\n\
           }}],\n\
           \"region_votes\": [{{\n\
             \"region\": string (e.g. \"left_problem_or_input\", \"center_core_mechanism\", \"right_output_or_results\", \"palette_and_zoning\", \"worked_example_and_icons\"),\n\
             \"winning_candidate_id\": string (must be one of [{cids}]),\n\
             \"rationale\": string,\n\
             \"keep_elements\": [string],\n\
             \"required_fixes\": [string]\n\
           }}],\n\
           \"overall_synthesis_guidance\": string\n\
         }}",
        pack.author,
        n = candidate_ids.len(),
        cids = candidate_ids.join(", "),
        refs = if attached_exemplar_labels.is_empty() {
            "style grammar".to_string()
        } else {
            attached_exemplar_labels.join(", ")
        },
    );
    let style_block = format_exemplar_style_guide(pack, category);
    let user = format!(
        "Figure Category: {cat}\n\
         Figure Goal:\n{figure_brief}\n\n\
         {style_block}\n\
         Manuscript Context (verify exact terminology, equations, and numbers):\n{manuscript_excerpt}",
        cat = normalize_figure_category(Some(category)),
    );
    (sys, user)
}

/// Stage 3b prompt: Master Vector Synthesizer that splices/recombines the winning regions
/// from multiple candidates (or reconstructs winning T2I visual concept regions into crisp pure-vector HTML+SVG).
pub fn build_stage3_master_synthesis_prompts(
    category: &str,
    track: FigureWorkshopTrack,
    figure_brief: &str,
    manuscript_excerpt: &str,
    plan: &PartSelectionPlan,
    candidate_sources: &[(String, String)],
    prior_feedback: Option<&str>,
    width_mm: f64,
    height_mm: f64,
    pack: &FigureExemplarPack,
    asset_catalog: &str,
) -> (String, String) {
    let track_instruction = match track {
        FigureWorkshopTrack::PureVector => {
            "RECOMBINATION MODE (Pure Vector): Splice and harmonize the exact winning panels, motifs, worked examples, and visual hierarchy from the attached candidate previews and HTML+SVG sources according to the PartSelectionPlan into ONE cohesive, balanced, pure-vector HTML+SVG Master Figure (ZERO embedded raster assets)."
        }
        FigureWorkshopTrack::HybridT2iToVector => {
            "VISION-TO-VECTOR RECONSTRUCTION MODE: The attached candidate images are high-imagination visual concepts (T2I drafts). Reconstruct the winning visual layout, macro-stage zoning, spatial composition, visual metaphors, and color hierarchy specified in the PartSelectionPlan into crisp HTML+CSS+inline-SVG with authentic Computer Modern `{{MATH:...}}` and `{{ICON:...}}`, retaining supplied `{{ASSET:<path>}}` visual assets only where they sharpen the scientific story — ZERO typos, editable vector shapes, arrows, and text suitable for both publication PDF and native PowerPoint PPTX."
        }
        FigureWorkshopTrack::HybridVisualAssets => {
            "HYBRID RECOMBINATION MODE: Splice and harmonize the winning panels, motifs, worked examples, and visual hierarchy from the attached candidate previews and HTML+SVG sources according to the PartSelectionPlan into ONE cohesive Master Figure. Keep the structural typography, math, and connectors as crisp vector HTML+CSS+SVG and retain/upgrade the supplied `{{ASSET:<path>}}` visual assets wherever they anchor concrete concepts, examples, or illustrations."
        }
    };
    let sys = format!(
        "You are the Lead Scientific Graphic Designer & Vector Compiler synthesizing the final Master Figure.\n\
         {track_instruction}\n\
         TARGET CANVAS: exact print size {width_mm:.1}mm x {height_mm:.1}mm (`html,body{{margin:0;padding:0;width:{width_mm:.1}mm;height:{height_mm:.1}mm;overflow:hidden;background:#FFFFFF;}}`).\n\
         HARD REQUIREMENTS:\n\
         - Preserve one reading path. Use the {pack_name} palette consistently, keep aligned scales and directly label outcomes. Center each shared horizontal legend over the entire panel group including tick labels, never relative to one axis. Remove redundant frames and duplicate legends instead of shrinking text. Preserve units, uncertainty and provenance; do not fuse an example with a population estimate.\n\
         - Every mathematical symbol/equation MUST use `{{{{MATH:<latex>|<pt>|<hex>}}}}` (zero Unicode subscript hacks or raw ASCII math).\n\
         - Every connector/arrow MUST use SVG `<line>` / `<polyline>` / `<path>` with `marker-end` stopping cleanly at box boundaries (zero floating tips, zero text stabs).\n\
         - Keep every text block <= 20 words, font >= 7.5pt, ZERO `<script>`, ZERO external URLs, ZERO emoji/KPI cards; imagery may only use supplied `{{{{ASSET:<path>}}}}` placeholders or inline SVG.\n\
         - Return ONLY one raw JSON object: {{\"synthesis_summary\": string, \"recombined_regions\": [string], \"html\": string}}.",
        pack_name = pack.display_name,
    );
    let plan_json = serde_json::to_string_pretty(plan).unwrap_or_else(|_| "{}".to_string());
    let style_block = format_exemplar_style_guide(pack, category);
    let mut sources_block = String::new();
    for (cid, src) in candidate_sources {
        if !src.trim().is_empty() {
            let trimmed: String = src.chars().take(12_000).collect();
            sources_block.push_str(&format!(
                "\n--- Candidate {cid} Vector Source ---\n```html\n{trimmed}\n```\n"
            ));
        }
    }
    let repair_block = prior_feedback
        .filter(|s| !s.trim().is_empty())
        .map(|fb| {
            format!("\n=== MANDATORY REVISION FEEDBACK FROM PREVIOUS MASTER ROUND ===\n{fb}\n")
        })
        .unwrap_or_default();
    let asset_block = if asset_catalog.trim().is_empty() {
        String::new()
    } else {
        format!("\n{asset_catalog}\n")
    };
    let user = format!(
        "Figure Category: {cat}\n\
         Figure Goal:\n{figure_brief}\n\n\
         === MULTI-MODEL JURY PART-SELECTION PLAN ===\n{plan_json}\n\
         {repair_block}\n\
         {style_block}\n{asset_block}\n\
         Manuscript Context:\n{manuscript_excerpt}\n\
         {sources_block}",
        cat = normalize_figure_category(Some(category)),
    );
    (sys, user)
}

/// Dual-channel independent visual audit prompts:
/// - Channel 1 (Blind): standalone figure PNG ONLY (zero caption, zero manuscript text)
/// - Channel 2 (Grounded + Exemplar): figure PNG + manuscript excerpt + caption + exemplar PNGs
pub fn build_dual_channel_blind_prompts() -> (String, String) {
    let sys = "You are a strict CCF-A visual clarity & editorial-craft judge running Channel 1: the 15-Second Caption-Free Blind Test.\n\
        You see ONLY the standalone figure. At the supplied scale, state the visible comparison or mechanism in one sentence (`reconstructed_message`). Identify the marks supporting it. If labels merge or the conclusion needs a caption, say what is unreadable and lower comprehension; do not infer missing content. Suggest a specific deletion or realignment before adding labels.\n\
        Score HONESTLY (top CCF-A Best Papers score 8-9; mediocre/cluttered/boxy AI diagrams score 4-6):\n\
        1. `blind_comprehension_10` (1..=10): Can a domain expert reconstruct the core mechanism, visual comparison, and headline takeaway within 15 seconds without reading the caption?\n\
        2. `aesthetic_craft_10` (1..=10): Does the figure exhibit top-venue Best-Paper editorial restraint, balanced whitespace, bespoke structure-matched layout, crisp LaTeX math/typography, proper arrow anchoring, and zero AI-slop? HARD-PENALIZE (score <= 5.5) any cookie-cutter 3-column Tailwind SaaS card wall (pink/yellow cards | 3 stacked boxes with floating arrows | sparse right bar strip), prose-sentence rectangles (>15 words per flow box), bright rounded stat pill badges, alert emojis, neon primary matplotlib colors (#2563EB/#7C3AED/#E11D48/#7FFFD4), wasted side margins around cramped panels, brackets touching digits, boxed callout arrows crossing curves, legends covering data, a visibly off-center shared horizontal legend (compare the midpoint from first swatch to last label with the full panel group including tick labels, not the first axis; exempt local and side legends), or raw ASCII/Unicode math (`R_net`, `(+/- SE)`, `b=0.00`)!\n\
        Return ONLY raw JSON:\n\
        {\"reconstructed_message\": string, \"blind_comprehension_10\": number, \"aesthetic_craft_10\": number, \"visual_defects\": [string], \"actionable_fixes\": [string]}"
        .to_string();
    let user =
        "Inspect this caption-free academic figure carefully and return your strict JSON audit."
            .to_string();
    (sys, user)
}

pub fn build_dual_channel_grounded_prompts(
    category: &str,
    figure_label: Option<&str>,
    caption_text: &str,
    manuscript_excerpt: &str,
    pack: &FigureExemplarPack,
    attached_exemplar_labels: &[String],
) -> (String, String) {
    let sys = format!(
        "You are a strict CCF-A Area Chair running Channel 2: Paper-Grounded Scientific Faithfulness & Exemplar Visual Parity Audit.\n\
         The FIRST attached image is the candidate manuscript figure ({flabel}). Any subsequent attached images are reference visual exemplars from {} ({refs}).\n\
         Score HONESTLY (do NOT inflate):\n\
         1. `scientific_faithfulness_10` (1..=10): Does every box, arrow, stage, symbol, equation, and number match the manuscript text and caption faithfully with ZERO hallucinated components, swapped labels, or contradicting numbers?\n\
         2. `exemplar_alignment_10` (1..=10): Compared directly side-by-side against the reference exemplars and visual grammar below, does this figure achieve top-tier NeurIPS/ACL/ICML visual storytelling, modular hierarchy, concrete worked intuition, and print-ready polish?\n\
         Check shared horizontal legends against the full panel group, not one axis. Report visible left or right drift in `visual_defects` with a centering fix.\n\
         3. `factual_mismatches`: List ONLY genuine, direct numerical or factual contradictions (e.g. wrong values, swapped curves/bars, invented arms absent from the paper, or inverted causal claims). Return `[]` when no direct contradiction exists. NEVER put confirmation/praise statements (\"all values match...\"), caption-only extras that are intentionally shown in tables rather than the plot, or minor notation/abbreviation/styling preferences into `factual_mismatches` — report visual/notational polish items under `visual_defects` or `actionable_fixes` instead.\n\
         Return ONLY raw JSON:\n\
         {{\"scientific_faithfulness_10\": number, \"exemplar_alignment_10\": number, \"factual_mismatches\": [string], \"visual_defects\": [string], \"actionable_fixes\": [string]}}",
        pack.author,
        flabel = figure_label.unwrap_or("figure"),
        refs = if attached_exemplar_labels.is_empty() {
            "style grammar".to_string()
        } else {
            attached_exemplar_labels.join(", ")
        },
    );
    let style_block = format_exemplar_style_guide(pack, category);
    let user = format!(
        "Figure Category: {cat}\n\
         Figure Caption:\n{caption_text}\n\n\
         {style_block}\n\
         Relevant Manuscript Excerpt:\n{manuscript_excerpt}",
        cat = normalize_figure_category(Some(category)),
    );
    (sys, user)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparative_jury_selects_best_parts_across_different_candidates() {
        let valid = vec!["c1".to_string(), "c2".to_string()];
        let ballots = vec![
            ComparativeJuryBallot {
                judge_model: "model-a".to_string(),
                creator_family: "anthropic".to_string(),
                vision_inspected: true,
                candidate_scores: vec![
                    CandidateCriticScore {
                        candidate_id: "c1".to_string(),
                        scientific_faithfulness_10: 8.5,
                        blind_comprehension_10: 7.5,
                        exemplar_aesthetics_10: 7.0,
                        worked_example_intuition_10: 6.5,
                        spatial_typography_10: 8.0,
                        strongest_part: "center pipeline".to_string(),
                        weakest_part: "left example".to_string(),
                    },
                    CandidateCriticScore {
                        candidate_id: "c2".to_string(),
                        scientific_faithfulness_10: 8.0,
                        blind_comprehension_10: 8.5,
                        exemplar_aesthetics_10: 7.8,
                        worked_example_intuition_10: 9.0,
                        spatial_typography_10: 7.5,
                        strongest_part: "left worked contrast".to_string(),
                        weakest_part: "arrow density".to_string(),
                    },
                ],
                region_votes: vec![
                    RegionVote {
                        region: "left_problem".to_string(),
                        winning_candidate_id: "c2".to_string(),
                        rationale: "clearest concrete trace".to_string(),
                        keep_elements: vec!["failure vs proposed trace".to_string()],
                        required_fixes: vec!["shorten subtitle".to_string()],
                    },
                    RegionVote {
                        region: "center_architecture".to_string(),
                        winning_candidate_id: "c1".to_string(),
                        rationale: "cleanest 3-stage zoning".to_string(),
                        keep_elements: vec!["morandi stage containers".to_string()],
                        required_fixes: vec![],
                    },
                ],
                overall_synthesis_guidance: "Combine c2 left with c1 center.".to_string(),
            },
            ComparativeJuryBallot {
                judge_model: "model-b".to_string(),
                creator_family: "google".to_string(),
                vision_inspected: true,
                candidate_scores: vec![
                    CandidateCriticScore {
                        candidate_id: "c1".to_string(),
                        scientific_faithfulness_10: 8.2,
                        blind_comprehension_10: 7.4,
                        exemplar_aesthetics_10: 7.6,
                        worked_example_intuition_10: 6.8,
                        spatial_typography_10: 8.1,
                        strongest_part: "pipeline".to_string(),
                        weakest_part: "example".to_string(),
                    },
                    CandidateCriticScore {
                        candidate_id: "c2".to_string(),
                        scientific_faithfulness_10: 8.1,
                        blind_comprehension_10: 8.4,
                        exemplar_aesthetics_10: 8.0,
                        worked_example_intuition_10: 8.8,
                        spatial_typography_10: 7.7,
                        strongest_part: "worked contrast".to_string(),
                        weakest_part: "right panel".to_string(),
                    },
                ],
                region_votes: vec![
                    RegionVote {
                        region: "left_problem".to_string(),
                        winning_candidate_id: "c2".to_string(),
                        rationale: "instant 15s clarity".to_string(),
                        keep_elements: vec!["worked trace".to_string()],
                        required_fixes: vec![],
                    },
                    RegionVote {
                        region: "center_architecture".to_string(),
                        winning_candidate_id: "c1".to_string(),
                        rationale: "unambiguous arrows".to_string(),
                        keep_elements: vec!["orthogonal connectors".to_string()],
                        required_fixes: vec![],
                    },
                ],
                overall_synthesis_guidance: "Unify font sizes at 8pt.".to_string(),
            },
        ];

        let mut more = valid.clone();
        more.push("c3".into());
        assert!(aggregate_comparative_jury(&ballots, &more).is_none());
        let mut mixed = ballots.clone();
        mixed[0].candidate_scores[0].spatial_typography_10 = f64::NAN;
        let one = aggregate_comparative_jury(&mixed, &valid).unwrap();
        assert_eq!(one.judge_count, 1);
        assert!(one.region_directives.iter().all(|d| d.vote_count == 1));
        let plan = aggregate_comparative_jury(&ballots, &valid).expect("plan");
        assert_eq!(plan.distinct_vision_families, 2);
        assert_eq!(plan.base_candidate_id, "c2");
        let left = plan
            .region_directives
            .iter()
            .find(|d| d.region == "left_problem")
            .expect("left directive");
        assert_eq!(left.source_candidate_id, "c2");
        assert_eq!(left.vote_count, 2);
        let center = plan
            .region_directives
            .iter()
            .find(|d| d.region == "center_architecture")
            .expect("center directive");
        assert_eq!(center.source_candidate_id, "c1");
        assert_eq!(center.vote_count, 2);
    }

    #[test]
    fn dual_channel_consensus_blocks_low_aesthetics_even_when_blind_is_high() {
        let judges = vec![
            DualChannelJudgeVerdict {
                judge_model: "v1".to_string(),
                creator_family: "google".to_string(),
                vision_inspected: true,
                blind_comprehension_10: 8.5,
                aesthetic_craft_10: 5.5,
                scientific_faithfulness_10: 8.5,
                exemplar_alignment_10: 6.0,
                reconstructed_message: "ok".to_string(),
                factual_mismatches: Vec::new(),
                visual_defects: vec!["boxy clutter".to_string()],
                actionable_fixes: vec!["add breathing room".to_string()],
            },
            DualChannelJudgeVerdict {
                judge_model: "v2".to_string(),
                creator_family: "openai".to_string(),
                vision_inspected: true,
                blind_comprehension_10: 8.0,
                aesthetic_craft_10: 6.0,
                scientific_faithfulness_10: 8.2,
                exemplar_alignment_10: 6.2,
                reconstructed_message: "ok".to_string(),
                factual_mismatches: Vec::new(),
                visual_defects: Vec::new(),
                actionable_fixes: Vec::new(),
            },
        ];
        let consensus = evaluate_dual_channel_visual_consensus(judges, true);
        assert!(!consensus.passed);
        assert!(consensus.unbiased_multi_model);
        assert!(consensus
            .blocking_reasons
            .iter()
            .any(|r| r.contains("aesthetic_craft_low")));
        assert!(consensus
            .blocking_reasons
            .iter()
            .any(|r| r.contains("exemplar_alignment_low")));
    }

    #[test]
    fn smallest_mechanism_pool_includes_a_paired_trace_and_formal_alternative() {
        let pair = divergent_strategies_for_category("mechanism_explainer", 2);
        assert_eq!(pair[0].id, "s1_paired_trace");
        assert_eq!(pair[1].id, "s2_dual_panel_math_and_geometry");
    }

    #[test]
    fn monotonic_improvement_rejects_regression() {
        let good = DualChannelVisualConsensus {
            passed: true,
            unbiased_multi_model: true,
            judge_count: 2,
            distinct_vision_families: 2,
            mean_blind_comprehension_10: 8.2,
            mean_aesthetic_craft_10: 8.1,
            mean_scientific_faithfulness_10: 8.5,
            mean_exemplar_alignment_10: 8.0,
            composite_10: 8.23,
            blocking_reasons: Vec::new(),
            prioritized_fixes: Vec::new(),
            judges: Vec::new(),
        };
        // A prettier revision that loses the main comparison is not an improvement.
        let less_clear = DualChannelVisualConsensus {
            mean_blind_comprehension_10: 7.1,
            mean_aesthetic_craft_10: 9.9,
            composite_10: 8.40,
            ..good.clone()
        };
        assert!(!is_monotonic_figure_improvement(
            true,
            Some(&good),
            true,
            Some(&less_clear)
        ));
        let less_faithful = DualChannelVisualConsensus {
            mean_scientific_faithfulness_10: 7.9,
            composite_10: 8.8,
            ..good.clone()
        };
        assert!(!is_monotonic_figure_improvement(
            true,
            Some(&good),
            true,
            Some(&less_faithful)
        ));
        let worse = DualChannelVisualConsensus {
            composite_10: 7.4,
            ..good.clone()
        };
        assert!(!is_monotonic_figure_improvement(
            true,
            Some(&good),
            true,
            Some(&worse)
        ));
        assert!(!is_monotonic_figure_improvement(
            true,
            Some(&good),
            false,
            Some(&good)
        ));
        let better = DualChannelVisualConsensus {
            composite_10: 8.75,
            ..good.clone()
        };
        assert!(is_monotonic_figure_improvement(
            true,
            Some(&good),
            true,
            Some(&better)
        ));
    }

    #[test]
    fn dual_channel_consensus_deduplicates_prefixed_factual_and_visual_fixes() {
        let mk_judge = |model: &str, family: &str| DualChannelJudgeVerdict {
            judge_model: model.into(),
            creator_family: family.into(),
            vision_inspected: true,
            blind_comprehension_10: 8.5,
            aesthetic_craft_10: 8.5,
            scientific_faithfulness_10: 8.5,
            exemplar_alignment_10: 8.5,
            reconstructed_message: "Clear".into(),
            factual_mismatches: vec!["Number 82.1% mismatches table 81.9%".into()],
            visual_defects: vec!["Legend overlaps right axis".into()],
            actionable_fixes: vec!["Increase legend top margin".into()],
        };
        let consensus = evaluate_dual_channel_visual_consensus(
            vec![
                mk_judge("gpt-5", "openai"),
                mk_judge("claude-4", "anthropic"),
            ],
            true,
        );
        assert_eq!(
            consensus
                .prioritized_fixes
                .iter()
                .filter(|f| f.starts_with("[FACTUAL]"))
                .count(),
            1,
            "duplicate [FACTUAL] fixes must be deduplicated: {:?}",
            consensus.prioritized_fixes
        );
        assert_eq!(
            consensus
                .prioritized_fixes
                .iter()
                .filter(|f| f.starts_with("[VISUAL]"))
                .count(),
            1,
            "duplicate [VISUAL] fixes must be deduplicated: {:?}",
            consensus.prioritized_fixes
        );
        assert_eq!(consensus.prioritized_fixes.len(), 3);
    }
}
