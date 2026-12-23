//! Single-authority consumer for `contracts/paper_figure_exemplar_pack_v1.json`.
//!
//! Provides versioned visual-aesthetic exemplar packs (defaulting to Qiguang Chen's
//! first-author ACL/NeurIPS/survey visual grammar) plus extensible project-level
//! custom packs (custom arXiv IDs, custom local reference PNG paths, and style notes)
//! and empirical dual-channel Visual Jury quality bars.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::OnceLock;

pub const FIGURE_EXEMPLAR_PACK_SCHEMA: &str = "tofu.paper.figure_exemplar_pack/v1";
pub const DEFAULT_EXEMPLAR_PACK_ID: &str = "qiguang_plus_ccfa_best";

const SHIPPED_EXEMPLAR_PACK_RAW: &str =
    include_str!("../../../../contracts/paper_figure_exemplar_pack_v1.json");

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualJuryBars {
    pub basis: String,
    pub min_blind_comprehension_10: f64,
    pub min_aesthetic_craft_10: f64,
    pub min_scientific_faithfulness_10: f64,
    pub min_exemplar_alignment_10: f64,
    pub min_independent_vision_families: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExemplarVisualGrammar {
    pub macro_stage_zoning: String,
    pub worked_example_anchoring: String,
    pub semantic_accent_discipline: String,
    pub flow_and_connector_grammar: String,
    pub typography_and_math: String,
    pub iconography_and_density: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExemplarPaperUrls {
    pub arxiv_abs: String,
    pub arxiv_pdf: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExemplarReferencePaper {
    pub arxiv_id: String,
    pub title: String,
    pub venue: String,
    pub award: String,
    pub first_author: String,
    pub urls: ExemplarPaperUrls,
    pub categories: Vec<String>,
    pub reference_pages: Vec<u32>,
    pub visual_signature: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FigureExemplarPack {
    pub id: String,
    pub display_name: String,
    pub author: String,
    pub affiliation: String,
    pub summary: String,
    pub visual_grammar: ExemplarVisualGrammar,
    pub palette_tokens: BTreeMap<String, String>,
    pub anti_patterns: Vec<String>,
    pub papers: Vec<ExemplarReferencePaper>,
}

/// Optional project-level customization layered on top of (or overriding) a built-in pack.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CustomExemplarOverride {
    #[serde(default)]
    pub pack_id: Option<String>,
    #[serde(default)]
    pub custom_author: Option<String>,
    #[serde(default)]
    pub custom_arxiv_ids: Vec<String>,
    #[serde(default)]
    pub custom_reference_pages: Vec<u32>,
    #[serde(default)]
    pub custom_style_notes: Option<String>,
    #[serde(default)]
    pub custom_reference_images: Vec<String>,
}

/// Return the parsed shipped `contracts/paper_figure_exemplar_pack_v1.json` contract.
pub fn shipped_exemplar_pack_contract() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::from_str(SHIPPED_EXEMPLAR_PACK_RAW)
            .expect("contracts/paper_figure_exemplar_pack_v1.json must be valid JSON")
    })
}

/// Return the empirically anchored dual-channel visual jury quality bars.
pub fn visual_jury_bars() -> &'static VisualJuryBars {
    static CACHE: OnceLock<VisualJuryBars> = OnceLock::new();
    CACHE.get_or_init(|| {
        let c = shipped_exemplar_pack_contract();
        serde_json::from_value(c["visual_jury_bars"].clone())
            .expect("visual_jury_bars must deserialize cleanly")
    })
}

/// Return all shipped visual exemplar packs.
pub fn shipped_packs() -> &'static [FigureExemplarPack] {
    static CACHE: OnceLock<Vec<FigureExemplarPack>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let c = shipped_exemplar_pack_contract();
        serde_json::from_value(c["packs"].clone()).expect("packs must deserialize cleanly")
    })
}

/// Normalize figure category aliases to the canonical 4-category vocabulary.
pub fn normalize_figure_category(raw: Option<&str>) -> &'static str {
    match raw
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .replace('-', "_")
        .as_str()
    {
        "problem" | "problem_story" | "motivation" | "concept_hero" | "hero" | "teaser" => {
            "problem_story"
        }
        "mechanism" | "mechanism_explainer" | "explainer" | "theory" | "intuition" => {
            "mechanism_explainer"
        }
        "method"
        | "method_architecture"
        | "architecture"
        | "framework"
        | "pipeline"
        | "overview"
        | "method_diagram" => "method_architecture",
        "result" | "result_chart" | "results" | "experiment" | "experiments" | "plot" | "chart" => {
            "result_chart"
        }
        _ => "method_architecture",
    }
}

/// Resolve an exemplar pack by ID (defaulting to `qiguang_plus_ccfa_best`, with
/// `qiguang_chen` and `ccfa_best_oral` also shipped) and apply optional
/// project-level custom arXiv IDs or style notes without mutating shipped data.
pub fn resolve_exemplar_pack(override_cfg: Option<&CustomExemplarOverride>) -> FigureExemplarPack {
    let requested_id = override_cfg
        .and_then(|c| c.pack_id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_EXEMPLAR_PACK_ID);
    let mut pack = shipped_packs()
        .iter()
        .find(|p| p.id.eq_ignore_ascii_case(requested_id))
        .or_else(|| shipped_packs().first())
        .cloned()
        .expect("at least one shipped figure exemplar pack must exist");

    if let Some(ov) = override_cfg {
        if let Some(author) = ov
            .custom_author
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pack.author = author.to_string();
            pack.display_name = format!("{author} Custom Visual Exemplar Pack");
        }
        if !ov.custom_arxiv_ids.is_empty() {
            let pages = if ov.custom_reference_pages.is_empty() {
                vec![1, 2, 3]
            } else {
                ov.custom_reference_pages.clone()
            };
            let mut custom_papers = Vec::new();
            for raw_id in &ov.custom_arxiv_ids {
                let id = raw_id
                    .trim()
                    .trim_start_matches("arXiv:")
                    .trim_start_matches("arxiv:")
                    .to_string();
                if id.is_empty() {
                    continue;
                }
                custom_papers.push(ExemplarReferencePaper {
                    arxiv_id: id.clone(),
                    title: format!("Custom reference arXiv:{id}"),
                    venue: "Custom Reference".to_string(),
                    award: "User-Specified Exemplar".to_string(),
                    first_author: pack.author.clone(),
                    urls: ExemplarPaperUrls {
                        arxiv_abs: format!("https://arxiv.org/abs/{id}"),
                        arxiv_pdf: format!("https://arxiv.org/pdf/{id}.pdf"),
                    },
                    categories: vec![
                        "problem_story".to_string(),
                        "mechanism_explainer".to_string(),
                        "method_architecture".to_string(),
                        "result_chart".to_string(),
                    ],
                    reference_pages: pages.clone(),
                    visual_signature: ov
                        .custom_style_notes
                        .clone()
                        .unwrap_or_else(|| "User-specified visual style exemplar.".to_string()),
                });
            }
            if !custom_papers.is_empty() {
                pack.id = format!("custom_{}", pack.id);
                pack.papers = custom_papers;
            }
        }
        if let Some(notes) = ov
            .custom_style_notes
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            pack.summary = format!("{} Additional style directive: {}", pack.summary, notes);
        }
    }
    pack
}

/// Select the most relevant exemplar reference papers in `pack` for a canonical figure category.
pub fn select_exemplars_for_category(
    pack: &FigureExemplarPack,
    category: &str,
    limit: usize,
) -> Vec<ExemplarReferencePaper> {
    let cat = normalize_figure_category(Some(category));
    let mut matched: Vec<ExemplarReferencePaper> = pack
        .papers
        .iter()
        .filter(|p| p.categories.iter().any(|c| c == cat))
        .cloned()
        .collect();
    if matched.len() < limit {
        for paper in &pack.papers {
            if !matched.iter().any(|m| m.arxiv_id == paper.arxiv_id) {
                matched.push(paper.clone());
            }
            if matched.len() >= limit {
                break;
            }
        }
    }
    matched.truncate(limit.max(1));
    matched
}

/// Format an actionable visual-aesthetic prompt block grounded in `pack` for designers & critics.
pub fn format_exemplar_style_guide(pack: &FigureExemplarPack, category: &str) -> String {
    let cat = normalize_figure_category(Some(category));
    let refs = select_exemplars_for_category(pack, cat, 3);
    let mut out = String::new();
    out.push_str(&format!(
        "=== VISUAL STYLE EXEMPLAR ANCHOR: {} (Author: {}) ===\n{}\n",
        pack.display_name, pack.author, pack.summary
    ));
    out.push_str(&format!(
        "- Macro-Stage Zoning: {}\n\
         - Worked-Example Anchoring: {}\n\
         - Semantic Accent Discipline: {}\n\
         - Flow & Connector Grammar: {}\n\
         - Typography & LaTeX Math: {}\n\
         - Iconography & Density: {}\n",
        pack.visual_grammar.macro_stage_zoning,
        pack.visual_grammar.worked_example_anchoring,
        pack.visual_grammar.semantic_accent_discipline,
        pack.visual_grammar.flow_and_connector_grammar,
        pack.visual_grammar.typography_and_math,
        pack.visual_grammar.iconography_and_density,
    ));
    if !pack.palette_tokens.is_empty() {
        out.push_str("- Palette Tokens: ");
        let pairs: Vec<String> = pack
            .palette_tokens
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect();
        out.push_str(&pairs.join(", "));
        out.push('\n');
    }
    if !refs.is_empty() {
        out.push_str(&format!("- Matched Reference Papers for `{cat}`:\n"));
        for r in &refs {
            out.push_str(&format!(
                "  * arXiv:{} ({}, {}) — {} | Visual signature: {}\n",
                r.arxiv_id, r.venue, r.award, r.title, r.visual_signature
            ));
        }
    }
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
    fn default_pack_loads_multi_venue_master_and_individual_packs_work() {
        let pack = resolve_exemplar_pack(None);
        assert_eq!(pack.id, "qiguang_plus_ccfa_best");
        assert!(pack.papers.len() >= 8);
        assert!(pack.papers.iter().any(|p| p.arxiv_id == "2410.05695"));
        assert!(pack.papers.iter().any(|p| p.arxiv_id == "2502.11089"));
        assert!(pack.papers.iter().any(|p| p.arxiv_id == "2505.06708"));
        assert!(pack.papers.iter().any(|p| p.arxiv_id == "2405.14734"));

        let qg = resolve_exemplar_pack(Some(&CustomExemplarOverride {
            pack_id: Some("qiguang_chen".to_string()),
            ..Default::default()
        }));
        assert_eq!(qg.id, "qiguang_chen");
        assert_eq!(qg.author, "Qiguang Chen");
        let hero_refs = select_exemplars_for_category(&qg, "problem_story", 3);
        assert_eq!(hero_refs.len(), 3);
        assert!(hero_refs.iter().any(|p| p.arxiv_id == "2405.16473"));

        let ccfa = resolve_exemplar_pack(Some(&CustomExemplarOverride {
            pack_id: Some("ccfa_best_oral".to_string()),
            ..Default::default()
        }));
        assert_eq!(ccfa.id, "ccfa_best_oral");
        assert!(ccfa.papers.iter().any(|p| p.arxiv_id == "2502.00640"));

        let bars = visual_jury_bars();
        assert!(bars.min_blind_comprehension_10 >= 7.0);
        assert!(bars.min_aesthetic_craft_10 >= 7.0);
        assert!(bars.min_scientific_faithfulness_10 >= 7.5);
        assert!(bars.min_independent_vision_families >= 2);
    }

    #[test]
    fn custom_override_replaces_papers_and_appends_notes() {
        let ov = CustomExemplarOverride {
            pack_id: Some("qiguang_chen".to_string()),
            custom_author: Some("Custom Author".to_string()),
            custom_arxiv_ids: vec!["arXiv:2502.11089".to_string()],
            custom_reference_pages: vec![1, 2],
            custom_style_notes: Some("Emphasize minimalist dual-column schematics.".to_string()),
            custom_reference_images: Vec::new(),
        };
        let pack = resolve_exemplar_pack(Some(&ov));
        assert_eq!(pack.author, "Custom Author");
        assert_eq!(pack.papers.len(), 1);
        assert_eq!(pack.papers[0].arxiv_id, "2502.11089");
        assert!(pack.summary.contains("minimalist dual-column schematics"));
        let guide = format_exemplar_style_guide(&pack, "method_architecture");
        assert!(guide.contains("2502.11089"));
    }
}
