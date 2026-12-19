//! Pure audit for manuscript body volume and appendix substance.
//!
//! Baselines come only from documented authority measurements:
//! - `docs/CCFA_CORPUS_ANALYSIS.md` §3 (30 2023–2026 CCF-A Best/Outstanding/Oral
//!   papers, main body excluding appendix): main-body words median 5,502
//!   (IQR 4,841–6,160), body figures median 8 (IQR 5–9), body tables median 3
//!   (IQR 2–5). §Corpus (127 high-citation papers): median 9 figures / 10 tables
//!   including appendix.
//! - `docs/DOCUMENT_PIPELINE.md` "Appendix evidence contract" (19 measured
//!   ICML/NeurIPS/ICLR/ACL papers): 68% per-cell results, 58% proofs, 53%
//!   hyperparameters, 42% dataset construction, 37% ablations, 32% prompts,
//!   32% compute, 26% reproducibility checklist; appendix length is an outcome,
//!   never a gate.
//!
//! No tuning thresholds exist: volume uses the documented IQR lower bound,
//! appendix gaps only report from declarative `Some(false)` flags, and padding
//! warns only on non-zero declared duplication/enumeration counts.

use serde::{Deserialize, Serialize};

/// `docs/CCFA_CORPUS_ANALYSIS.md` §3, 30 Best/Outstanding/Oral papers.
pub const CORPUS_BEST_MAIN_BODY_WORDS_IQR_LOW: u64 = 4_841;
pub const CORPUS_BEST_MAIN_BODY_WORDS_MEDIAN: u64 = 5_502;
pub const CORPUS_BEST_BODY_FIGURES_IQR_LOW: u64 = 5;
pub const CORPUS_BEST_BODY_TABLES_IQR_LOW: u64 = 2;
/// §Corpus, 127 high-citation papers, including appendix.
pub const CORPUS_127_FIGURES_MEDIAN_INCL_APPENDIX: u64 = 9;
pub const CORPUS_127_TABLES_MEDIAN_INCL_APPENDIX: u64 = 10;

/// Venue families spanned by the 127-paper corpus (`docs/CCFA_CORPUS_ANALYSIS.md`).
const CORPUS_VENUE_TOKENS: &[&str] = &[
    "neurips", "nips", "icml", "iclr", "cvpr", "iccv", "acl", "emnlp", "kdd", "sosp", "ccf-a",
    "ccf_a", "ccfa",
];

pub const BASELINE_KNOWN: &str = "ccfa_corpus";
pub const BASELINE_UNKNOWN: &str = "unknown";

// Measured shares (19 ICML/NeurIPS/ICLR/ACL papers, docs/DOCUMENT_PIPELINE.md
// "Appendix evidence contract"), cited in finding messages only, never gates.
const CONVENTION_PER_CELL_RESULTS_PCT: u64 = 68;
const CONVENTION_PROOFS_PCT: u64 = 58;
const CONVENTION_HYPERPARAMETERS_PCT: u64 = 53;
const CONVENTION_REPRO_CHECKLIST_PCT: u64 = 26;

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PaperDepthInput {
    #[serde(default)]
    pub venue: String,
    /// Declared measurement source, e.g. `"tex_prose_words"` or `"pdf_pages"`.
    #[serde(default)]
    pub measure_source: Option<String>,
    #[serde(default)]
    pub body_words: Option<u64>,
    #[serde(default)]
    pub appendix_words: Option<u64>,
    /// Page counts are recorded, but no documented words-per-page conversion
    /// exists, so body volume stays unknown rather than guessed.
    #[serde(default)]
    pub body_pages: Option<u64>,
    #[serde(default)]
    pub appendix_pages: Option<u64>,
    #[serde(default)]
    pub appendix_present: Option<bool>,
    #[serde(default)]
    pub appendix_sections: Option<u64>,
    #[serde(default)]
    pub appendix_figures: Option<u64>,
    #[serde(default)]
    pub appendix_tables: Option<u64>,
    #[serde(default)]
    pub body_figures: Option<u64>,
    #[serde(default)]
    pub body_tables: Option<u64>,
    /// Declarative flags: `Some(false)` reports a gap, `Some(true)` present,
    /// `None` not assessed (never reported as a gap).
    #[serde(default)]
    pub appendix_substance: AppendixSubstance,
    #[serde(default)]
    pub padding: PaddingMetrics,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AppendixSubstance {
    #[serde(default)]
    pub has_full_proofs: Option<bool>,
    #[serde(default)]
    pub has_per_dataset_results: Option<bool>,
    #[serde(default)]
    pub has_experiment_details: Option<bool>,
    #[serde(default)]
    pub has_qualitative_examples: Option<bool>,
    #[serde(default)]
    pub has_reproducibility_details: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct PaddingMetrics {
    #[serde(default)]
    pub repeated_paragraphs: Option<u64>,
    #[serde(default)]
    pub repeated_sentences: Option<u64>,
    #[serde(default)]
    pub low_information_list_items: Option<u64>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DepthFinding {
    pub code: String,
    pub category: String,
    pub severity: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub baseline: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PaperDepthAudit {
    pub venue: String,
    pub venue_baseline: String,
    pub measure_source: Option<String>,
    pub findings: Vec<DepthFinding>,
    pub unknowns: Vec<String>,
}

fn push_finding(
    findings: &mut Vec<DepthFinding>,
    code: &str,
    category: &str,
    message: String,
    gap: Option<u64>,
    baseline: Option<u64>,
) {
    findings.push(DepthFinding {
        code: code.to_string(),
        category: category.to_string(),
        severity: "warning".to_string(),
        message,
        gap,
        baseline,
    });
}

fn venue_has_corpus_baseline(venue: &str) -> bool {
    let lower = venue.to_lowercase();
    lower
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .flat_map(|token| token.split(['-', '_']))
        .filter(|t| !t.is_empty())
        .any(|t| CORPUS_VENUE_TOKENS.contains(&t))
}

pub fn audit_paper_depth(input: &PaperDepthInput) -> PaperDepthAudit {
    let venue = input.venue.trim().to_string();
    let mut findings = Vec::new();
    let mut unknowns = Vec::new();
    let known = venue_has_corpus_baseline(&venue);
    let venue_baseline = if known {
        BASELINE_KNOWN
    } else {
        BASELINE_UNKNOWN
    }
    .to_string();

    if !known {
        unknowns.push(format!(
            "venue {venue:?} has no baseline in docs/CCFA_CORPUS_ANALYSIS.md; no baseline comparison made"
        ));
    }

    match input.body_words {
        Some(words) if known && words < CORPUS_BEST_MAIN_BODY_WORDS_IQR_LOW => {
            let gap = CORPUS_BEST_MAIN_BODY_WORDS_IQR_LOW - words;
            push_finding(
                &mut findings,
                "body_volume_below_corpus_baseline",
                "body_volume",
                format!(
                    "main body has {words} words, {gap} below the {CORPUS_BEST_MAIN_BODY_WORDS_IQR_LOW}-word CCF-A Best Paper IQR lower bound (median {CORPUS_BEST_MAIN_BODY_WORDS_MEDIAN}); docs/CCFA_CORPUS_ANALYSIS.md"
                ),
                Some(gap),
                Some(CORPUS_BEST_MAIN_BODY_WORDS_MEDIAN),
            );
        }
        Some(_) => {}
        None if input.body_pages.is_some() => unknowns.push(format!(
            "only page counts are supplied (source {:?}); the corpus baseline is in body words, so volume is unknown",
            input.measure_source
        )),
        None => unknowns.push("body word count is not supplied; body volume is unknown".to_string()),
    }

    if known {
        if let Some(figs) = input.body_figures {
            if figs < CORPUS_BEST_BODY_FIGURES_IQR_LOW {
                push_finding(
                    &mut findings,
                    "body_figures_below_corpus_baseline",
                    "body_volume",
                    format!(
                        "main body has {figs} figures, below the CCF-A Best Paper IQR lower bound {CORPUS_BEST_BODY_FIGURES_IQR_LOW} (median 8); docs/CCFA_CORPUS_ANALYSIS.md"
                    ),
                    Some(CORPUS_BEST_BODY_FIGURES_IQR_LOW - figs),
                    None,
                );
            }
        }
        if let Some(tabs) = input.body_tables {
            if tabs < CORPUS_BEST_BODY_TABLES_IQR_LOW {
                push_finding(
                    &mut findings,
                    "body_tables_below_corpus_baseline",
                    "body_volume",
                    format!(
                        "main body has {tabs} tables, below the CCF-A Best Paper IQR lower bound {CORPUS_BEST_BODY_TABLES_IQR_LOW} (median 3); docs/CCFA_CORPUS_ANALYSIS.md"
                    ),
                    Some(CORPUS_BEST_BODY_TABLES_IQR_LOW - tabs),
                    None,
                );
            }
        }
    }

    let appendix_counts = [
        input.appendix_words,
        input.appendix_pages,
        input.appendix_sections,
        input.appendix_figures,
        input.appendix_tables,
    ];
    let subst = &input.appendix_substance;
    let any_flag = subst.has_full_proofs.is_some()
        || subst.has_per_dataset_results.is_some()
        || subst.has_experiment_details.is_some()
        || subst.has_qualitative_examples.is_some()
        || subst.has_reproducibility_details.is_some();
    let appendix_present = input
        .appendix_present
        .unwrap_or_else(|| appendix_counts.iter().any(|c| c.is_some_and(|v| v > 0)) || any_flag);

    if appendix_present {
        let rows: [(&str, &str, Option<bool>, Option<u64>, &str); 5] = [
            (
                "appendix_missing_full_proofs",
                "full proofs",
                subst.has_full_proofs,
                Some(CONVENTION_PROOFS_PCT),
                "proofs",
            ),
            (
                "appendix_missing_per_dataset_results",
                "per-dataset/per-cell results",
                subst.has_per_dataset_results,
                Some(CONVENTION_PER_CELL_RESULTS_PCT),
                "full per-cell results",
            ),
            (
                "appendix_missing_experiment_details",
                "experiment details (hyperparameters, dataset construction, ablations, prompts, compute)",
                subst.has_experiment_details,
                Some(CONVENTION_HYPERPARAMETERS_PCT),
                "hyperparameters",
            ),
            (
                "appendix_missing_qualitative_examples",
                "qualitative examples",
                subst.has_qualitative_examples,
                None,
                "qualitative examples",
            ),
            (
                "appendix_missing_reproducibility_details",
                "reproducibility details",
                subst.has_reproducibility_details,
                Some(CONVENTION_REPRO_CHECKLIST_PCT),
                "a reproducibility checklist",
            ),
        ];
        for (code, label, flag, pct, noun) in rows {
            if flag == Some(false) && known {
                let basis = pct
                    .map(|p| {
                        format!(
                            "; measured appendix convention: {p}% of 19 ICML/NeurIPS/ICLR/ACL papers carry {noun} (docs/DOCUMENT_PIPELINE.md)"
                        )
                    })
                    .unwrap_or_default();
                push_finding(
                    &mut findings,
                    code,
                    "appendix_substance",
                    format!("appendix lacks {label}{basis}"),
                    None,
                    None,
                );
            }
        }
        if known
            && appendix_counts.iter().all(|c| c.is_none())
            && !any_flag
            && input.appendix_present == Some(true)
        {
            unknowns.push(
                "appendix is present but no counts or substance flags were declared".to_string(),
            );
        }
    }

    let repeated_paragraphs = input.padding.repeated_paragraphs.unwrap_or(0);
    let repeated_sentences = input.padding.repeated_sentences.unwrap_or(0);
    let low_info_items = input.padding.low_information_list_items.unwrap_or(0);
    let padding_total = repeated_paragraphs
        .saturating_add(repeated_sentences)
        .saturating_add(low_info_items);
    if padding_total > 0 {
        push_finding(
            &mut findings,
            "word_count_padding",
            "word_count_padding",
            format!(
                "declared padding inflation: {repeated_paragraphs} repeated paragraphs, {repeated_sentences} repeated sentences, {low_info_items} low-information list items"
            ),
            None,
            None,
        );
    }

    PaperDepthAudit {
        venue,
        venue_baseline,
        measure_source: input.measure_source.clone(),
        findings,
        unknowns,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete_appendix() -> AppendixSubstance {
        AppendixSubstance {
            has_full_proofs: Some(true),
            has_per_dataset_results: Some(true),
            has_experiment_details: Some(true),
            has_qualitative_examples: Some(true),
            has_reproducibility_details: Some(true),
        }
    }

    #[test]
    fn short_body_vs_substantive_complete_differ() {
        let short = PaperDepthInput {
            venue: "NeurIPS 2026".into(),
            body_words: Some(4_000),
            appendix_substance: complete_appendix(),
            measure_source: Some("tex_prose_words".into()),
            ..Default::default()
        };
        let a = audit_paper_depth(&short);
        assert_eq!(a.venue_baseline, BASELINE_KNOWN);
        assert!(a
            .findings
            .iter()
            .any(|f| f.code == "body_volume_below_corpus_baseline" && f.gap == Some(841)));
        assert!(!a
            .findings
            .iter()
            .any(|f| f.category == "appendix_substance"));

        let complete = PaperDepthInput {
            venue: "NeurIPS 2026".into(),
            body_words: Some(5_800),
            appendix_substance: complete_appendix(),
            ..Default::default()
        };
        let b = audit_paper_depth(&complete);
        assert!(b.findings.is_empty(), "{:?}", b.findings);
    }

    #[test]
    fn padding_only_is_warning_without_volume_shortfall() {
        let input = PaperDepthInput {
            venue: "ICLR 2026".into(),
            body_words: Some(5_600),
            appendix_substance: complete_appendix(),
            padding: PaddingMetrics {
                repeated_paragraphs: Some(4),
                repeated_sentences: Some(11),
                low_information_list_items: Some(9),
            },
            ..Default::default()
        };
        let a = audit_paper_depth(&input);
        assert_eq!(a.findings.len(), 1, "{:?}", a.findings);
        assert_eq!(a.findings[0].code, "word_count_padding");
        assert_eq!(a.findings[0].severity, "warning");
    }

    #[test]
    fn unknown_venue_is_unknown_without_false_positives() {
        let input = PaperDepthInput {
            venue: "Unlisted Workshop 2026".into(),
            body_words: Some(120),
            body_figures: Some(0),
            appendix_substance: AppendixSubstance {
                has_full_proofs: Some(false),
                ..Default::default()
            },
            ..Default::default()
        };
        let a = audit_paper_depth(&input);
        assert_eq!(a.venue_baseline, BASELINE_UNKNOWN);
        assert!(a.findings.is_empty(), "{:?}", a.findings);
        assert!(a.unknowns.iter().any(|u| u.contains("no baseline")));
        assert!(
            a.unknowns
                .iter()
                .any(|u| u.contains("no baseline comparison"))
                || !a.unknowns.is_empty()
        );
    }

    #[test]
    fn corpus_venue_baseline_triggers_volume_and_appendix_gaps_from_json() {
        let raw = serde_json::json!({
            "venue": "ACL 2026",
            "measure_source": "tex_prose_words",
            "body_words": 4_500,
            "body_figures": 3,
            "appendix_present": true,
            "appendix_sections": 2,
            "appendix_figures": 1,
            "appendix_tables": 1,
            "appendix_substance": {
                "has_full_proofs": false,
                "has_per_dataset_results": false,
                "has_experiment_details": true,
                "has_qualitative_examples": false,
                "has_reproducibility_details": false
            }
        });
        let input: PaperDepthInput = serde_json::from_value(raw).expect("input deserializes");
        let a = audit_paper_depth(&input);
        assert_eq!(a.venue_baseline, BASELINE_KNOWN);
        for code in [
            "body_volume_below_corpus_baseline",
            "body_figures_below_corpus_baseline",
            "appendix_missing_full_proofs",
            "appendix_missing_per_dataset_results",
            "appendix_missing_qualitative_examples",
            "appendix_missing_reproducibility_details",
        ] {
            assert!(
                a.findings.iter().any(|f| f.code == code),
                "missing {code}: {:?}",
                a.findings
            );
        }
        assert!(!a
            .findings
            .iter()
            .any(|f| f.code == "appendix_missing_experiment_details"));
        assert!(a.unknowns.is_empty(), "{:?}", a.unknowns);
        let volume = a
            .findings
            .iter()
            .find(|f| f.code == "body_volume_below_corpus_baseline")
            .unwrap();
        assert_eq!(volume.gap, Some(341));
        assert_eq!(volume.baseline, Some(5_502));
    }
}
