//! Single-authority consumer for `contracts/slide_exemplar_pack_v1.json`.
//!
//! Mirrors `tofu-research::research::figure_exemplars` so slide decks share the
//! exact same machine-readable aesthetic exemplar pack & dual-channel visual
//! jury bar architecture as academic paper figures.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::OnceLock;

pub const SLIDE_EXEMPLAR_PACK_SCHEMA: &str = "tofu.slides.exemplar_pack/v1";
pub const DEFAULT_SLIDE_EXEMPLAR_PACK_ID: &str = "executive_editorial";

const SHIPPED_SLIDE_EXEMPLAR_RAW: &str =
    include_str!("../../../contracts/slide_exemplar_pack_v1.json");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlideVisualJuryBars {
    pub basis: String,
    pub min_blind_comprehension_10: f64,
    pub min_aesthetic_craft_10: f64,
    pub min_evidence_faithfulness_10: f64,
    pub min_exemplar_alignment_10: f64,
    pub min_independent_vision_families: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlideVisualGrammar {
    pub headline_and_hierarchy: String,
    pub spatial_composition: String,
    pub semantic_accent_discipline: String,
    pub visual_diagrams_and_data: String,
    pub typography_and_math: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlideExemplarPack {
    pub id: String,
    pub display_name: String,
    pub audience: String,
    pub summary: String,
    pub visual_grammar: SlideVisualGrammar,
    pub recommended_theme_presets: Vec<String>,
    pub anti_patterns: Vec<String>,
}

fn parsed_contract() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::from_str(SHIPPED_SLIDE_EXEMPLAR_RAW).unwrap_or_else(|_| Value::Null)
    })
}

/// Return the empirically anchored slide dual-channel visual jury bars.
pub fn slide_visual_jury_bars() -> SlideVisualJuryBars {
    serde_json::from_value(parsed_contract()["visual_jury_bars"].clone()).unwrap_or(
        SlideVisualJuryBars {
            basis: "Default 16:9 widescreen legibility & faithfulness bars".into(),
            min_blind_comprehension_10: 7.0,
            min_aesthetic_craft_10: 7.0,
            min_evidence_faithfulness_10: 7.5,
            min_exemplar_alignment_10: 7.0,
            min_independent_vision_families: 2,
        },
    )
}

/// Return all shipped slide exemplar packs.
pub fn shipped_slide_packs() -> Vec<SlideExemplarPack> {
    serde_json::from_value(parsed_contract()["packs"].clone()).unwrap_or_default()
}

/// Resolve a slide exemplar pack by ID (or infer from scenario/audience keywords).
pub fn resolve_slide_exemplar_pack(
    pack_id: Option<&str>,
    scenario_hint: Option<&str>,
) -> SlideExemplarPack {
    let packs = shipped_slide_packs();
    if let Some(id) = pack_id.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(found) = packs.iter().find(|p| p.id.eq_ignore_ascii_case(id)) {
            return found.clone();
        }
    }
    let hint = scenario_hint.unwrap_or("").to_ascii_lowercase();
    let inferred = if hint.contains("academic")
        || hint.contains("paper")
        || hint.contains("research")
        || hint.contains("conference")
        || hint.contains("thesis")
    {
        "academic_keynote"
    } else if hint.contains("tech")
        || hint.contains("engineer")
        || hint.contains("architect")
        || hint.contains("system")
    {
        "technical_architecture"
    } else {
        DEFAULT_SLIDE_EXEMPLAR_PACK_ID
    };
    packs
        .iter()
        .find(|p| p.id == inferred)
        .or_else(|| packs.first())
        .cloned()
        .unwrap_or_else(|| SlideExemplarPack {
            id: DEFAULT_SLIDE_EXEMPLAR_PACK_ID.into(),
            display_name: "Executive Editorial".into(),
            audience: "General".into(),
            summary: "Conclusion-first headlines with crisp visual hierarchy.".into(),
            visual_grammar: SlideVisualGrammar {
                headline_and_hierarchy: "Conclusion-first headlines.".into(),
                spatial_composition: "One focal anchor per slide.".into(),
                semantic_accent_discipline: "Restrained primary + accent.".into(),
                visual_diagrams_and_data: "Native charts, tables, and vector diagrams.".into(),
                typography_and_math: "Authentic math and clean CJK breaks.".into(),
            },
            recommended_theme_presets: vec!["editorial_ink".into()],
            anti_patterns: Vec::new(),
        })
}

/// Format an actionable visual grammar prompt block for slide authors and critics.
pub fn format_slide_exemplar_guide(pack: &SlideExemplarPack) -> String {
    let mut out = format!(
        "=== SLIDE VISUAL EXEMPLAR ANCHOR: {} (Audience: {}) ===\n{}\n\
         - Headline & Hierarchy: {}\n\
         - Spatial Composition: {}\n\
         - Semantic Accent Discipline: {}\n\
         - Visual Diagrams & Data: {}\n\
         - Typography & Math: {}\n\
         - Recommended Themes: {}\n",
        pack.display_name,
        pack.audience,
        pack.summary,
        pack.visual_grammar.headline_and_hierarchy,
        pack.visual_grammar.spatial_composition,
        pack.visual_grammar.semantic_accent_discipline,
        pack.visual_grammar.visual_diagrams_and_data,
        pack.visual_grammar.typography_and_math,
        pack.recommended_theme_presets.join(", "),
    );
    if !pack.anti_patterns.is_empty() {
        out.push_str("- Strictly Forbidden Anti-Patterns:\n");
        for ap in &pack.anti_patterns {
            out.push_str(&format!("  * {ap}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_all_three_shipped_slide_exemplar_packs_and_bars() {
        let packs = shipped_slide_packs();
        assert_eq!(packs.len(), 3);
        let academic = resolve_slide_exemplar_pack(None, Some("academic-research conference"));
        assert_eq!(academic.id, "academic_keynote");
        let tech = resolve_slide_exemplar_pack(None, Some("tech-engineering system"));
        assert_eq!(tech.id, "technical_architecture");
        let exec = resolve_slide_exemplar_pack(None, Some("business-plan"));
        assert_eq!(exec.id, "executive_editorial");
        let bars = slide_visual_jury_bars();
        assert!(bars.min_blind_comprehension_10 >= 7.0);
        assert!(bars.min_evidence_faithfulness_10 >= 7.5);
        assert!(bars.min_independent_vision_families >= 2);
    }
}
