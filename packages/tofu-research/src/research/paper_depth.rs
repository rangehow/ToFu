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

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::research::venue::{
    assemble_document_order, strip_tex_comments_for_conformance, venue_forbids_inline_appendix,
    venue_is_acl_family, BODY_END_LABEL,
};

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

/// Schema for `ManuscriptCompletenessAudit`.
pub const COMPLETENESS_AUDIT_SCHEMA: &str = "tofu.paper.completeness/v1";

/// Empirical CCF-A Best Paper section floors & conciseness bounds grounded in
/// `docs/CCFA_CORPUS_ANALYSIS.md` §3 (30 2023–2026 CCF-A Best/Outstanding/Oral
/// papers: body median 5,502w / IQR 4,841–6,160w; Intro IQR 547–786w; Related
/// Work IQR 389–827w; Method IQR 1,108–2,517w; Experiments IQR 1,206–2,020w;
/// Limitations+Conclusion combined median 293w / IQR 195–447w) and official
/// ICML/NeurIPS/ICLR/ACL submission policies.
pub const LONG_PAPER_MIN_BODY_WORDS: usize = 3_400;
pub const LONG_PAPER_MIN_INTRO_WORDS: usize = 400;
pub const LONG_PAPER_MIN_RELATED_WORK_WORDS: usize = 320;
pub const LONG_PAPER_MIN_RELATED_WORK_CITATIONS: usize = 8;
pub const LONG_PAPER_MIN_METHOD_WORDS: usize = 550;
pub const LONG_PAPER_MIN_EXPERIMENTS_WORDS: usize = 1_100;
pub const LONG_PAPER_MAX_CONCLUSION_WORDS: usize = 320;
pub const ABSTRACT_MIN_WORDS: usize = 105;
pub const ABSTRACT_MAX_WORDS: usize = 261;
pub const LIMITATIONS_MIN_WORDS: usize = 45;
pub const LIMITATIONS_MAX_WORDS_IN_BODY: usize = 280;
pub const LIMITATIONS_MAX_WORDS_ACL_EXEMPT: usize = 360;
pub const LIMITATIONS_MAX_BODY_SHARE_PCT: f64 = 7.5;
pub const LONG_PAPER_MIN_APPENDIX_PAGES: u64 = 4;
pub const LONG_PAPER_MIN_APPENDIX_SECTIONS: usize = 3;
pub const LONG_PAPER_MIN_APPENDIX_WORDS: usize = 1_200;
pub const LONG_PAPER_MIN_APPENDIX_ARTIFACTS: usize = 2;
pub const LAST_BODY_PAGE_MIN_WORDS_WITH_FLOAT: usize = 180;
pub const LAST_BODY_PAGE_MIN_WORDS_TEXT_ONLY: usize = 360;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SectionAnatomyEntry {
    pub section: String,
    pub words: usize,
    pub share_pct: f64,
    pub citations: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_min_words: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_max_words: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corpus_median_words: Option<usize>,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

/// Unified deterministic gate for CCF-A exact body fill, anti-Limitations
/// padding/bloat, section-by-section high-scoring-paper balance, and rich
/// substantive appendix completeness.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ManuscriptCompletenessAudit {
    pub schema: String,
    pub active: bool,
    pub passed: bool,
    pub venue: String,
    pub page_limit: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_pages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_pages: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_body_page_words: Option<usize>,
    pub body_words: usize,
    pub limitations_words: usize,
    pub limitations_share_pct: f64,
    pub limitations_inside_body: bool,
    pub has_appendix: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appendix_pages: Option<u64>,
    pub appendix_sections: usize,
    pub appendix_words: usize,
    pub appendix_artifacts: usize,
    #[serde(default)]
    pub appendix_pillars_present: Vec<String>,
    #[serde(default)]
    pub appendix_pillars_missing: Vec<String>,
    #[serde(default)]
    pub section_anatomy: Vec<SectionAnatomyEntry>,
    #[serde(default)]
    pub blocking_errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub actionable_feedback: Vec<String>,
}

fn round1(v: f64) -> f64 {
    if v.is_finite() {
        (v * 10.0).round() / 10.0
    } else {
        0.0
    }
}

/// Brace-balanced scanner for `\section{...}` / `\section*{...}` (with optional
/// `[short]` argument) so section headers containing nested braces such as
/// `\section{Scaling ($N=171$ to $956{,}566$) ...}` or
/// `\section{Method: \texorpdfstring{\ULPScope{}}{ULP-Scope}}` are never
/// truncated at an inner `}` (which otherwise leaves unmatched `$` tokens).
fn find_section_commands(tex: &str) -> Vec<(usize, usize, String)> {
    let bytes = tex.as_bytes();
    let n = bytes.len();
    let needle = b"\\section";
    let mut out = Vec::new();
    let mut i = 0usize;

    while i + needle.len() < n {
        let Some(rel) = tex[i..].find("\\section") else {
            break;
        };
        let start = i + rel;
        let mut j = start + needle.len();
        // Do not match `\subsection`, `\sectionname`, etc.
        if start > 0 && bytes[start - 1].is_ascii_alphabetic() {
            i = j;
            continue;
        }
        if j < n && bytes[j].is_ascii_alphabetic() {
            i = j;
            continue;
        }
        if j < n && bytes[j] == b'*' {
            j += 1;
        }
        while j < n && bytes[j].is_ascii_whitespace() {
            j += 1;
        }
        // Optional short title `[...]`
        if j < n && bytes[j] == b'[' {
            let mut depth = 1usize;
            j += 1;
            while j < n && depth > 0 {
                if bytes[j] == b'\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                match bytes[j] {
                    b'[' => depth += 1,
                    b']' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            while j < n && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
        }
        if j < n && bytes[j] == b'{' {
            let title_start = j + 1;
            let mut depth = 1usize;
            j += 1;
            while j < n && depth > 0 {
                if bytes[j] == b'\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                match bytes[j] {
                    b'{' => depth += 1,
                    b'}' => depth -= 1,
                    _ => {}
                }
                j += 1;
            }
            if depth == 0 {
                let title = tex[title_start..j - 1].trim().to_string();
                out.push((start, j, title));
                i = j;
                continue;
            }
        }
        i = start + needle.len();
    }
    out
}

/// Count readable academic words and numeric/math content tokens in LaTeX
/// source (aligned with `pdftotext`-measured CCF-A corpus baselines in
/// `docs/CCFA_CORPUS_ANALYSIS.md` §3). Strips comments, structural metadata
/// (`\label`, `\ref`, `\cref`, `\includegraphics`, `\begin/\end` tags), and
/// LaTeX command names while keeping rendered prose, captions, numbers, and
/// inline math terms intact.
fn count_academic_words(latex: &str) -> usize {
    let no_comments = strip_tex_comments_for_conformance(latex);
    static RE_META_CMD: OnceLock<Regex> = OnceLock::new();
    let re_meta = RE_META_CMD.get_or_init(|| {
        Regex::new(
            r"\\(?:label|ref|eqref|cref|Cref|pageref|usepackage|documentclass|bibliographystyle|bibliography|definecolor|newcommand|renewcommand|setlength|hspace|vspace|vskip|includegraphics|resizebox)\*?(?:\[[^\]]*\])?(?:\{[^{}]*\})+",
        )
        .expect("meta cmd regex")
    });
    static RE_ENV_TAG: OnceLock<Regex> = OnceLock::new();
    let re_env = RE_ENV_TAG.get_or_init(|| {
        Regex::new(r"\\(?:begin|end)\{[^}]+\}(?:\[[^\]]*\])?").expect("env tag regex")
    });
    static RE_CMD: OnceLock<Regex> = OnceLock::new();
    let re_cmd = RE_CMD.get_or_init(|| Regex::new(r"\\[A-Za-z@]+\*?").expect("cmd regex"));

    let step1 = re_meta.replace_all(&no_comments, " ");
    let step2 = re_env.replace_all(&step1, " ");
    let step3 = re_cmd.replace_all(&step2, " ");

    step3
        .split(|c: char| {
            c.is_whitespace() || matches!(c, '{' | '}' | '$' | '&' | '~' | '\\' | '^' | '_')
        })
        .filter(|tok| tok.chars().any(|c| c.is_ascii_alphanumeric()))
        .count()
}

fn count_inline_citations(tex: &str) -> usize {
    static RE_CITE: OnceLock<Regex> = OnceLock::new();
    let re = RE_CITE.get_or_init(|| {
        Regex::new(r"\\cite[a-zA-Z*]*\s*(?:\[[^\]]*\]\s*)*\{([^}]+)\}").expect("cite regex")
    });
    let mut keys = std::collections::HashSet::new();
    for cap in re.captures_iter(tex) {
        for k in cap[1].split(',') {
            let trimmed = k.trim();
            if !trimmed.is_empty() {
                keys.insert(trimmed.to_string());
            }
        }
    }
    keys.len()
}

fn strip_limitations_paragraphs(tex: &str) -> (String, String) {
    static RE_LIM_PARA: OnceLock<Regex> = OnceLock::new();
    let re_lim_para = RE_LIM_PARA.get_or_init(|| {
        Regex::new(r"(?i)\\(?:subsection\*?|paragraph)\{[^}]*limitation[^}]*\}")
            .expect("lim para regex")
    });
    static RE_NEXT_BOUNDARY: OnceLock<Regex> = OnceLock::new();
    let re_next = RE_NEXT_BOUNDARY.get_or_init(|| {
        Regex::new(r"\\(?:section\*?|subsection\*?|paragraph|bibliography|printbibliography|begin\{thebibliography\}|appendix)\b|\\label\{tofu-pipeline-body-end\}")
            .expect("next boundary regex")
    });

    let mut remaining = String::with_capacity(tex.len());
    let mut extracted = String::new();
    let mut cursor = 0usize;
    while let Some(m) = re_lim_para.find(&tex[cursor..]) {
        let start = cursor + m.start();
        let body_start = cursor + m.end();
        remaining.push_str(&tex[cursor..start]);
        let end = re_next
            .find(&tex[body_start..])
            .map(|nm| body_start + nm.start())
            .unwrap_or(tex.len());
        extracted.push_str(&tex[body_start..end]);
        extracted.push('\n');
        cursor = end;
    }
    remaining.push_str(&tex[cursor..]);
    (remaining, extracted)
}

fn classify_body_section(title: &str) -> &'static str {
    let lc = title.to_ascii_lowercase();
    if lc.contains("limitation") && !lc.contains("conclusion") && !lc.contains("discussion") {
        "limitations"
    } else if lc.contains("impact statement")
        || lc.contains("broader impact")
        || lc.contains("ethic")
        || lc.contains("acknowledg")
    {
        "ethics_or_impact"
    } else if lc.contains("introduction") {
        "introduction"
    } else if lc.contains("related work")
        || lc.contains("background")
        || lc.contains("prior work")
        || lc.contains("literature")
    {
        "related_work"
    } else if lc.contains("conclusion") || lc.contains("discussion") {
        "conclusion"
    } else if lc.contains("method")
        || lc.contains("approach")
        || lc.contains("framework")
        || lc.contains("theory")
        || lc.contains("formulation")
        || lc.contains("algorithm")
        || lc.contains("preliminar")
        || lc.contains("problem")
        || lc.contains("architecture")
        || lc.contains("design")
        || lc.contains("control")
        || lc.contains("addressing")
        || lc.contains("diagnosis")
        || lc.contains("mirror")
        || (lc.contains("mechanism") && !lc.contains("analysis"))
    {
        "method_and_theory"
    } else {
        "experiments_and_analysis"
    }
}

fn infer_pdf_page_metrics(
    pdf_text: &str,
    page_limit: u64,
    is_acl: bool,
) -> (Option<u64>, Option<u64>, Option<u64>, Option<(usize, bool)>) {
    let pages: Vec<&str> = pdf_text.split('\x0c').collect();
    let pages: Vec<&str> = if pages.last().is_some_and(|p| p.trim().is_empty()) {
        pages[..pages.len() - 1].to_vec()
    } else {
        pages
    };
    if pages.is_empty() {
        return (None, None, None, None);
    }
    let total_pages = pages.len() as u64;

    static RE_REFS_HDR: OnceLock<Regex> = OnceLock::new();
    let re_refs = RE_REFS_HDR.get_or_init(|| {
        Regex::new(
            r"(?im)^\s*(?:References|Impact Statement|AI Disclosure Statement|AI Use Statement|LLM Usage Statement|NeurIPS Paper Checklist|Reproducibility Statement|Ethical Considerations|Ethics Statement|Ethical Statement|Broader Impact)\s*$",
        )
        .expect("refs hdr regex")
    });
    static RE_ACL_LIM_HDR: OnceLock<Regex> = OnceLock::new();
    let re_acl_lim = RE_ACL_LIM_HDR
        .get_or_init(|| Regex::new(r"(?m)^\s*Limitations\s*$").expect("acl lim hdr regex"));
    static RE_APP_HDR: OnceLock<Regex> = OnceLock::new();
    let re_app = RE_APP_HDR.get_or_init(|| {
        Regex::new(r"(?m)^\s*(?:Appendix(?:\s+[A-Z])?\b|A\s+[A-Z][A-Za-z]|A\.\s+[A-Z][A-Za-z])")
            .expect("app hdr regex")
    });
    static RE_FLOAT_CAPTION: OnceLock<Regex> = OnceLock::new();
    let re_float = RE_FLOAT_CAPTION.get_or_init(|| {
        Regex::new(r"\b(?:Figure|Table|Algorithm)\s+\d+").expect("float cap regex")
    });

    let mut first_post_body_page: Option<u64> = None;
    for (idx, pg) in pages.iter().enumerate() {
        let pno = (idx + 1) as u64;
        if pno >= 3 && (re_refs.is_match(pg) || (is_acl && re_acl_lim.is_match(pg))) {
            first_post_body_page = Some(pno);
            break;
        }
    }

    let search_after = first_post_body_page.unwrap_or(page_limit);
    let mut app_start_page: Option<u64> = None;
    for (idx, pg) in pages.iter().enumerate() {
        let pno = (idx + 1) as u64;
        if pno >= search_after && re_app.is_match(pg) {
            if let Some(ref_m) = re_refs.find(pg) {
                if let Some(app_m) = re_app.find(pg) {
                    if app_m.start() < ref_m.start() {
                        continue;
                    }
                }
            }
            app_start_page = Some(pno);
            break;
        }
    }
    let app_pages = app_start_page
        .filter(|s| total_pages >= *s)
        .map(|s| total_pages - s + 1);

    let last_body_info = if (page_limit as usize) >= 1 && (page_limit as usize) <= pages.len() {
        let pg = pages[(page_limit as usize) - 1];
        let mut cut = pg.len();
        if let Some(m) = re_refs.find(pg) {
            cut = cut.min(m.start());
        }
        if is_acl {
            if let Some(m) = re_acl_lim.find(pg) {
                cut = cut.min(m.start());
            }
        }
        let body_slice = &pg[..cut];
        let words = body_slice
            .split_whitespace()
            .filter(|w| w.chars().any(|c| c.is_alphanumeric()))
            .count();
        let has_float = re_float.is_match(body_slice);
        Some((words, has_float))
    } else {
        None
    };

    (Some(total_pages), app_start_page, app_pages, last_body_info)
}

/// Deterministic, single-authority CCF-A manuscript completeness, exact body-fill,
/// anti-Limitations-padding, section-by-section anatomy, and rich appendix audit.
#[allow(clippy::too_many_arguments)]
pub fn audit_manuscript_completeness(
    venue_label: &str,
    paper_type: &str,
    page_limit: u64,
    main_tex: &str,
    all_section_sources: &[(String, String)],
    compile_qa: Option<&Value>,
    pdf_text: Option<&str>,
) -> ManuscriptCompletenessAudit {
    let venue = venue_label.trim().to_string();
    let is_acl = venue_is_acl_family(&venue);
    let is_long = !paper_type.trim().eq_ignore_ascii_case("short") && page_limit >= 8;
    let known_ccfa = venue_has_corpus_baseline(&venue) || is_acl;

    let main_clean = strip_tex_comments_for_conformance(main_tex);
    let combined = assemble_document_order(&main_clean, main_tex, all_section_sources);

    let (pre_app, app_raw, has_appendix) = match combined.find("\\appendix") {
        Some(pos) => (
            &combined[..pos],
            &combined[pos + "\\appendix".len()..],
            true,
        ),
        None => (combined.as_str(), "", false),
    };

    static RE_BIB: OnceLock<Regex> = OnceLock::new();
    let re_bib = RE_BIB.get_or_init(|| {
        Regex::new(r"\\bibliography\{|\\printbibliography\b|\\begin\{thebibliography\}")
            .expect("bib regex")
    });
    let body_region = match re_bib.find(pre_app) {
        Some(m) => &pre_app[..m.start()],
        None => pre_app,
    };

    static RE_ABS: OnceLock<Regex> = OnceLock::new();
    let re_abs = RE_ABS.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{abstract\}(.*?)\\end\{abstract\}").expect("abs regex")
    });
    let abstract_tex = re_abs
        .captures(body_region)
        .map(|c| c[1].to_string())
        .unwrap_or_default();
    let abstract_words =
        crate::research::exemplar_study::count_printed_abstract_words(&abstract_tex);

    let sec_matches = find_section_commands(body_region);

    let mut intro_tex = String::new();
    let mut related_tex = String::new();
    let mut method_tex = String::new();
    let mut exp_tex = String::new();
    let mut concl_tex = String::new();
    let mut lim_tex = String::new();
    let mut lim_section_pos: Option<usize> = None;

    for (idx, (start, body_start, title)) in sec_matches.iter().enumerate() {
        let end = sec_matches
            .get(idx + 1)
            .map(|(next_s, _, _)| *next_s)
            .unwrap_or(body_region.len());
        let raw_chunk = &body_region[*body_start..end];
        let bucket = classify_body_section(title);
        if bucket == "limitations" {
            lim_section_pos = Some(*start);
            lim_tex.push_str(raw_chunk);
            lim_tex.push('\n');
            continue;
        }
        if bucket == "ethics_or_impact" {
            continue;
        }
        let (clean_chunk, embedded_lim) = strip_limitations_paragraphs(raw_chunk);
        if !embedded_lim.trim().is_empty() {
            if lim_section_pos.is_none() {
                lim_section_pos = Some(*start);
            }
            lim_tex.push_str(&embedded_lim);
        }
        match bucket {
            "introduction" => {
                intro_tex.push_str(&clean_chunk);
                intro_tex.push('\n');
            }
            "related_work" => {
                related_tex.push_str(&clean_chunk);
                related_tex.push('\n');
            }
            "method_and_theory" => {
                method_tex.push_str(&clean_chunk);
                method_tex.push('\n');
            }
            "conclusion" => {
                concl_tex.push_str(&clean_chunk);
                concl_tex.push('\n');
            }
            _ => {
                exp_tex.push_str(&clean_chunk);
                exp_tex.push('\n');
            }
        }
    }

    let intro_words = count_academic_words(&intro_tex);
    let related_words = count_academic_words(&related_tex);
    let related_cites = count_inline_citations(&related_tex);
    let method_words = count_academic_words(&method_tex);
    let exp_words = count_academic_words(&exp_tex);
    let concl_words = count_academic_words(&concl_tex);
    let limitations_words = count_academic_words(&lim_tex);
    let body_words = intro_words + related_words + method_words + exp_words + concl_words;
    let limitations_share_pct = if body_words > 0 {
        round1((limitations_words as f64) * 100.0 / (body_words as f64))
    } else {
        0.0
    };

    let body_end_pos = pre_app.find(&format!("\\label{{{BODY_END_LABEL}}}"));
    let limitations_inside_body = match (lim_section_pos, body_end_pos) {
        (Some(lp), Some(bp)) => lp < bp,
        (Some(_), None) => !is_acl,
        _ => false,
    };

    let appendix_sections = find_section_commands(app_raw).len();
    let appendix_words = count_academic_words(app_raw);
    let appendix_artifacts = app_raw.matches("\\begin{table").count()
        + app_raw.matches("\\begin{figure").count()
        + app_raw.matches("\\begin{algorithm").count()
        + app_raw.matches("\\begin{proof}").count();

    let app_lc = app_raw.to_ascii_lowercase();
    let has_proofs_or_formal = app_raw.contains("\\begin{proof}")
        || app_lc.contains("proof of")
        || app_lc.contains("derivation")
        || app_raw.contains("\\begin{algorithm")
        || app_lc.contains("algorithm")
        || app_lc.contains("theorem")
        || app_lc.contains("proposition");
    let has_repro = (app_lc.contains("hyperparameter")
        || app_lc.contains("learning rate")
        || app_lc.contains("batch size")
        || app_lc.contains("reproducib")
        || app_lc.contains("lora"))
        && (app_lc.contains("gpu")
            || app_lc.contains("rtx")
            || app_lc.contains("a100")
            || app_lc.contains("h100")
            || app_lc.contains("vram")
            || app_lc.contains("compute")
            || app_lc.contains("seed"));
    let has_extended_results = app_raw.contains("\\begin{table")
        || app_raw.contains("\\begin{figure")
        || app_lc.contains("breakdown")
        || app_lc.contains("ablation")
        || app_lc.contains("per-seed")
        || app_lc.contains("per-family")
        || app_lc.contains("sensitivity");
    let has_qualitative = app_lc.contains("qualitative")
        || app_lc.contains("failure case")
        || app_lc.contains("error analysis")
        || app_lc.contains("case study")
        || app_lc.contains("example")
        || app_lc.contains("trace")
        || app_lc.contains("prompt")
        || app_lc.contains("transcript");

    let mut appendix_pillars_present = Vec::new();
    let mut appendix_pillars_missing = Vec::new();
    for (name, present) in [
        ("proofs_or_formal_details", has_proofs_or_formal),
        ("reproducibility_and_hyperparameters", has_repro),
        ("extended_results_or_ablations", has_extended_results),
        ("qualitative_or_error_analysis", has_qualitative),
    ] {
        if present {
            appendix_pillars_present.push(name.to_string());
        } else {
            appendix_pillars_missing.push(name.to_string());
        }
    }

    let qa_body_pages = compile_qa.and_then(|q| q["body_pages"].as_u64());
    let qa_total_pages = compile_qa.and_then(|q| q["total_pages"].as_u64());
    let qa_app_pages = compile_qa.and_then(|q| q["appendix_pages"].as_u64());

    let (pdf_total_pages, _pdf_app_start, pdf_app_pages, last_body_info) = pdf_text
        .map(|pt| infer_pdf_page_metrics(pt, page_limit, is_acl))
        .unwrap_or((None, None, None, None));

    let body_pages = qa_body_pages;
    let total_pages = qa_total_pages.or(pdf_total_pages);
    let appendix_pages = qa_app_pages.or(pdf_app_pages);
    let last_body_page_words = last_body_info.map(|(w, _)| w);

    let active = is_long
        && known_ccfa
        && (body_pages.is_some() || total_pages.is_some_and(|p| p >= 3) || body_words >= 500);

    let mut blocking_errors = Vec::new();
    let mut warnings = Vec::new();
    let mut actionable_feedback = Vec::new();

    if !active {
        return ManuscriptCompletenessAudit {
            schema: COMPLETENESS_AUDIT_SCHEMA.to_string(),
            active: false,
            passed: true,
            venue,
            page_limit,
            body_pages,
            total_pages,
            last_body_page_words,
            body_words,
            limitations_words,
            limitations_share_pct,
            limitations_inside_body,
            has_appendix,
            appendix_pages,
            appendix_sections,
            appendix_words,
            appendix_artifacts,
            appendix_pillars_present,
            appendix_pillars_missing,
            section_anatomy: Vec::new(),
            blocking_errors,
            warnings,
            actionable_feedback,
        };
    }

    if let Some(bp) = body_pages {
        if bp < page_limit {
            let gap = page_limit - bp;
            let msg = format!(
                "completeness.body_underfill: main body fills only {bp}/{page_limit} pages ({gap} full page(s) unused); expand Related Work, Method derivations, or Mechanism/Error Analysis to fill page {page_limit} cleanly (NEVER pad with Limitations or Conclusion)"
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        } else if bp == page_limit {
            if let Some((last_w, has_float)) = last_body_info {
                let floor = if has_float {
                    LAST_BODY_PAGE_MIN_WORDS_WITH_FLOAT
                } else {
                    LAST_BODY_PAGE_MIN_WORDS_TEXT_ONLY
                };
                if last_w < floor {
                    let msg = format!(
                        "completeness.body_last_page_sparse: final body page (p.{page_limit}) has only {last_w} main-body words before References/exempt sections (floor {floor}); fill p.{page_limit} cleanly to ~90–100% with substantive Analysis/Ablations instead of leaving whitespace or padding with Limitations"
                    );
                    blocking_errors.push(msg.clone());
                    actionable_feedback.push(msg);
                }
            }
        }
    }

    if body_words < LONG_PAPER_MIN_BODY_WORDS {
        let msg = format!(
            "completeness.body_words_too_sparse: main body prose has {body_words} words (< {LONG_PAPER_MIN_BODY_WORDS}-word floor for {page_limit}-page CCF-A papers; 30-paper Best Paper median is {CORPUS_BEST_MAIN_BODY_WORDS_MEDIAN}); deepen Related Work, Method, and Experimental Analysis"
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if is_acl && limitations_inside_body {
        let msg = format!(
            "completeness.limitations_padding_body: ACL/ARR Limitations appears inside the counted {page_limit}-page body (before \\label{{{BODY_END_LABEL}}}); move \\section*{{Limitations}} strictly AFTER \\label{{{BODY_END_LABEL}}} so it cannot pad page {page_limit}"
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }
    if limitations_words == 0 {
        let msg = "completeness.limitations_missing: manuscript lacks an explicit Limitations section or paragraph".to_string();
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    } else {
        let lim_cap = if is_acl {
            LIMITATIONS_MAX_WORDS_ACL_EXEMPT
        } else {
            LIMITATIONS_MAX_WORDS_IN_BODY
        };
        if limitations_words > lim_cap {
            let msg = format!(
                "completeness.limitations_too_long: Limitations has {limitations_words} words (> {lim_cap}-word concise CCF-A norm); tighten Limitations so it states concrete boundaries sharply without padding or diluting the paper"
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        } else if !is_acl && limitations_share_pct > LIMITATIONS_MAX_BODY_SHARE_PCT {
            let msg = format!(
                "completeness.limitations_too_long: Limitations accounts for {limitations_share_pct:.1}% of main body (> {LIMITATIONS_MAX_BODY_SHARE_PCT:.1}% ceiling); keep Limitations compact and devote main pages to Method and Experiments"
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        } else if limitations_words < LIMITATIONS_MIN_WORDS {
            warnings.push(format!(
                "completeness.limitations_thin: Limitations has only {limitations_words} words (< {LIMITATIONS_MIN_WORDS}); state concrete scope boundaries"
            ));
        }
    }

    let separate_supplementary_venue = venue_forbids_inline_appendix(&venue);
    if !has_appendix {
        if !separate_supplementary_venue {
            let msg = format!(
                "completeness.appendix_missing: CCF-A long submission lacks an \\appendix; add a substantive >= {LONG_PAPER_MIN_APPENDIX_PAGES}-page appendix (proofs/formal details, full hyperparameters & compute, extended per-seed/ablation tables, qualitative error cases)"
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        }
    } else if !separate_supplementary_venue {
        if let Some(ap) = appendix_pages {
            if ap < LONG_PAPER_MIN_APPENDIX_PAGES {
                let msg = format!(
                    "completeness.appendix_too_short: Appendix spans only {ap} page(s) (< {LONG_PAPER_MIN_APPENDIX_PAGES}-page CCF-A completeness floor); enrich with complete proofs/derivations, full hyperparameter/compute tables, per-seed/per-family breakdown tables, and qualitative case/failure analyses"
                );
                blocking_errors.push(msg.clone());
                actionable_feedback.push(msg);
            }
        }
        if appendix_sections < LONG_PAPER_MIN_APPENDIX_SECTIONS
            || appendix_words < LONG_PAPER_MIN_APPENDIX_WORDS
        {
            let msg = format!(
                "completeness.appendix_thin: Appendix has {appendix_sections} section(s) and {appendix_words} words (require >= {LONG_PAPER_MIN_APPENDIX_SECTIONS} sections and >= {LONG_PAPER_MIN_APPENDIX_WORDS} words of verifiable technical detail)"
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        }
        if appendix_artifacts < LONG_PAPER_MIN_APPENDIX_ARTIFACTS {
            let msg = format!(
                "completeness.appendix_lacks_artifacts: Appendix has only {appendix_artifacts} table/figure/algorithm/proof environment(s) (require >= {LONG_PAPER_MIN_APPENDIX_ARTIFACTS})"
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        }
        if appendix_pillars_present.len() < 3 {
            let msg = format!(
                "completeness.appendix_missing_substance: Appendix covers only {}/4 CCF-A verification pillars (missing: {}); add missing verifiable tables/proofs/case studies",
                appendix_pillars_present.len(),
                appendix_pillars_missing.join(", ")
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        }
    }

    let mut section_anatomy = Vec::new();
    let share = |w: usize| -> f64 {
        if body_words > 0 {
            round1((w as f64) * 100.0 / (body_words as f64))
        } else {
            0.0
        }
    };

    let (abs_status, abs_fb) = if !(ABSTRACT_MIN_WORDS..=ABSTRACT_MAX_WORDS)
        .contains(&abstract_words)
    {
        let fb = format!(
                "completeness.section_abstract_length: Abstract has {abstract_words} words (target {ABSTRACT_MIN_WORDS}–{ABSTRACT_MAX_WORDS}w; CCF-A Best Paper median ~182w)"
            );
        blocking_errors.push(fb.clone());
        actionable_feedback.push(fb.clone());
        ("fail", Some(fb))
    } else {
        ("pass", None)
    };
    section_anatomy.push(SectionAnatomyEntry {
        section: "abstract".to_string(),
        words: abstract_words,
        share_pct: share(abstract_words),
        citations: count_inline_citations(&abstract_tex),
        target_min_words: Some(ABSTRACT_MIN_WORDS),
        target_max_words: Some(ABSTRACT_MAX_WORDS),
        corpus_median_words: Some(182),
        status: abs_status.to_string(),
        feedback: abs_fb,
    });

    let (intro_status, intro_fb) = if intro_words < LONG_PAPER_MIN_INTRO_WORDS {
        let fb = format!(
            "completeness.section_intro_thin: Introduction has {intro_words} words (< {LONG_PAPER_MIN_INTRO_WORDS}w; Best Paper median 632w, IQR 547–786w); sharpen motivation, gap against closest work, and concrete claim preview"
        );
        blocking_errors.push(fb.clone());
        actionable_feedback.push(fb.clone());
        ("fail", Some(fb))
    } else {
        ("pass", None)
    };
    section_anatomy.push(SectionAnatomyEntry {
        section: "introduction".to_string(),
        words: intro_words,
        share_pct: share(intro_words),
        citations: count_inline_citations(&intro_tex),
        target_min_words: Some(LONG_PAPER_MIN_INTRO_WORDS),
        target_max_words: Some(1_100),
        corpus_median_words: Some(632),
        status: intro_status.to_string(),
        feedback: intro_fb,
    });

    let (rw_status, rw_fb) = if related_words < LONG_PAPER_MIN_RELATED_WORK_WORDS
        || related_cites < LONG_PAPER_MIN_RELATED_WORK_CITATIONS
    {
        let fb = format!(
                "completeness.section_related_work_thin: Related Work has {related_words} words and {related_cites} distinct citation(s) (require >= {LONG_PAPER_MIN_RELATED_WORK_WORDS}w and >= {LONG_PAPER_MIN_RELATED_WORK_CITATIONS} citations; Best Paper median 555w, IQR 389–827w); organize by competing mechanisms and contrast explicitly with ours"
            );
        blocking_errors.push(fb.clone());
        actionable_feedback.push(fb.clone());
        ("fail", Some(fb))
    } else {
        ("pass", None)
    };
    section_anatomy.push(SectionAnatomyEntry {
        section: "related_work".to_string(),
        words: related_words,
        share_pct: share(related_words),
        citations: related_cites,
        target_min_words: Some(LONG_PAPER_MIN_RELATED_WORK_WORDS),
        target_max_words: Some(1_050),
        corpus_median_words: Some(555),
        status: rw_status.to_string(),
        feedback: rw_fb,
    });

    let (meth_status, meth_fb) = if method_words < LONG_PAPER_MIN_METHOD_WORDS {
        let fb = format!(
            "completeness.section_method_thin: Method/Theory has {method_words} words (< {LONG_PAPER_MIN_METHOD_WORDS}w; Best Paper median 1,803w, IQR 1,108–2,517w); deepen formalization, algorithmic intuition, and complexity/design tradeoffs"
        );
        blocking_errors.push(fb.clone());
        actionable_feedback.push(fb.clone());
        ("fail", Some(fb))
    } else {
        ("pass", None)
    };
    section_anatomy.push(SectionAnatomyEntry {
        section: "method_and_theory".to_string(),
        words: method_words,
        share_pct: share(method_words),
        citations: count_inline_citations(&method_tex),
        target_min_words: Some(LONG_PAPER_MIN_METHOD_WORDS),
        target_max_words: None,
        corpus_median_words: Some(1_803),
        status: meth_status.to_string(),
        feedback: meth_fb,
    });

    let (exp_status, exp_fb) = if exp_words < LONG_PAPER_MIN_EXPERIMENTS_WORDS {
        let fb = format!(
            "completeness.section_experiments_thin: Experiments & Analysis has {exp_words} words (< {LONG_PAPER_MIN_EXPERIMENTS_WORDS}w; Best Paper median 1,718w, IQR 1,206–2,020w); expand baseline protocol, ablations, error analysis, and causal takeaways"
        );
        blocking_errors.push(fb.clone());
        actionable_feedback.push(fb.clone());
        ("fail", Some(fb))
    } else {
        ("pass", None)
    };
    section_anatomy.push(SectionAnatomyEntry {
        section: "experiments_and_analysis".to_string(),
        words: exp_words,
        share_pct: share(exp_words),
        citations: count_inline_citations(&exp_tex),
        target_min_words: Some(LONG_PAPER_MIN_EXPERIMENTS_WORDS),
        target_max_words: None,
        corpus_median_words: Some(1_718),
        status: exp_status.to_string(),
        feedback: exp_fb,
    });

    let (concl_status, concl_fb) = if concl_words > LONG_PAPER_MAX_CONCLUSION_WORDS {
        let fb = format!(
            "completeness.section_conclusion_bloat: Conclusion has {concl_words} words (> {LONG_PAPER_MAX_CONCLUSION_WORDS}w ceiling); keep Conclusion crisp and never use it to pad the final page"
        );
        blocking_errors.push(fb.clone());
        actionable_feedback.push(fb.clone());
        ("fail", Some(fb))
    } else {
        ("pass", None)
    };
    section_anatomy.push(SectionAnatomyEntry {
        section: "conclusion".to_string(),
        words: concl_words,
        share_pct: share(concl_words),
        citations: count_inline_citations(&concl_tex),
        target_min_words: Some(60),
        target_max_words: Some(LONG_PAPER_MAX_CONCLUSION_WORDS),
        corpus_median_words: Some(160),
        status: concl_status.to_string(),
        feedback: concl_fb,
    });

    let lim_cap = if is_acl {
        LIMITATIONS_MAX_WORDS_ACL_EXEMPT
    } else {
        LIMITATIONS_MAX_WORDS_IN_BODY
    };
    let lim_ok = limitations_words > 0
        && limitations_words <= lim_cap
        && (!is_acl || !limitations_inside_body)
        && (is_acl || limitations_share_pct <= LIMITATIONS_MAX_BODY_SHARE_PCT);
    section_anatomy.push(SectionAnatomyEntry {
        section: "limitations".to_string(),
        words: limitations_words,
        share_pct: limitations_share_pct,
        citations: count_inline_citations(&lim_tex),
        target_min_words: Some(LIMITATIONS_MIN_WORDS),
        target_max_words: Some(lim_cap),
        corpus_median_words: Some(150),
        status: if lim_ok { "pass" } else { "fail" }.to_string(),
        feedback: if lim_ok {
            None
        } else {
            Some(format!(
                "Limitations={limitations_words}w ({limitations_share_pct:.1}% of body, inside_body={limitations_inside_body}); keep concise <= {lim_cap}w and never pad main pages"
            ))
        },
    });

    let app_ok = has_appendix
        && appendix_pages.is_none_or(|p| p >= LONG_PAPER_MIN_APPENDIX_PAGES)
        && appendix_sections >= LONG_PAPER_MIN_APPENDIX_SECTIONS
        && appendix_words >= LONG_PAPER_MIN_APPENDIX_WORDS
        && appendix_artifacts >= LONG_PAPER_MIN_APPENDIX_ARTIFACTS
        && appendix_pillars_present.len() >= 3;
    section_anatomy.push(SectionAnatomyEntry {
        section: "appendix".to_string(),
        words: appendix_words,
        share_pct: share(appendix_words),
        citations: count_inline_citations(app_raw),
        target_min_words: Some(LONG_PAPER_MIN_APPENDIX_WORDS),
        target_max_words: None,
        corpus_median_words: Some(2_500),
        status: if app_ok { "pass" } else { "fail" }.to_string(),
        feedback: if app_ok {
            None
        } else {
            Some(format!(
                "Appendix={appendix_pages:?}p, {appendix_sections} secs, {appendix_words}w, {appendix_artifacts} artifacts, missing pillars={appendix_pillars_missing:?}"
            ))
        },
    });

    let passed = blocking_errors.is_empty();
    ManuscriptCompletenessAudit {
        schema: COMPLETENESS_AUDIT_SCHEMA.to_string(),
        active: true,
        passed,
        venue,
        page_limit,
        body_pages,
        total_pages,
        last_body_page_words,
        body_words,
        limitations_words,
        limitations_share_pct,
        limitations_inside_body,
        has_appendix,
        appendix_pages,
        appendix_sections,
        appendix_words,
        appendix_artifacts,
        appendix_pillars_present,
        appendix_pillars_missing,
        section_anatomy,
        blocking_errors,
        warnings,
        actionable_feedback,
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

    fn repeat_words(stem: &str, count: usize) -> String {
        (0..count)
            .map(|i| format!("{stem}{i}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn completeness_blocks_underfilled_body_bloat_limitations_thin_rw_and_short_appendix() {
        let thin_tex = format!(
            "\\documentclass{{article}}\n\\begin{{document}}\n\
             \\begin{{abstract}}{}\\end{{abstract}}\n\
             \\section{{Introduction}}{}\n\
             \\section{{Related Work}}Only two citations \\citep{{a2024,b2025}} and short prose.\n\
             \\section{{Method}}{}\n\
             \\section{{Experiments}}{}\n\
             \\section{{Conclusion}}{}\n\
             \\paragraph{{Limitations.}}{}\n\
             \\label{{{BODY_END_LABEL}}}\n\
             \\bibliography{{refs}}\n\
             \\appendix\n\
             \\section{{Only One Short Proof}}Short proof.\n\
             \\end{{document}}",
            repeat_words("abs", 160),
            repeat_words("intro", 300),
            repeat_words("meth", 400),
            repeat_words("exp", 800),
            repeat_words("concl", 120),
            repeat_words("lim", 360),
        );
        let qa = serde_json::json!({
            "body_pages": 6,
            "total_pages": 9,
            "appendix_start_page": 9,
            "appendix_pages": 1,
        });
        let audit =
            audit_manuscript_completeness("ICML 2027", "long", 8, &thin_tex, &[], Some(&qa), None);
        assert!(audit.active);
        assert!(!audit.passed);
        let errs = audit.blocking_errors.join("\n");
        for code in [
            "completeness.body_underfill",
            "completeness.body_words_too_sparse",
            "completeness.limitations_too_long",
            "completeness.appendix_too_short",
            "completeness.appendix_thin",
            "completeness.section_related_work_thin",
            "completeness.section_intro_thin",
            "completeness.section_method_thin",
            "completeness.section_experiments_thin",
        ] {
            assert!(errs.contains(code), "missing {code} in:\n{errs}");
        }
    }

    #[test]
    fn completeness_blocks_acl_limitations_padding_inside_body() {
        let acl_pad = format!(
            "\\documentclass[11pt]{{article}}\n\\usepackage[review]{{acl}}\n\\begin{{document}}\n\
             \\begin{{abstract}}{}\\end{{abstract}}\n\
             \\section{{Introduction}}{}\n\
             \\section{{Related Work}}{} \\citep{{c1,c2,c3,c4,c5,c6,c7,c8,c9}}\n\
             \\section{{Method}}{}\n\
             \\section{{Experiments}}{}\n\
             \\section{{Conclusion}}{}\n\
             \\section*{{Limitations}}{}\n\
             \\label{{{BODY_END_LABEL}}}\n\
             \\bibliography{{refs}}\n\
             \\appendix\n\
             \\section{{Proofs}}\\begin{{proof}}{}\\end{{proof}}\n\
             \\section{{Reproducibility}}Hyperparameters, learning rate, random seed, RTX 3090 GPU compute. {}\n\
             \\section{{Extended Breakdown and Failure Cases}}\\begin{{table}}[t]x\\end{{table}} Qualitative failure case trace. {}\n\
             \\end{{document}}",
            repeat_words("abs", 180),
            repeat_words("intro", 550),
            repeat_words("rw", 420),
            repeat_words("meth", 950),
            repeat_words("exp", 1600),
            repeat_words("concl", 150),
            repeat_words("lim", 140),
            repeat_words("prf", 450),
            repeat_words("rep", 450),
            repeat_words("ext", 450),
        );
        let qa = serde_json::json!({
            "body_pages": 8,
            "total_pages": 15,
            "appendix_start_page": 11,
            "appendix_pages": 5,
        });
        let audit =
            audit_manuscript_completeness("ACL 2027", "long", 8, &acl_pad, &[], Some(&qa), None);
        assert!(!audit.passed);
        assert!(audit.limitations_inside_body);
        assert!(
            audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("completeness.limitations_padding_body")),
            "{:?}",
            audit.blocking_errors
        );
    }

    #[test]
    fn completeness_passes_full_well_balanced_ccfa_paper_with_rich_appendix() {
        let full_tex = format!(
            "\\documentclass{{article}}\n\\begin{{document}}\n\
             \\begin{{abstract}}{}\\end{{abstract}}\n\
             \\section{{Introduction}}{}\n\
             \\section{{Related Work}}{} \\citep{{c1,c2,c3,c4,c5,c6,c7,c8,c9,c10}}\n\
             \\section{{Method}}{}\n\
             \\section{{Experiments}}{}\n\
             \\section{{Conclusion}}{}\n\
             \\paragraph{{Limitations.}}{}\n\
             \\label{{{BODY_END_LABEL}}}\n\
             \\section*{{Impact Statement}}Societal impact.\n\
             \\bibliography{{refs}}\n\
             \\appendix\n\
             \\section{{Full Proofs}}\\begin{{proof}}{}\\end{{proof}}\n\
             \\section{{Hyperparameters and Compute}}Hyperparameters, batch size, random seed, RTX 3090 GPU VRAM. {}\n\
             \\section{{Extended Per-Seed Breakdown}}\\begin{{table}}[t]x\\end{{table}} Ablation sensitivity. {}\n\
             \\section{{Qualitative Failure Cases}}Failure case example trace and prompt. {}\n\
             \\end{{document}}",
            repeat_words("abs", 185),
            repeat_words("intro", 560),
            repeat_words("rw", 450),
            repeat_words("meth", 980),
            repeat_words("exp", 1650),
            repeat_words("concl", 150),
            repeat_words("lim", 145),
            repeat_words("prf", 420),
            repeat_words("rep", 420),
            repeat_words("ext", 420),
            repeat_words("qual", 420),
        );
        let qa = serde_json::json!({
            "body_pages": 8,
            "total_pages": 15,
            "appendix_start_page": 11,
            "appendix_pages": 5,
        });
        let mut fake_pages: Vec<String> = (1..=7).map(|_| repeat_words("body", 750)).collect();
        fake_pages.push(repeat_words("finalbody", 680));
        fake_pages.push("Impact Statement\nReferences\nRef 1".to_string());
        fake_pages.push("Ref 2".to_string());
        for a in 0..5 {
            fake_pages.push(format!("Appendix {}\n{}", a + 1, repeat_words("app", 600)));
        }
        let pdf_text = fake_pages.join("\x0c");
        let audit = audit_manuscript_completeness(
            "ICML 2027",
            "long",
            8,
            &full_tex,
            &[],
            Some(&qa),
            Some(&pdf_text),
        );
        assert!(audit.active);
        assert!(
            audit.passed,
            "expected clean CCF-A paper to pass, got errors: {:?}",
            audit.blocking_errors
        );
        assert_eq!(audit.appendix_pages, Some(5));
        assert_eq!(audit.appendix_pillars_present.len(), 4);
    }

    #[test]
    fn completeness_handles_nested_braces_and_inline_math_in_section_titles() {
        let tex = format!(
            "\\documentclass{{article}}\n\\begin{{document}}\n\
             \\begin{{abstract}}{}\\end{{abstract}}\n\
             \\section{{Introduction}}{}\n\
             \\section{{Related Work}}{} \\citep{{c1,c2,c3,c4,c5,c6,c7,c8,c9}}\n\
             \\section{{Method: Dual-Mode \\texorpdfstring{{\\ULPScope{{}}}}{{ULP-Scope}} Online Gating}}{}\n\
             \\section{{Scaling ($N=171$ to $956{{,}}566$) and $3{{\\times}}2$ Regimes}}{} Values $0.819 \\pm .025$ across $2.51\\mathrm{{B}}$ params.\n\
             \\section{{Conclusion}}{}\n\
             \\paragraph{{Limitations.}}{}\n\
             \\label{{{BODY_END_LABEL}}}\n\
             \\bibliography{{refs}}\n\
             \\appendix\n\
             \\section{{Proofs of \\cref{{thm:a}}}}\\begin{{proof}}{}\\end{{proof}}\n\
             \\section{{Hyperparameters and Compute ($35$ Runs)}}Hyperparameters, learning rate, seed, RTX 3090 GPU. {}\n\
             \\section{{Extended $3{{\\times}}2$ Breakdown}}\\begin{{table}}[t]x\\end{{table}} Qualitative failure case trace. {}\n\
             \\end{{document}}",
            repeat_words("abs", 180),
            repeat_words("intro", 500),
            repeat_words("rw", 400),
            repeat_words("meth", 900),
            repeat_words("exp", 1500),
            repeat_words("concl", 140),
            repeat_words("lim", 130),
            repeat_words("prf", 450),
            repeat_words("rep", 450),
            repeat_words("ext", 450),
        );
        let qa = serde_json::json!({
            "body_pages": 8,
            "total_pages": 15,
            "appendix_start_page": 11,
            "appendix_pages": 5,
        });
        let audit =
            audit_manuscript_completeness("ICML 2027", "long", 8, &tex, &[], Some(&qa), None);
        assert!(
            audit.passed,
            "nested-brace section headers must not invert math mode or drop words: {:?}",
            audit.blocking_errors
        );
        assert_eq!(audit.appendix_sections, 3);
        let exp_entry = audit
            .section_anatomy
            .iter()
            .find(|s| s.section == "experiments_and_analysis")
            .unwrap();
        assert!(
            exp_entry.words >= 1500,
            "expected >= 1500 experiment words, got {}",
            exp_entry.words
        );
    }
}
