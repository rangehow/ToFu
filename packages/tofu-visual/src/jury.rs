//! Domain-parametric Dual-Channel Visual Jury, Monotonic Convergence Gate, and
//! Slide Visual Audit / Divergent Authoring Prompt Builders.
//!
//! Unifies the visual acceptance mechanics of both academic paper figures and
//! widescreen slide decks under one explicit policy-driven consensus engine.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

use crate::exemplars::{format_slide_exemplar_guide, slide_visual_jury_bars, SlideExemplarPack};

/// Explicit quality bars passed to the domain-parametric visual jury evaluator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualJuryPolicy {
    pub domain: String,
    pub min_blind_comprehension_10: f64,
    pub min_aesthetic_craft_10: f64,
    pub min_faithfulness_10: f64,
    pub min_exemplar_alignment_10: f64,
    pub min_independent_vision_families: usize,
    pub require_multi_family: bool,
}

impl VisualJuryPolicy {
    pub fn for_slides(require_multi_family: bool) -> Self {
        let bars = slide_visual_jury_bars();
        Self {
            domain: "slides".into(),
            min_blind_comprehension_10: bars.min_blind_comprehension_10,
            min_aesthetic_craft_10: bars.min_aesthetic_craft_10,
            min_faithfulness_10: bars.min_evidence_faithfulness_10,
            min_exemplar_alignment_10: bars.min_exemplar_alignment_10,
            min_independent_vision_families: bars.min_independent_vision_families,
            require_multi_family,
        }
    }
}

/// One independent vision judge's verdict across blind + grounded channels.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualJudgeVerdict {
    pub judge_model: String,
    pub creator_family: String,
    pub vision_inspected: bool,
    pub blind_comprehension_10: f64,
    pub aesthetic_craft_10: f64,
    pub faithfulness_10: f64,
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

/// Aggregated multi-model visual jury consensus.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualConsensus {
    pub domain: String,
    pub passed: bool,
    pub unbiased_multi_model: bool,
    pub judge_count: usize,
    pub distinct_vision_families: usize,
    pub mean_blind_comprehension_10: f64,
    pub mean_aesthetic_craft_10: f64,
    pub mean_faithfulness_10: f64,
    pub mean_exemplar_alignment_10: f64,
    pub composite_10: f64,
    pub blocking_reasons: Vec<String>,
    pub prioritized_fixes: Vec<String>,
    pub judges: Vec<VisualJudgeVerdict>,
}

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

/// Evaluate independent judge verdicts against an explicit [`VisualJuryPolicy`].
pub fn evaluate_visual_consensus(
    judges: Vec<VisualJudgeVerdict>,
    policy: &VisualJuryPolicy,
) -> VisualConsensus {
    let valid: Vec<VisualJudgeVerdict> =
        judges.into_iter().filter(|j| j.vision_inspected).collect();
    if valid.is_empty() {
        return VisualConsensus {
            domain: policy.domain.clone(),
            passed: false,
            unbiased_multi_model: false,
            judge_count: 0,
            distinct_vision_families: 0,
            mean_blind_comprehension_10: 0.0,
            mean_aesthetic_craft_10: 0.0,
            mean_faithfulness_10: 0.0,
            mean_exemplar_alignment_10: 0.0,
            composite_10: 0.0,
            blocking_reasons: vec![format!(
                "{}_visual_audit.no_vision_judge: zero vision-capable judges inspected the visual artifact",
                policy.domain
            )],
            prioritized_fixes: Vec::new(),
            judges: Vec::new(),
        };
    }

    let n = valid.len() as f64;
    let families: BTreeSet<String> = valid
        .iter()
        .map(|j| j.creator_family.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let mean_blind = round2(
        valid
            .iter()
            .map(|j| j.blind_comprehension_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let mean_aes = round2(
        valid
            .iter()
            .map(|j| j.aesthetic_craft_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let mean_faith = round2(
        valid
            .iter()
            .map(|j| j.faithfulness_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let mean_exemp = round2(
        valid
            .iter()
            .map(|j| j.exemplar_alignment_10.clamp(1.0, 10.0))
            .sum::<f64>()
            / n,
    );
    let composite =
        round2(0.25 * mean_blind + 0.25 * mean_aes + 0.30 * mean_faith + 0.20 * mean_exemp);

    let mut blocking_reasons = Vec::new();
    let unbiased_multi_model = families.len() >= policy.min_independent_vision_families;
    if policy.require_multi_family && !unbiased_multi_model {
        blocking_reasons.push(format!(
            "{}_visual_audit.insufficient_vision_diversity: {} distinct vision families (required >= {})",
            policy.domain,
            families.len(),
            policy.min_independent_vision_families
        ));
    }
    if mean_blind < policy.min_blind_comprehension_10 {
        blocking_reasons.push(format!(
            "{}_visual_audit.blind_comprehension_low: mean {:.2}/10 < {:.1}/10",
            policy.domain, mean_blind, policy.min_blind_comprehension_10
        ));
    }
    if mean_aes < policy.min_aesthetic_craft_10 {
        blocking_reasons.push(format!(
            "{}_visual_audit.aesthetic_craft_low: mean {:.2}/10 < {:.1}/10",
            policy.domain, mean_aes, policy.min_aesthetic_craft_10
        ));
    }
    if mean_faith < policy.min_faithfulness_10 {
        blocking_reasons.push(format!(
            "{}_visual_audit.faithfulness_low: mean {:.2}/10 < {:.1}/10",
            policy.domain, mean_faith, policy.min_faithfulness_10
        ));
    }
    if mean_exemp < policy.min_exemplar_alignment_10 {
        blocking_reasons.push(format!(
            "{}_visual_audit.exemplar_alignment_low: mean {:.2}/10 < {:.1}/10",
            policy.domain, mean_exemp, policy.min_exemplar_alignment_10
        ));
    }

    let mismatch_judges = valid
        .iter()
        .filter(|j| !j.factual_mismatches.is_empty())
        .count();
    if mismatch_judges > 0 && mismatch_judges * 2 >= valid.len() {
        blocking_reasons.push(format!(
            "{}_visual_audit.factual_mismatch: {}/{} judges flagged source-to-visual contradictions",
            policy.domain,
            mismatch_judges,
            valid.len()
        ));
    }

    let mut prioritized_fixes = Vec::new();
    for j in &valid {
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

    VisualConsensus {
        domain: policy.domain.clone(),
        passed: blocking_reasons.is_empty(),
        unbiased_multi_model,
        judge_count: valid.len(),
        distinct_vision_families: families.len(),
        mean_blind_comprehension_10: mean_blind,
        mean_aesthetic_craft_10: mean_aes,
        mean_faithfulness_10: mean_faith,
        mean_exemplar_alignment_10: mean_exemp,
        composite_10: composite,
        blocking_reasons,
        prioritized_fixes,
        judges: valid,
    }
}

/// Strict monotonic convergence check shared by both paper figures and slide workshops:
/// deterministic layout/grounding clearance comes first, then visual acceptance, and
/// polish can never trade away comprehension or faithfulness.
pub fn is_monotonic_visual_improvement(
    prev_det_ok: bool,
    prev_consensus: Option<&VisualConsensus>,
    next_det_ok: bool,
    next_consensus: Option<&VisualConsensus>,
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
                || n.mean_faithfulness_10 < p.mean_faithfulness_10
            {
                return false;
            }
            n.composite_10 > p.composite_10 + 0.05
                || (n.composite_10 >= p.composite_10 - 0.05
                    && n.blocking_reasons.len() < p.blocking_reasons.len())
        }
    }
}

/// Build Dual-Channel Visual Audit prompts for a slide deck contact sheet or flagship slide.
pub fn build_slide_dual_channel_prompts(
    deck_title: &str,
    evidence_summary: &str,
    pack: &SlideExemplarPack,
    page_focus: Option<usize>,
) -> ((String, String), (String, String)) {
    let scope = match page_focus {
        Some(p) => format!("Slide {p} of presentation \"{deck_title}\""),
        None => format!("Full slide deck contact sheet for \"{deck_title}\""),
    };
    let blind_sys = "You are a strict executive presentation & visual design critic running Channel 1: the 5-Second Blind Readability & Craft Test.\n\
        Inspect ONLY the rendered slide image(s) at face value.\n\
        Score HONESTLY (1..=10; keynote-grade editorial decks score 8-9; generic template card walls, crowded text boxes, broken CJK wraps, or low-contrast labels score 4-6):\n\
        1. `blind_comprehension_10`: Can an audience member grasp the core claim, visual anchor, and narrative arc within 5 seconds per slide?\n\
        2. `aesthetic_craft_10`: Evaluate visual rhythm, layout diversity across pages, 30-45% breathing room, WCAG contrast, crisp typography/math, and zero AI-slop card clutter.\n\
        Return ONLY raw JSON:\n\
        {\"reconstructed_message\": string, \"blind_comprehension_10\": number, \"aesthetic_craft_10\": number, \"visual_defects\": [string], \"actionable_fixes\": [string]}".to_string();
    let blind_user =
        format!("Inspect {scope} carefully and return your strict JSON Channel-1 visual audit.");

    let style_block = format_slide_exemplar_guide(pack);
    let grounded_sys = "You are a senior presentation editor running Channel 2: Evidence Faithfulness & Exemplar Parity Audit.\n\
        Compare the rendered slide image(s) directly against the authoritative source material and exemplar grammar below.\n\
        Score HONESTLY (1..=10):\n\
        1. `faithfulness_10`: Do all visible headlines, metrics, comparisons, baselines, and attributions match the source evidence with ZERO invented numbers or exaggerated causal claims?\n\
        2. `exemplar_alignment_10`: Does the deck match the target exemplar grammar (conclusion-first titles, one focal visual mass, varied layout archetypes, bespoke diagrams/charts over bullet walls)?\n\
        3. `factual_mismatches`: List ONLY genuine direct numerical or factual contradictions (return `[]` when none exist).\n\
        Return ONLY raw JSON:\n\
        {\"faithfulness_10\": number, \"exemplar_alignment_10\": number, \"factual_mismatches\": [string], \"visual_defects\": [string], \"actionable_fixes\": [string]}".to_string();
    let grounded_user = format!(
        "Target: {scope}\n\n{style_block}\n\nAuthoritative Source Evidence:\n{evidence_summary}"
    );
    ((blind_sys, blind_user), (grounded_sys, grounded_user))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slide_consensus_and_monotonic_gate_work_consistently() {
        let policy = VisualJuryPolicy::for_slides(true);
        let base = evaluate_visual_consensus(
            vec![
                VisualJudgeVerdict {
                    judge_model: "m1".into(),
                    creator_family: "anthropic".into(),
                    vision_inspected: true,
                    blind_comprehension_10: 7.5,
                    aesthetic_craft_10: 6.0,
                    faithfulness_10: 8.5,
                    exemplar_alignment_10: 6.5,
                    reconstructed_message: "Clear claim".into(),
                    factual_mismatches: Vec::new(),
                    visual_defects: vec!["repetitive card grid".into()],
                    actionable_fixes: vec!["convert slide 3 to html_diagram".into()],
                },
                VisualJudgeVerdict {
                    judge_model: "m2".into(),
                    creator_family: "google".into(),
                    vision_inspected: true,
                    blind_comprehension_10: 7.8,
                    aesthetic_craft_10: 6.4,
                    faithfulness_10: 8.4,
                    exemplar_alignment_10: 6.8,
                    reconstructed_message: "Clear claim".into(),
                    factual_mismatches: Vec::new(),
                    visual_defects: Vec::new(),
                    actionable_fixes: Vec::new(),
                },
            ],
            &policy,
        );
        assert!(!base.passed);
        assert!(base.unbiased_multi_model);

        let improved = evaluate_visual_consensus(
            vec![
                VisualJudgeVerdict {
                    judge_model: "m1".into(),
                    creator_family: "anthropic".into(),
                    vision_inspected: true,
                    blind_comprehension_10: 8.4,
                    aesthetic_craft_10: 8.2,
                    faithfulness_10: 8.8,
                    exemplar_alignment_10: 8.1,
                    reconstructed_message: "Clear claim".into(),
                    factual_mismatches: Vec::new(),
                    visual_defects: Vec::new(),
                    actionable_fixes: Vec::new(),
                },
                VisualJudgeVerdict {
                    judge_model: "m2".into(),
                    creator_family: "google".into(),
                    vision_inspected: true,
                    blind_comprehension_10: 8.3,
                    aesthetic_craft_10: 8.0,
                    faithfulness_10: 8.6,
                    exemplar_alignment_10: 8.0,
                    reconstructed_message: "Clear claim".into(),
                    factual_mismatches: Vec::new(),
                    visual_defects: Vec::new(),
                    actionable_fixes: Vec::new(),
                },
            ],
            &policy,
        );
        assert!(improved.passed);
        assert!(is_monotonic_visual_improvement(
            true,
            Some(&base),
            true,
            Some(&improved)
        ));
        assert!(!is_monotonic_visual_improvement(
            true,
            Some(&improved),
            true,
            Some(&base)
        ));
    }

    #[test]
    fn deduplicates_prefixed_factual_and_visual_fixes_across_judges() {
        let policy = VisualJuryPolicy::for_slides(false);
        let verdict = VisualJudgeVerdict {
            judge_model: "m1".into(),
            creator_family: "anthropic".into(),
            vision_inspected: true,
            blind_comprehension_10: 7.0,
            aesthetic_craft_10: 7.0,
            faithfulness_10: 7.0,
            exemplar_alignment_10: 7.0,
            reconstructed_message: String::new(),
            factual_mismatches: vec!["78.2% vs 72.8%".into()],
            visual_defects: vec!["overlapping axis labels".into()],
            actionable_fixes: vec!["widen left gutter".into()],
        };
        let mut second = verdict.clone();
        second.judge_model = "m2".into();
        let consensus = evaluate_visual_consensus(vec![verdict, second], &policy);
        assert_eq!(
            consensus.prioritized_fixes,
            vec![
                "[FACTUAL] 78.2% vs 72.8%",
                "[VISUAL] overlapping axis labels",
                "widen left gutter",
            ]
        );
    }
}
