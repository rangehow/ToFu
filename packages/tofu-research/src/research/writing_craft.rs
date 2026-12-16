//! Empirically grounded CCF-A academic writing-craft blueprints, deterministic
//! anti-AI-slop & transition-stuffing linting, depth/density auditing, and
//! reviewer checklists.
//!
//! Calibrated against:
//! - `docs/CCFA_CORPUS_ANALYSIS.md` (127 high-citation CCF-A papers, 1.16M body words)
//! - 30 real 2023–2026 CCF-A Best Paper / Outstanding / Oral manuscripts
//!   (median 5,502 body words, 8 figures, 3 tables, 12 display equations, 64 citations,
//!   active agency 2.57/1k, causal reasoning 2.66/1k, additive filler transitions
//!   `crucially` 0.01 / `importantly` 0.12 / `furthermore` 0.26 / `notably` 0.27 /
//!   `additionally` 0.33 / `moreover` 0.37 per 1k words)
//! - `docs/PAPER_STYLE_EVIDENCE.md`:
//!   Never bans calibrated scientific hedging (`suggests`, `likely`, `may`,
//!   `indicates`, `under these assumptions`).

use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

/// Strip unescaped `%...` line comments and math spans (`$...$`, `\[...\]`,
/// `\begin{equation}...\end{equation}`, `\begin{align}...\end{align}`) so prose
/// lints operate exclusively on natural-language prose.
fn prose_only_view(latex: &str) -> String {
    let mut no_comments = String::with_capacity(latex.len());
    for line in latex.lines() {
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'%' && (i == 0 || bytes[i - 1] != b'\\') {
                cut = i;
                break;
            }
        }
        no_comments.push_str(&line[..cut]);
        no_comments.push('\n');
    }

    static RE_MATH_ENV: OnceLock<Regex> = OnceLock::new();
    let re_env = RE_MATH_ENV.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{(?:equation|align|gather|multline|flalign|eqnarray)\*?\}.*?\\end\{(?:equation|align|gather|multline|flalign|eqnarray)\*?\}")
            .expect("valid static regex: math_env")
    });
    let step1 = re_env.replace_all(&no_comments, " ");

    static RE_DISPLAY_MATH: OnceLock<Regex> = OnceLock::new();
    let re_disp = RE_DISPLAY_MATH
        .get_or_init(|| Regex::new(r"(?s)\\\[.*?\\\]").expect("valid static regex: display_math"));
    let step2 = re_disp.replace_all(&step1, " ");

    // Strip inline $...$ (ignoring escaped \$).
    let mut out = String::with_capacity(step2.len());
    let chars: Vec<char> = step2.chars().collect();
    let mut i = 0;
    let mut in_math = false;
    while i < chars.len() {
        if chars[i] == '\\' && i + 1 < chars.len() && chars[i + 1] == '$' {
            if !in_math {
                out.push_str("\\$");
            }
            i += 2;
            continue;
        }
        if chars[i] == '$' {
            in_math = !in_math;
            out.push(' ');
            i += 1;
            continue;
        }
        if !in_math {
            out.push(chars[i]);
        }
        i += 1;
    }
    out
}

/// Deterministic academic prose lint returning concrete, repairable findings.
/// Calibrated for zero false positives on genuine human CCF-A prose while
/// catching AI-slop clichés, defensive fences, universal overclaims, generic
/// abstract throat-clearing, internal pipeline leaks, and placeholders.
pub fn lint_academic_prose(section_id: &str, latex: &str) -> Vec<String> {
    let mut findings = Vec::new();
    let prose = prose_only_view(latex);
    let lower = prose.to_lowercase();
    let sid = section_id.trim().to_lowercase();

    // 1. Generic abstract throat-clearing opener (0/122 = 0.0% in high-citation CCF-A corpus).
    if sid == "abstract" {
        let trimmed = lower.trim_start();
        for opener in [
            "in recent years",
            "with the rapid development",
            "with the rapid advancement",
            "with the rapid growth",
            "in the era of",
            "recently, deep learning has",
            "recently, large language models have",
        ] {
            if trimmed.starts_with(opener) {
                findings.push(format!(
                    "abstract opens with generic throat-clearing ({opener:?}); start directly with the concrete technical problem, insight, or method"
                ));
                break;
            }
        }
    }

    // 2. Empirically near-zero-in-CCF-A AI-slop clichés & template boilerplate
    // (0.00–0.34 / 100k words in 1.16M-word human CCF-A corpus).
    const AI_SLOP_PHRASES: &[&str] = &[
        "delve into",
        "delves into",
        "delving into",
        "rich tapestry",
        "tapestry of",
        "ever-evolving",
        "in the rapidly evolving",
        "in today's era",
        "game-changer",
        "game-changing",
        "a myriad of",
        "testament to",
        "seamlessly integrates",
        "seamlessly combines",
        "plays a pivotal role",
        "pivotal role in",
        "unlock the potential",
        "unlocks the potential",
        "pave the way for",
        "paving the way for",
        "paramount importance",
        "groundbreaking advancement",
        "revolutionizes the field",
        "underscore the importance",
        "underscores the importance",
        "it is worth noting that",
        "holistic framework",
        "a comprehensive exploration",
        "sheds light on",
        "garnered significant attention",
        "attracted widespread attention",
        "formidable challenge",
        "embark on",
        "cutting-edge solution",
        "serves as a catalyst",
        "intricate interplay",
        "in the realm of",
        "it is imperative to",
        "in light of the aforementioned",
        "meticulously designed",
    ];
    for phrase in AI_SLOP_PHRASES {
        if lower.contains(phrase) {
            findings.push(format!(
                "AI-slop cliché {phrase:?} detected; replace with concrete technical prose"
            ));
        }
    }

    // 3. Defensive fence clichés (exempting `limitations` and `conclusion` where scope boundaries belong).
    // Note: calibrated scientific hedging (`suggests`, `likely`, `may`, `indicates`) is intentionally NOT flagged.
    if !matches!(
        sid.as_str(),
        "limitations" | "limitation" | "conclusion" | "broader_impact"
    ) {
        const DEFENSIVE_FENCES: &[&str] = &[
            "we do not claim",
            "we make no claim",
            "is not intended to",
            "only a first step",
            "just a preliminary step",
            "merely a proof of concept",
            "we leave this to future work",
            "we leave these to future work",
        ];
        for fence in DEFENSIVE_FENCES {
            if lower.contains(fence) {
                findings.push(format!(
                    "defensive fence phrase {fence:?} outside limitations; state exact scope or evidence directly"
                ));
            }
        }
    }

    // 4. Universal overclaims (unscientific anywhere).
    const OVERCLAIMS: &[&str] = &[
        "always outperforms",
        "universally outperforms",
        "universally superior",
        "completely solves",
        "never fails",
        "in all possible cases",
        "guarantees optimal performance",
        "eliminates all errors",
    ];
    for overclaim in OVERCLAIMS {
        if lower.contains(overclaim) {
            findings.push(format!(
                "universal overclaim {overclaim:?}; bound the statement to tested benchmarks, regimes, or assumptions"
            ));
        }
    }

    // 5. Internal pipeline artifact leaks.
    const PIPELINE_LEAKS: &[&str] = &[
        "dossier",
        "fact_id",
        "experiment_requests",
        "writer_model",
        "judge_model",
        "tofu-pipeline",
        "project lead",
    ];
    for leak in PIPELINE_LEAKS {
        if lower.contains(leak) {
            findings.push(format!(
                "internal pipeline term {leak:?} leaked into manuscript prose; remove"
            ));
        }
    }

    // 6. Unfinished placeholders.
    static RE_PLACEHOLDER: OnceLock<Regex> = OnceLock::new();
    let re_ph = RE_PLACEHOLDER.get_or_init(|| {
        Regex::new(r"\b(?:TBD|TODO|FIXME|XXX)\b").expect("valid static regex: placeholder")
    });
    if let Some(m) = re_ph.find(&prose) {
        findings.push(format!(
            "unfinished placeholder {:?} found in section {section_id}",
            m.as_str()
        ));
    }

    // 7. Raw Unicode em-dash in LaTeX prose (should use `---` or crisp punctuation, and avoid dash overuse).
    if prose.contains('\u{2014}') {
        findings.push(
            "raw Unicode em-dash (—) in LaTeX prose; use concise punctuation or LaTeX `---` sparingly"
                .to_string(),
        );
    }

    // 8. Additive transition stuffing (empirically 0.01–0.37/1k words each across 30 real
    // 2023–2026 CCF-A Best/Outstanding papers; combined median ~1.36/1k words).
    // Flag only clear overuse (>= 3 occurrences AND > 6.0 per 1,000 words in >= 150-word sections).
    let words: Vec<&str> = lower.split_whitespace().collect();
    if words.len() >= 150 {
        static RE_FILLER_TRANS: OnceLock<Regex> = OnceLock::new();
        let re_trans = RE_FILLER_TRANS.get_or_init(|| {
            Regex::new(r"\b(?:furthermore|moreover|additionally|notably|crucially|importantly)\b")
                .expect("valid static regex: filler_trans")
        });
        let hits = re_trans.find_iter(&lower).count();
        let rate_per_1k = (hits as f64) * 1000.0 / (words.len() as f64);
        if hits >= 3 && rate_per_1k > 6.0 {
            findings.push(format!(
                "additive transition stuffing ({hits} occurrences of furthermore/moreover/additionally/notably/crucially/importantly in {} words = {rate_per_1k:.1}/1k vs. Best Paper median 1.4/1k); replace additive padding with causal/contrastive links (because, since, whereas, however)",
                words.len()
            ));
        }
    }

    findings
}

/// Count plain natural-language prose words in a LaTeX section (excluding comments,
/// LaTeX command names, and math blocks).
pub fn count_prose_words(latex: &str) -> usize {
    let prose = prose_only_view(latex);
    static RE_CMD: OnceLock<Regex> = OnceLock::new();
    let re_cmd = RE_CMD
        .get_or_init(|| Regex::new(r"\\[A-Za-z@]+\*?").expect("valid static regex: latex_cmd"));
    let cleaned = re_cmd.replace_all(&prose, " ");
    cleaned
        .split_whitespace()
        .filter(|tok| tok.chars().any(|c| c.is_ascii_alphanumeric()))
        .count()
}

/// Audit whole-manuscript depth, cross-reference coverage, mathematical formalism,
/// citation density, and causal explanation density against the 30-paper 2023–2026
/// CCF-A Best Paper empirical profile (median 5,502 body words, 12 display equations,
/// 9.6 citations/1k, 2.66 causal markers/1k, zero orphan figures/tables).
pub fn audit_manuscript_depth(
    sections: &[Value],
    page_limit: u64,
    expected_labels: &[String],
) -> Value {
    let mut warnings: Vec<String> = Vec::new();
    let mut section_words: serde_json::Map<String, Value> = serde_json::Map::new();
    let mut total_body_words = 0usize;
    let mut method_equations = 0usize;
    let mut all_body = String::new();

    static RE_EQ: OnceLock<Regex> = OnceLock::new();
    let re_eq = RE_EQ.get_or_init(|| {
        Regex::new(r"\\begin\{(?:equation|align|gather|multline)\*?\}|\\\[|\$\$")
            .expect("valid static regex: display_eq")
    });
    static RE_CITE: OnceLock<Regex> = OnceLock::new();
    let re_cite = RE_CITE
        .get_or_init(|| Regex::new(r"\\cite[a-zA-Z*]*\{").expect("valid static regex: cite_cmd"));
    static RE_CAUSAL: OnceLock<Regex> = OnceLock::new();
    let re_causal = RE_CAUSAL.get_or_init(|| {
        Regex::new(r"(?i)\b(?:because|since|therefore|thus|due to|arises from|driven by|stems from|leads to|induces)\b")
            .expect("valid static regex: causal_markers")
    });
    static RE_REF: OnceLock<Regex> = OnceLock::new();
    let re_ref = RE_REF.get_or_init(|| {
        Regex::new(r"\\(?:ref|eqref|autoref|cref|Cref)\{([^}]+)\}")
            .expect("valid static regex: ref_cmd")
    });

    for sec in sections {
        let sid = sec["id"].as_str().unwrap_or("").trim().to_lowercase();
        let latex = sec["latex"].as_str().unwrap_or("");
        let wc = count_prose_words(latex);
        section_words.insert(sid.clone(), json!(wc));
        if sid != "abstract" {
            total_body_words += wc;
            all_body.push_str(latex);
            all_body.push('\n');
        }
        if sid == "method" || sid.contains("method") || sid.contains("approach") {
            method_equations += re_eq.find_iter(latex).count();
        }
        if sid == "abstract" && !(80..=300).contains(&wc) {
            warnings.push(format!(
                "abstract length is {wc} words (CCF-A sweet spot: 150–230 words)"
            ));
        }
    }

    // Calibrated depth floor scaled to venue page limit (~550–650 words/page in 8–9 page Best Papers).
    let expected_min_words = ((page_limit.clamp(4, 12) as usize) * 320).min(2800);
    if total_body_words < expected_min_words {
        warnings.push(format!(
            "manuscript body has {total_body_words} words (< {expected_min_words}-word CCF-A depth baseline for a {page_limit}-page venue; Best Paper median is 5,502 words); expand Method derivations, experimental analysis, and ablations"
        ));
    }

    if method_equations == 0 {
        warnings.push(
            "method section has 0 display equations (Best Paper median: 12); formalize the core mechanism with numbered \\begin{equation} blocks".to_string(),
        );
    }

    // Verify EVERY generated/planned figure, table, or algorithm label is referenced in prose.
    let referenced: HashSet<String> = re_ref
        .captures_iter(&all_body)
        .map(|c| c[1].trim().to_string())
        .collect();
    let mut unreferenced_labels: Vec<String> = Vec::new();
    for raw_lbl in expected_labels {
        let lbl = raw_lbl.split_whitespace().next().unwrap_or("").trim();
        if !lbl.is_empty() && !referenced.contains(lbl) {
            unreferenced_labels.push(lbl.to_string());
        }
    }
    if !unreferenced_labels.is_empty() {
        warnings.push(format!(
            "orphan visual/table labels never referenced via \\ref{{...}} in prose: {unreferenced_labels:?}"
        ));
    }

    let cite_count = re_cite.find_iter(&all_body).count();
    let cite_per_1k = if total_body_words > 0 {
        (cite_count as f64) * 1000.0 / (total_body_words as f64)
    } else {
        0.0
    };
    if total_body_words >= 800 && cite_count < 6 {
        warnings.push(format!(
            "low citation engagement ({cite_count} inline citations = {cite_per_1k:.1}/1k words vs. Best Paper median 9.6/1k); ground claims and baselines in listed references"
        ));
    }

    let prose_all = prose_only_view(&all_body);
    let causal_count = re_causal.find_iter(&prose_all).count();
    let causal_per_1k = if total_body_words > 0 {
        (causal_count as f64) * 1000.0 / (total_body_words as f64)
    } else {
        0.0
    };
    if total_body_words >= 800 && causal_count < 3 {
        warnings.push(format!(
            "thin causal explanation density ({causal_count} causal markers = {causal_per_1k:.1}/1k vs. Best Paper median 2.66/1k); explain WHY the mechanism works and WHY baselines fail"
        ));
    }

    json!({
        "passed": warnings.is_empty(),
        "total_body_words": total_body_words,
        "section_words": section_words,
        "method_display_equations": method_equations,
        "inline_citations": cite_count,
        "citations_per_1k": (cite_per_1k * 10.0).round() / 10.0,
        "causal_markers_per_1k": (causal_per_1k * 10.0).round() / 10.0,
        "unreferenced_labels": unreferenced_labels,
        "warnings": warnings,
    })
}

/// Authoritative CCF-A section writing blueprint calibrated against high-citation
/// NeurIPS/ICML/ICLR/CVPR/ACL LaTeX papers.
pub fn section_writing_blueprint(section_id: &str, venue_label: &str) -> String {
    let venue = if venue_label.trim().is_empty() {
        "a top CCF-A conference (NeurIPS/ICML/ICLR/CVPR/ACL)"
    } else {
        venue_label.trim()
    };
    let body = match section_id.trim().to_lowercase().as_str() {
        "abstract" => {
            "Target length: 150–215 words in ONE tight, self-contained paragraph (Best Paper median: 185w):\n\
             1. Sentence 1: Direct substantive technical hook or immediate method introduction (NEVER start with \"In recent years\" or \"With the rapid development\").\n\
             2. Sentences 2–3: Pinpoint the structural flaw or shared assumption in existing SOTA.\n\
             3. Sentences 4–5: State our exact core mechanism and formal insight clearly.\n\
             4. Final 1–2 sentences: Report concrete headline numbers from the dossier (absolute score + relative gain over strongest baseline + efficiency/latency/memory if measured) with calibrated scope."
        }
        "introduction" => {
            "Target length: 550–800 words (Best Paper median: 632w) with unmistakable CCF-A reviewer flow:\n\
             - Paragraph 1 (Problem & Stakes): Concrete motivating problem and why it matters scientifically/practically.\n\
             - Paragraph 2 (Structural Bottleneck in Prior Art): Name the closest prior paradigms with \\citep{...} and explain the exact shared assumption or causal mechanism causing them to fail (use causal links: because, due to, arises from).\n\
             - Paragraph 3 (Our Insight & Mechanism): Introduce our key principle cleanly and explicitly walk through Figure~\\ref{fig:overview} (if present) so the paradigm contrast is immediately visual.\n\
             - Paragraph 4 (Summary of Contributions): 3–4 crisp bulleted or \\paragraph{...} contributions: (1) formal insight/mechanism + Theorem/Algorithm ref, (2) architecture/implementation property, (3) empirical headline gains with exact sourced numbers across benchmarks, (4) distinguishing ablation/diagnostic takeaway. Avoid additive filler (furthermore/moreover/crucially)."
        }
        "related_work" => {
            "Target length: 450–750 words (Best Paper median: 555w) organized into 2–3 thematic \\paragraph{...} clusters grouped by underlying mechanism or assumption (NEVER a flat chronological laundry list):\n\
             - For each cluster, synthesize what prior works assume with \\citep{...}/\\citet{...} and explain causally why that assumption breaks in our target regime.\n\
             - End each cluster with a crisp 1-sentence contrast stating the exact mechanism-level difference of our approach relative to the closest named 2024–2026 citations."
        }
        "method" => {
            "Target length: 1,100–2,000 words (~30–35% of paper; Best Paper median: 1,803w, 12 display equations):\n\
             - \\subsection{Problem Formulation and Notation}: Define inputs, outputs, objective, and every symbol strictly matching the shared notation glossary.\n\
             - \\subsection{Key Insight and Mechanism}: Motivate *why* existing approaches break with a concrete diagnostic or decomposition, reference Figure~\\ref{fig:overview} / Figure~\\ref{fig:pipeline} (if present), and present exact numbered equations (`\\begin{equation}`) defining every component of our operator.\n\
             - \\subsection{Algorithm, Theoretical Properties, and Complexity}: Reference Algorithm~\\ref{alg:...} (if present), state a concise Proposition/Theorem (or invariant/error bound) with explicit assumptions, plus exact asymptotic time and memory complexity so reviewers see zero hidden overhead."
        }
        "experiments" => {
            "Target length: 1,200–1,900 words (~30% of paper; Best Paper median: 1,718w) with strong narrative signposting via \\paragraph{...}:\n\
             - \\subsection{Experimental Setup}: Benchmarks, strong contemporary baselines with \\citep{...}, exact evaluation metrics, hardware/compute, and uncertainty/seed protocol.\n\
             - \\subsection{Main Results}: Lead with the core analytical takeaway FIRST, then dissect Table~\\ref{tab:main} citing exact sourced numbers (with $\\pm$ uncertainty if provided) and contrasting both quality and efficiency trade-offs.\n\
               * BAD (passive recitation): \"Table 1 shows that Ours gets 82.1, SnapKV gets 63.4, and H2O gets 54.6.\"\n\
               * GOOD (analytical synthesis): \"Table~\\ref{tab:main} shows that \\textsc{SpecFold} retains 96.8\\% of Full-KV QA quality at 12.5\\% memory (+18.7 points over SnapKV), because preserving the key-value Gram operator eliminates the long-range retrieval cliff that degrades eviction heuristics beyond 32K tokens.\"\n\
             - \\subsection{Ablation Studies and Analysis}: Explicitly discuss EVERY generated figure and table (`Figure~\\ref{...}`, `Table~\\ref{...}`), isolate each component via distinguishing ablations, and explain *why* sensitivity, scaling, and qualitative regimes behave as observed."
        }
        "limitations" | "limitation" => {
            if crate::research::venue::venue_is_acl_family(venue) {
                "Limitations (ACL/ARR mandatory unnumbered \\section*{Limitations}, placed AFTER Conclusion and BEFORE References, exempt from the 8-page long / 4-page short content limit; target 180–320 words):\n\
                 - Name specific linguistic/domain/scale regimes, theoretical assumptions, evaluation datasets, or compute boundaries where gains shrink or fail.\n\
                 - NEVER smuggle extra experimental tables, figures, or main results into Limitations (ACL desk-reject policy).\n\
                 - Distinguish verified empirical boundaries from open extensions cleanly without apologetic filler."
            } else {
                "Limitations (target length: 180–320 words; Best Paper median: 293w with Conclusion) — honest, concrete, valued highly by CCF-A PCs:\n\
                 - Name specific technical regimes, theoretical assumptions, or compute/data boundaries where gains shrink or fail.\n\
                 - Distinguish verified empirical boundaries from open extensions without apologetic filler."
            }
        }
        "ethics" | "ethics_statement" | "ethical_considerations" => {
            "Ethics Statement / Ethical Considerations (unnumbered \\section*{Ethics Statement} placed after Limitations and before References; exempt from ACL/ARR page limit; target 100–220 words):\n\
             - Address data licensing/privacy, potential dual-use or misuse risks, demographic/language coverage biases, and annotator/compute transparency concretely (aligning with the ARR Responsible NLP Checklist)."
        }
        "conclusion" => {
            "Conclusion (target length: 160–260 words in 1–2 tight paragraphs):\n\
             - Synthesize the conceptual shift and verified empirical takeaway without copying the abstract verbatim.\n\
             - Close with 1–2 concrete forward-looking scientific implications grounded in your findings."
        }
        _ => {
            "Write clear, direct, publication-grade LaTeX prose using \\paragraph{...} signposting, active agency ('we show/find/observe'), causal reasoning ('because/due to/arises from'), consistent notation, concrete sourced evidence, and calibrated scientific claims."
        }
    };
    let acl_note = if crate::research::venue::venue_is_acl_family(venue) {
        "\nACL/ARR discipline: two-column 11pt A4 layout (wrap wide equations in \\begin{aligned}); use \\citet{...} when authors are grammatical subjects and \\citep{...} for parenthetical citations; keep main body (Intro through Conclusion) strictly within the page limit; document hyperparameters, seeds, and hardware for ARR Reproducibility."
    } else {
        ""
    };
    format!("Target venue: {venue}.\n{body}{acl_note}")
}

/// Eight substantive CCF-A review criteria used in the critique stage.
pub fn ccfa_critique_checklist() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "story_hook",
            "Abstract and Introduction open directly with a concrete technical problem and clear mechanism insight (no generic 'In recent years' throat-clearing)",
        ),
        (
            "mechanism_novelty",
            "Novelty is positioned against closest named 2024–2026 neighbors with a concrete mechanism-level delta (not an A+B stitch)",
        ),
        (
            "claims_evidence_alignment",
            "Every quantitative claim is supported by the evidence table and dossier facts with zero invented numbers",
        ),
        (
            "formal_notation_clarity",
            "Method formulation, equations, and symbols are consistent, self-contained, and clearly explain WHY the mechanism works",
        ),
        (
            "ablation_statistical_rigor",
            "Experiments report strong baselines, distinguishing ablations isolating the core mechanism, and uncertainty/efficiency accounting",
        ),
        (
            "visual_table_quality",
            "Every referenced figure, table, and citation is discussed with explicit analytical takeaways rather than passive restatement",
        ),
        (
            "calibrated_human_prose",
            "Prose reads like a top human CCF-A author: direct, well-signposted, free of AI-slop clichés, defensive fences, and universal overclaims",
        ),
        (
            "honest_limitations",
            "Concrete technical limitations, failure regimes, and scope boundaries are explicitly stated",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lint_allows_calibrated_hedging_and_clean_ccfa_prose() {
        let clean = "Attention routing reduces memory bandwidth by 38.4\\% on long-context decoding. \
            These results suggest that spectral rank collapse may drive the degradation observed in \\citet{vaswani2017}, \
            and likely generalizes under standard Lipschitz assumptions ($\\|x_t\\|_2 \\le L$).";
        assert!(lint_academic_prose("experiments", clean).is_empty());
    }

    #[test]
    fn lint_catches_abstract_throat_clearing_and_ai_slop() {
        let bad_abs = "In recent years, deep learning has achieved a rich tapestry of breakthroughs \
            and seamlessly integrates into a myriad of tasks. Our method always outperforms all baselines.";
        let issues = lint_academic_prose("abstract", bad_abs);
        assert!(issues.iter().any(|s| s.contains("throat-clearing")));
        assert!(issues.iter().any(|s| s.contains("rich tapestry")));
        assert!(issues.iter().any(|s| s.contains("seamlessly integrates")));
        assert!(issues.iter().any(|s| s.contains("universal overclaim")));
    }

    #[test]
    fn lint_exempts_fences_in_limitations_only() {
        let txt = "We do not claim universal convergence beyond convex objectives.";
        let method_issues = lint_academic_prose("method", txt);
        assert!(
            method_issues
                .iter()
                .any(|s| s
                    .contains("defensive fence phrase \"we do not claim\" outside limitations")),
            "expected defensive fence finding, got: {method_issues:?}"
        );
        assert!(lint_academic_prose("limitations", txt).is_empty());
        assert!(lint_academic_prose("conclusion", txt).is_empty());
    }

    #[test]
    fn lint_catches_pipeline_leaks_placeholders_and_raw_em_dash() {
        let leaked = "Numbers come from dossier fact_id 12 generated by writer_model — TBD soon.";
        let issues = lint_academic_prose("experiments", leaked);
        assert!(issues
            .iter()
            .any(|s| s.contains("internal pipeline term \"dossier\"")));
        assert!(issues
            .iter()
            .any(|s| s.contains("internal pipeline term \"fact_id\"")));
        assert!(issues
            .iter()
            .any(|s| s.contains("internal pipeline term \"writer_model\"")));
        assert!(issues
            .iter()
            .any(|s| s.contains("unfinished placeholder \"TBD\"")));
        assert!(issues.iter().any(|s| s.contains("raw Unicode em-dash")));

        // Escaped dollar signs remain prose and are still checked; math environments are stripped
        let escaped_dollar =
            r"Costs \$5 and uses a myriad of steps \begin{equation}\text{TODO}\end{equation}.";
        let dollar_issues = lint_academic_prose("method", escaped_dollar);
        assert!(dollar_issues.iter().any(|s| s.contains("a myriad of")));
        assert!(!dollar_issues.iter().any(|s| s.contains("TODO")));
    }

    #[test]
    fn lint_ignores_comments_and_math_mode() {
        let txt = "% TODO: remove rich tapestry in comment\nWe evaluate $\\text{TODO}_1$ with exact precision.";
        assert!(lint_academic_prose("method", txt).is_empty());
    }

    #[test]
    fn blueprints_emit_section_specific_latex_structure_and_venue_fallback() {
        let expected_directives: &[(&str, &str)] = &[
            ("abstract", "NEVER start with \"In recent years\""),
            ("introduction", r"\citep{...}"),
            ("related_work", r"\paragraph{...}"),
            ("method", r"\subsection{Problem Formulation and Notation}"),
            ("experiments", r"\subsection{Ablation Studies and Analysis}"),
            ("limitations", "Limitations"),
            ("conclusion", "Conclusion"),
            ("appendix_extra", r"\paragraph{...}"),
        ];
        for &(sid, directive) in expected_directives {
            let bp = section_writing_blueprint(sid, "NeurIPS 2026");
            assert!(
                bp.starts_with("Target venue: NeurIPS 2026.\n"),
                "missing venue prefix for {sid}: {bp}"
            );
            assert!(
                bp.contains(directive),
                "blueprint for {sid} missing directive {directive:?}: {bp}"
            );
        }
        // Blank venue falls back to default CCF-A label
        let fallback_bp = section_writing_blueprint("method", "   ");
        assert!(fallback_bp.starts_with("Target venue: a top CCF-A conference"));
    }

    #[test]
    fn critique_checklist_covers_unique_substantive_review_criteria() {
        let list = ccfa_critique_checklist();
        let keys: std::collections::HashSet<&str> = list.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys.len(), list.len(), "duplicate critique criterion keys");
        for required_key in [
            "story_hook",
            "mechanism_novelty",
            "claims_evidence_alignment",
            "formal_notation_clarity",
            "ablation_statistical_rigor",
            "visual_table_quality",
            "calibrated_human_prose",
            "honest_limitations",
        ] {
            let (_, desc) = list
                .iter()
                .find(|(k, _)| *k == required_key)
                .unwrap_or_else(|| panic!("missing required critique criterion {required_key}"));
            assert!(
                !desc.trim().is_empty(),
                "empty critique description for {required_key}"
            );
        }
    }

    #[test]
    fn lint_catches_additive_transition_stuffing_without_banning_normal_prose() {
        // 160 words stuffed with 4 filler transitions (~25/1k vs Best Paper 1.4/1k).
        let padding = "we evaluate streaming spectral compression across long sequences on benchmark tasks with consistent seeds. ".repeat(12);
        let stuffed = format!(
            "Furthermore, {padding} Moreover, the memory drops sharply. Additionally, latency falls. Crucially, accuracy stays high."
        );
        let issues = lint_academic_prose("experiments", &stuffed);
        assert!(
            issues
                .iter()
                .any(|s| s.contains("additive transition stuffing")),
            "expected stuffing warning, got {issues:?}"
        );
        // Normal prose with 1 transition passes cleanly.
        let clean =
            format!("Moreover, {padding} Because Gram energy is conserved, accuracy remains flat.");
        assert!(
            lint_academic_prose("experiments", &clean).is_empty(),
            "{:?}",
            lint_academic_prose("experiments", &clean)
        );
    }

    #[test]
    fn depth_audit_flags_orphan_floats_and_missing_equations() {
        let secs = vec![
            json!({"id": "abstract", "latex": "Short stub."}),
            json!({"id": "method", "latex": "We compress cache entries without equations."}),
            json!({"id": "experiments", "latex": "See Table~\\ref{tab:main} for numbers."}),
        ];
        let audit = audit_manuscript_depth(&secs, 8, &["fig:overview".into(), "tab:main".into()]);
        assert_eq!(audit["passed"], false);
        assert_eq!(audit["unreferenced_labels"], json!(["fig:overview"]));
        assert_eq!(audit["method_display_equations"], 0);
    }

    #[test]
    fn lint_catches_expanded_ai_boilerplate_while_preserving_calibrated_hedging() {
        let bad =
            "This domain has garnered significant attention and poses a formidable challenge. \
            Our meticulous analysis reveals an intricate interplay in the realm of NLP.";
        let issues = lint_academic_prose("introduction", bad);
        assert!(
            issues
                .iter()
                .any(|s| s.contains("garnered significant attention")),
            "{issues:?}"
        );
        assert!(
            issues.iter().any(|s| s.contains("formidable challenge")),
            "{issues:?}"
        );
        assert!(
            issues.iter().any(|s| s.contains("intricate interplay")),
            "{issues:?}"
        );

        let acl_bp = section_writing_blueprint("limitations", "ACL 2027");
        assert!(
            acl_bp.contains("\\section*{Limitations}") && acl_bp.contains("Conclusion"),
            "ACL blueprint must encode mandatory unnumbered Limitations placement: {acl_bp}"
        );
    }
}
