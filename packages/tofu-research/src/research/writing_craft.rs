//! Empirically grounded CCF-A academic writing-craft blueprints, deterministic
//! anti-AI-slop & defensive-fence linting, and reviewer checklists.
//!
//! Calibrated against `docs/CCFA_CORPUS_ANALYSIS.md` (127 high-citation CCF-A
//! papers, 1.16M body words) and `docs/PAPER_STYLE_EVIDENCE.md`:
//! - Never bans calibrated scientific hedging (`suggests`, `likely`, `may`,
//!   `indicates`, `under these assumptions`).
//! - Flags defensive fence clichés outside `limitations`/`conclusion`,
//!   universal overclaims, pipeline-internal leaks, placeholders, and phrases
//!   with near-zero empirical frequency in human CCF-A papers.

use regex::Regex;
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
            .unwrap()
    });
    let step1 = re_env.replace_all(&no_comments, " ");

    static RE_DISPLAY_MATH: OnceLock<Regex> = OnceLock::new();
    let re_disp = RE_DISPLAY_MATH.get_or_init(|| Regex::new(r"(?s)\\\[.*?\\\]").unwrap());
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

    // 2. Empirically near-zero-in-CCF-A AI-slop clichés (0.00–0.34 / 100k words in 1.16M-word corpus).
    const AI_SLOP_PHRASES: &[&str] = &[
        "delve into",
        "delves into",
        "delving into",
        "rich tapestry",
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
    let re_ph = RE_PLACEHOLDER.get_or_init(|| Regex::new(r"\b(?:TBD|TODO|FIXME|XXX)\b").unwrap());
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

    findings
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
            "Write a tight, self-contained 150–210 word abstract in ONE paragraph:\n\
             1. Sentence 1: Direct substantive technical hook or immediate method introduction (NEVER start with \"In recent years\" or \"With the rapid development\").\n\
             2. Sentences 2–3: Pinpoint the structural flaw or shared assumption in existing SOTA.\n\
             3. Sentences 4–5: State our exact core mechanism and formal insight clearly.\n\
             4. Final 1–2 sentences: Report concrete headline numbers from the dossier (relative gain + absolute metric + efficiency/overhead if measured) with calibrated scope."
        }
        "introduction" => {
            "Write a crisp, persuasive 4-paragraph Introduction with unmistakable CCF-A reviewer flow:\n\
             - Paragraph 1 (Problem & Stakes): Concrete motivating problem and why it matters scientifically/practically.\n\
             - Paragraph 2 (Structural Bottleneck in Prior Art): Name the closest prior paradigms with \\citep{...} and explain the exact shared assumption or causal mechanism causing them to fail.\n\
             - Paragraph 3 (Our Insight & Mechanism): Introduce our key principle cleanly and point the reader to Figure~\\ref{fig:overview} (if present) so the paradigm contrast is immediately visual.\n\
             - Paragraph 4 (Summary of Contributions): 3 concise bulleted or \\paragraph{...} contributions (mechanism/theory, empirical headline gains with sourced numbers, ablation/diagnostic insight). Avoid generic hype."
        }
        "related_work" => {
            "Organize Related Work into 2–3 thematic \\paragraph{...} clusters grouped by underlying mechanism or assumption (NEVER a flat chronological laundry list):\n\
             - For each cluster, synthesize what prior works assume and why that assumption breaks in our target regime.\n\
             - End each cluster with a crisp 1-sentence contrast stating the exact mechanism-level difference of our approach relative to the closest named 2024–2026 citations."
        }
        "method" => {
            "Write a crystal-clear, mathematically airtight Method section:\n\
             - \\subsection{Problem Formulation and Notation}: Define inputs, outputs, objective, and every symbol strictly matching the shared notation glossary.\n\
             - \\subsection{Key Insight and Mechanism}: Motivate *why* existing approaches break, refer to Figure~\\ref{fig:overview} where helpful, and present the exact equations (numbered `\\begin{equation}`) defining our mechanism.\n\
             - \\subsection{Theoretical Properties and Complexity}: State a concise Proposition/Theorem (or invariant analysis) with explicit assumptions, plus asymptotic time/memory cost so reviewers see zero hidden overhead."
        }
        "experiments" => {
            "Write a rigorous, easy-to-scan Experiments section with strong narrative signposting via \\paragraph{...}:\n\
             - \\subsection{Experimental Setup}: Benchmarks, strong contemporary baselines, exact evaluation metrics, and uncertainty/seed protocol.\n\
             - \\subsection{Main Results}: Lead with the core takeaway first, then walk through Table~\\ref{tab:main} (or reported metrics) citing exact sourced numbers (with $\\pm$ uncertainty if provided) and highlighting both quality and efficiency trade-offs.\n\
             - \\subsection{Ablation Studies and Analysis}: Isolate each component via distinguishing ablations, reference every figure/table explicitly, and explain *why* the mechanism behaves as observed (including scaling or sensitivity regimes)."
        }
        "limitations" | "limitation" => {
            "Write an honest, concrete 1–2 paragraph Limitations section (valued highly by CCF-A PCs):\n\
             - Name specific technical regimes, theoretical assumptions, or compute/data boundaries where gains shrink or fail.\n\
             - Distinguish verified empirical boundaries from open extensions without apologetic filler."
        }
        "conclusion" => {
            "Write a concise 1–2 paragraph Conclusion:\n\
             - Synthesize the conceptual shift and verified empirical takeaway without copying the abstract verbatim.\n\
             - Close with 1–2 concrete forward-looking scientific implications grounded in your findings."
        }
        _ => {
            "Write clear, direct, publication-grade LaTeX prose using \\paragraph{...} signposting where helpful, consistent notation, concrete sourced evidence, and calibrated scientific claims."
        }
    };
    format!("Target venue: {venue}.\n{body}")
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
}
