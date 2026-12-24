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
    // Labels are metadata even when the whole main.tex is passed as one section.
    static RE_LABEL: OnceLock<Regex> = OnceLock::new();
    let no_labels = RE_LABEL
        .get_or_init(|| Regex::new(r"\\label\s*\{[^{}]*\}").expect("valid label regex"))
        .replace_all(&no_comments, " ");
    let step1 = re_env.replace_all(&no_labels, " ");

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

    // 5b. Bureaucratic audit-log / checkout-bookkeeping prose inside main-body narrative
    // (exempting appendix, reproducibility, limitations, ethics, and broader-impact sections).
    let is_bookkeeping_exempt = sid.contains("appendix")
        || sid.starts_with("app_")
        || sid.starts_with("app-")
        || sid.contains("reproducib")
        || matches!(
            sid.as_str(),
            "limitations"
                | "limitation"
                | "ethics"
                | "ethics_statement"
                | "ethical_considerations"
                | "broader_impact"
                | "supplementary"
                | "artifacts"
        );
    if !is_bookkeeping_exempt {
        const AUDIT_LOG_PHRASES: &[&str] = &[
            "generated from data/",
            "committed snapshot",
            "snapshot sha256",
            "sha256 manifest",
            "macro invocations",
            "number checker",
            "table generator",
            "in this checkout",
            "absent from the checkout",
            "re-derivable from the checkout",
            "dated provenance audit",
            "source artifact survives",
            "pending-citation marker",
            "not in this repository",
            "is not committed",
            "are not committed",
            "no committed measurement",
            "frozen aggregate tables",
            "recomputable only from",
            "has so far sat only in the appendix",
        ];
        for phrase in AUDIT_LOG_PHRASES {
            if lower.contains(phrase) {
                findings.push(format!(
                    "audit-log bookkeeping phrase {phrase:?} in main-body narrative; write for human reviewers and move file/checkout provenance notes to a concise reproducibility statement or appendix"
                ));
            }
        }
        // Raw lab-notebook / internal code-path tags (e.g. `[MS1]`, `[AUD §4]`, `[SR §16]`,
        // `scripts/run.sh:261`, `configs/foo.yaml`) never belong in publication prose.
        static RE_NOTEBOOK_TAG: OnceLock<Regex> = OnceLock::new();
        let re_nb = RE_NOTEBOOK_TAG.get_or_init(|| {
            Regex::new(r"\[(?:MS|AUD|ADV|CRED|CONS|SR|GATE|RED)\s*(?:\d+|§\d+)[^\]]*\]")
                .expect("valid static regex: notebook_tag")
        });
        if let Some(m) = re_nb.find(&prose) {
            findings.push(format!(
                "internal lab-notebook reference tag {:?} leaked into publication prose; replace with standard \\ref{{...}} or \\cite{{...}}",
                m.as_str()
            ));
        }
        static RE_CODE_LINEREF: OnceLock<Regex> = OnceLock::new();
        let re_code = RE_CODE_LINEREF.get_or_init(|| {
            Regex::new(r"\b[a-zA-Z0-9_-]+/[a-zA-Z0-9_./-]+\.(?:py|sh|yaml|yml|json|rs|csv):\d+")
                .expect("valid static regex: code_lineref")
        });
        if let Some(m) = re_code.find(&prose) {
            findings.push(format!(
                "repository file:line reference {:?} in main-body narrative; move implementation paths to an anonymized code artifact or appendix",
                m.as_str()
            ));
        }
    }

    // 5c. Abstract craft guard (22-paper Best/Oral corpus: median 198 printed words,
    // p90 223, max 261; median 1 numeric token, max 11; 0/22 p-values; 0/22 monospace tokens).
    if sid == "abstract" {
        let printed_words = crate::research::exemplar_study::count_printed_abstract_words(latex);
        let bounds = crate::research::exemplar_study::derived_gate_bounds();
        if printed_words > bounds.abstract_printed_words_max {
            findings.push(format!(
                "abstract is {printed_words} printed words (including inline math; 22-paper Best/Oral median 198w, p90 {}, max {}); tighten to a crisp 160-215 word pitch that fits cleanly in Column 1",
                bounds.abstract_printed_words_warn, bounds.abstract_printed_words_max
            ));
        }
        if latex.matches("\\textbf{").count() > bounds.abstract_bold_max {
            findings.push(
                "abstract overuses \\textbf{} marketing highlights (Best/Oral median 0, max 2); write clean academic prose without bold hype".to_string(),
            );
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

    if !is_appendix_section_id(&sid) {
        lint_reader_load(latex, &mut findings);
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

    // 9. Anti-AI-style excessive inline `\textbf{}` in body prose.
    // Top-venue papers reserve bold for `\paragraph{}`, captions, table best-cell highlights, and
    // `\item \textbf{Lead-in.}` labels — scattering inline `\textbf{}` through sentences is an AI tell.
    if sid != "abstract" && words.len() >= 150 {
        let body_no_tables = strip_tables_figures_and_leadin_bold(latex);
        let inline_bolds = body_no_tables.matches("\\textbf{").count();
        let bold_per_1k = (inline_bolds as f64) * 1000.0 / (words.len() as f64);
        if inline_bolds >= 6 || (inline_bolds >= 4 && bold_per_1k > 4.5) {
            findings.push(format!(
                "[ai_excessive_inline_bold] section {section_id} scatters {inline_bolds} inline \\textbf{{}} highlights across {} prose words ({bold_per_1k:.1}/1k); restrain bold to \\paragraph{{}} headers, table highlights, and \\item lead-ins, using clean prose or restrained \\emph{{}} instead",
                words.len()
            ));
        }
    }

    findings
}

fn lint_reader_load(latex: &str, findings: &mut Vec<String>) {
    static EXCLUDED: OnceLock<Regex> = OnceLock::new();
    static DASH: OnceLock<Regex> = OnceLock::new();
    static FORMAL: OnceLock<Regex> = OnceLock::new();
    static INLINE: OnceLock<Regex> = OnceLock::new();
    let clean = strip_tex_comments_only(latex);
    let body = clean
        .split_once(r"\begin{document}")
        .map_or(clean.as_str(), |(_, body)| body);
    let body = appendix_boundary().split(body).next().unwrap_or_default();
    let body = EXCLUDED
        .get_or_init(|| {
            Regex::new(r"(?s)\\begin\{(?:tabularx?|longtable|verbatim|lstlisting|minted|tikzpicture|thebibliography)\*?\}.*?\\end\{(?:tabularx?|longtable|verbatim|lstlisting|minted|tikzpicture|thebibliography)\*?\}|\\(?:url|cite\w*|ref|texttt|includegraphics)\s*\{[^{}]*\}|\$\$.*?\$\$")
                .expect("reader_load excluded regex")
        })
        .replace_all(body, " ");
    let inline = INLINE.get_or_init(|| {
        Regex::new(r"(?s)\\\(.*?\\\)|\$[^$]+\$").expect("reader_load inline math regex")
    });
    let prose = prose_only_view(&body);
    let dash = DASH
        .get_or_init(|| Regex::new(r"—|---|\\textemdash\b").expect("reader_load em-dash regex"));
    if let Some(hit) = dash.find(&inline.replace_all(&prose, " ")) {
        let spelling = if hit.as_str() == "—" {
            "raw Unicode em-dash"
        } else {
            "TeX em-dash"
        };
        findings.push(format!("[prose_em_dash] {spelling} in prose. State the claim directly. Split the aside or list into another sentence instead of changing dash encoding."));
    }
    // Review local symbol runs, not a paper-wide equation quota.
    let formal = FORMAL.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{(theorem|lemma|proposition|corollary|thm|prop)\*?\}(.*?)\\end\{(?:theorem|lemma|proposition|corollary|thm|prop)\*?\}")
            .expect("reader_load formal env regex")
    });
    for cap in formal.captures_iter(&body) {
        let spans = inline.find_iter(&cap[2]).count();
        let explanation = inline.replace_all(&cap[2], " ");
        let words = count_prose_words(&explanation);
        let symbols = inline
            .find_iter(&cap[2])
            .map(|m| m.as_str().chars().count() - 2)
            .sum::<usize>();
        if spans > 1
            && (spans >= words
                || (words > CCFA_MEDIAN_SENTENCE_WORDS && symbols > explanation.chars().count()))
        {
            findings.push(format!("[dense_formal_statement] {} has {spans} inline expressions among {words} prose words. Explain the consequence with a worked case, keep necessary assumptions and the central bound, and link the full statement and derivation in the appendix.", &cap[1]));
            break;
        }
    }
}

fn appendix_boundary() -> &'static Regex {
    static BOUNDARY: OnceLock<Regex> = OnceLock::new();
    BOUNDARY.get_or_init(|| {
        Regex::new(r"\\appendix\b|\\begin\s*\{appendix\}|\\label\s*\{tofu-pipeline-body-end\}")
            .expect("appendix boundary regex")
    })
}

fn strip_tables_figures_and_leadin_bold(latex: &str) -> String {
    static RE_TBL: OnceLock<Regex> = OnceLock::new();
    static RE_FIG: OnceLock<Regex> = OnceLock::new();
    static RE_CAP: OnceLock<Regex> = OnceLock::new();
    static RE_ITEM_BOLD: OnceLock<Regex> = OnceLock::new();
    let re_tbl = RE_TBL.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{(?:table|tabular)\*?\}.*?\\end\{(?:table|tabular)\*?\}")
            .expect("re_tbl")
    });
    let re_fig = RE_FIG.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{figure\*?\}.*?\\end\{figure\*?\}").expect("re_fig")
    });
    let re_cap = RE_CAP.get_or_init(|| Regex::new(r"\\caption\{[^{}]*\}").expect("re_cap"));
    let re_item_bold = RE_ITEM_BOLD.get_or_init(|| {
        Regex::new(r"(?:\\item(?:\[[^\]]*\])?|\([0-9ivx]+\))\s*\\textbf\{[^{}]*\}")
            .expect("re_item_bold")
    });
    let s = strip_tex_comments_only(latex);
    let s = re_tbl.replace_all(&s, " ");
    let s = re_fig.replace_all(&s, " ");
    let s = re_cap.replace_all(&s, " ");
    re_item_bold.replace_all(&s, " ").into_owned()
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

/// Empirical & LaTeX-kernel bounds for deterministic manuscript layout QA
/// (calibrated against `docs/CCFA_CORPUS_ANALYSIS.md`: median 8 body figures, IQR 5–9;
/// median sentence length 24.8 words; and `tofu-paper`'s `>= 5` wide-table column bound).
const CCFA_BODY_FIGURES_IQR_LOW: usize = 5;
const APPENDIX_FIGURE_DUMP_RATIO: usize = 3;
const WIDE_TABLE_MIN_COLS: usize = 5;
const CCFA_MEDIAN_SENTENCE_WORDS: usize = 25;

fn opt_re(pattern: &str) -> Option<Regex> {
    Regex::new(pattern).ok()
}

pub fn explains_overview(latex: &str) -> bool {
    let text = strip_tex_comments_only(latex);
    [
        r"\ref{fig:overview}",
        r"\autoref{fig:overview}",
        r"\cref{fig:overview}",
        r"\Cref{fig:overview}",
    ]
    .iter()
    .any(|reference| text.contains(reference))
}

pub(super) fn strip_tex_comments_only(latex: &str) -> String {
    let mut out = String::with_capacity(latex.len());
    for line in latex.lines() {
        let bytes = line.as_bytes();
        let mut cut = bytes.len();
        let mut escaped = false;
        for (i, &b) in bytes.iter().enumerate() {
            if b == b'%' && !escaped {
                cut = i;
                break;
            }
            escaped = b == b'\\' && !escaped;
        }
        out.push_str(&line[..cut]);
        out.push('\n');
    }
    out
}

fn balanced_brace_slice(text: &str, open_pos: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    if bytes.get(open_pos).copied() != Some(b'{') {
        return None;
    }
    let mut depth = 0i32;
    let mut pos = open_pos;
    while pos < bytes.len() {
        let mut backslashes = 0usize;
        let mut k = pos;
        while k > 0 && bytes[k - 1] == b'\\' {
            backslashes += 1;
            k -= 1;
        }
        let escaped = backslashes % 2 == 1;
        if !escaped {
            if bytes[pos] == b'{' {
                depth += 1;
            } else if bytes[pos] == b'}' {
                depth -= 1;
                if depth == 0 {
                    return Some((&text[open_pos + 1..pos], pos + 1));
                }
            }
        }
        pos += 1;
    }
    None
}

fn next_brace_arg(text: &str, mut pos: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    loop {
        while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
            pos += 1;
        }
        if bytes.get(pos).copied() == Some(b'[') {
            if let Some(rel) = text[pos..].find(']') {
                pos += rel + 1;
                continue;
            }
            return None;
        }
        break;
    }
    balanced_brace_slice(text, pos)
}

fn count_tabular_columns(spec: &str, depth: usize) -> (usize, usize, bool) {
    if depth > 4 {
        return (0, 0, false);
    }
    let bytes = spec.as_bytes();
    let mut pos = 0usize;
    let mut narrow = 0usize;
    let mut wide = 0usize;
    let mut has_fill = false;
    while pos < bytes.len() {
        let ch = bytes[pos] as char;
        match ch {
            '@' | '!' | '>' | '<' => {
                if let Some((arg, end)) = next_brace_arg(spec, pos + 1) {
                    if arg.contains("\\extracolsep") && arg.contains("\\fill") {
                        has_fill = true;
                    }
                    pos = end;
                } else {
                    pos += 1;
                }
            }
            '*' => {
                if let Some((cnt, after_cnt)) = next_brace_arg(spec, pos + 1) {
                    if let Some((inner, after_inner)) = next_brace_arg(spec, after_cnt) {
                        let rep = cnt.trim().parse::<usize>().unwrap_or(1).min(64);
                        let (dn, dw, df) = count_tabular_columns(inner, depth + 1);
                        narrow += dn * rep;
                        wide += dw * rep;
                        has_fill |= df;
                        pos = after_inner;
                        continue;
                    }
                }
                pos += 1;
            }
            'p' | 'm' | 'b' => {
                wide += 1;
                pos = next_brace_arg(spec, pos + 1).map_or(pos + 1, |(_, e)| e);
            }
            'w' | 'W' => {
                wide += 1;
                pos += 1;
                for _ in 0..2 {
                    if let Some((_, e)) = next_brace_arg(spec, pos) {
                        pos = e;
                    }
                }
            }
            'X' | 'Y' | 'L' | 'C' | 'R' => {
                wide += 1;
                pos += 1;
            }
            'l' | 'c' | 'r' | 'S' | 's' | 'd' => {
                narrow += 1;
                pos += 1;
            }
            _ => pos += 1,
        }
    }
    (narrow, wide, has_fill)
}

fn is_appendix_section_id(sid: &str) -> bool {
    sid == "appendix"
        || sid.starts_with("appendix")
        || sid.contains("_appendix")
        || sid.starts_with("app_")
        || sid.starts_with("app-")
        || sid == "supplementary"
}

fn count_figures_in_slice(stripped: &str) -> usize {
    static RE_FIG_ENV: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_FIG_ITEM: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_FIG_INPUT: OnceLock<Option<Regex>> = OnceLock::new();
    let re_env = RE_FIG_ENV
        .get_or_init(|| opt_re(r"(?s)\\begin\s*\{figure\*?\}(.*?)\\end\s*\{figure\*?\}"))
        .as_ref();
    let re_item = RE_FIG_ITEM
        .get_or_init(|| {
            opt_re(r"\\includegraphics\*?\s*(?:\[[^\]]{0,400}\])?\s*\{|\\begin\s*\{tikzpicture\}")
        })
        .as_ref();
    let re_in = RE_FIG_INPUT
        .get_or_init(|| opt_re(r"\\(?:input|include|subfile)\s*\{([^{}]+)\}"))
        .as_ref();

    let mut total = re_item.map_or(0, |re| re.find_iter(stripped).count());
    if let Some(re) = re_env {
        for cap in re.captures_iter(stripped) {
            let body = &cap[1];
            let direct = re_item.map_or(0, |r| r.find_iter(body).count());
            if direct == 0 && re_in.is_some_and(|r| r.is_match(body)) {
                total += 1;
            }
        }
    }
    // Also count standalone `\input{figures/...}` / `\input{figs/...}` outside figure envs.
    let without_envs = re_env.map_or_else(
        || stripped.to_owned(),
        |re| re.replace_all(stripped, " ").into_owned(),
    );
    if let Some(re) = re_in {
        for cap in re.captures_iter(&without_envs) {
            let target = cap[1].to_ascii_lowercase();
            if target.contains("figures/") || target.contains("figs/") {
                total += 1;
            }
        }
    }
    total
}

/// Deterministic layout audit over ordered/keyed manuscript sections:
/// returns `(main_body_figures, appendix_figures, findings)`.
/// Checks `main_body_zero_figures`, `appendix_figure_dump`, `skinny_table_layout`,
/// and `consecutive_skinny_tables`.
pub fn audit_manuscript_layout(
    sections: &[Value],
    page_limit: u64,
    total_body_words: usize,
) -> (usize, usize, Vec<Value>) {
    static RE_TABLE_ENV: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_TABULAR: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_SPAN: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_SIDE: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_BREAK: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_LBL: OnceLock<Option<Regex>> = OnceLock::new();

    let re_table = RE_TABLE_ENV
        .get_or_init(|| opt_re(r"\\begin\s*\{(table\*?)\}"))
        .as_ref();
    let re_tabular = RE_TABULAR
        .get_or_init(|| opt_re(r"\\begin\s*\{(tabular\*|tabularx|tabulary|tabular|longtable\*?)\}"))
        .as_ref();
    let re_span = RE_SPAN
        .get_or_init(|| {
            opt_re(concat!(
                r"\\resizebox\*?\s*\{[^{}]*(?:\\textwidth|\\linewidth)[^{}]*\}|",
                r"\\begin\s*\{(?:tabularx|tabular\*|tabulary)\}\s*\{[^{}]*(?:\\textwidth|\\linewidth)[^{}]*\}|",
                r"\\extracolsep\s*\{\s*\\fill\s*\}|",
                r"\\begin\s*\{adjustbox\}\s*\{[^{}]*(?:^|[^a-zA-Z])width\s*=[^{}]*(?:\\textwidth|\\linewidth)[^{}]*\}"
            ))
        })
        .as_ref();
    let re_side = RE_SIDE
        .get_or_init(|| opt_re(r"\\begin\s*\{(?:minipage|subtable)\}|\\parbox\b"))
        .as_ref();
    let re_break = RE_BREAK
        .get_or_init(|| {
            opt_re(r"\\(?:section|subsection|subsubsection|chapter|appendix|bibliography)\b|\\begin\s*\{(?:figure\*?|appendix)\}")
        })
        .as_ref();
    let re_lbl = RE_LBL
        .get_or_init(|| opt_re(r"\\label\s*\{([^{}\s]+)\}"))
        .as_ref();

    let mut main_figs = 0usize;
    let mut app_figs = 0usize;
    let mut issues: Vec<Value> = Vec::new();
    let mut has_explicit_onecolumn_in_two_col = false;
    for sec in sections {
        let latex = sec["latex"].as_str().unwrap_or("");
        if latex.contains("\\twocolumn")
            || latex.contains("icml")
            || latex.contains("{acl")
            || latex.contains("emnlp")
            || latex.contains("cvpr")
        {
            has_explicit_onecolumn_in_two_col = true;
            break;
        }
    }

    for sec in sections {
        let sid = sec["id"].as_str().unwrap_or("").trim().to_lowercase();
        let latex = sec["latex"].as_str().unwrap_or("");
        let stripped = strip_tex_comments_only(latex);

        if is_appendix_section_id(&sid) {
            app_figs += count_figures_in_slice(&stripped);
        } else if let Some(m) = appendix_boundary().find(&stripped) {
            main_figs += count_figures_in_slice(&stripped[..m.start()]);
            app_figs += count_figures_in_slice(&stripped[m.end()..]);
        } else if sid != "abstract" {
            main_figs += count_figures_in_slice(&stripped);
        }

        let Some(rt) = re_table else {
            continue;
        };
        let mut cursor = 0usize;
        let mut prev_narrow: Option<(String, usize, usize)> = None; // (tag, cols, end_byte)
        while cursor < stripped.len() {
            let Some(caps) = rt.captures(&stripped[cursor..]) else {
                break;
            };
            let full = caps.get_match();
            let start = cursor + full.start();
            let body_start = cursor + full.end();
            let env = &caps[1];
            let end_tag = format!("\\end{{{env}}}");
            let Some(rel_end) = stripped[body_start..].find(&end_tag) else {
                cursor = body_start;
                continue;
            };
            let body = &stripped[body_start..body_start + rel_end];
            let end = body_start + rel_end + end_tag.len();

            let mut narrow_cols = 0usize;
            let mut wide_cols = 0usize;
            let mut spans_full = re_span.is_some_and(|re| re.is_match(body));
            let mut tab_count = 0usize;
            if let Some(rtab) = re_tabular {
                for tc in rtab.captures_iter(body) {
                    tab_count += 1;
                    let tenv = &tc[1];
                    let mut pos = tc.get_match().end();
                    if matches!(tenv, "tabular*" | "tabularx" | "tabulary") {
                        let Some((w, we)) = next_brace_arg(body, pos) else {
                            continue;
                        };
                        if w.contains("\\textwidth") || w.contains("\\linewidth") {
                            spans_full = true;
                        }
                        pos = we;
                    }
                    if let Some((spec, _)) = next_brace_arg(body, pos) {
                        let (n, w, fill) = count_tabular_columns(spec, 0);
                        narrow_cols += n;
                        wide_cols += w;
                        spans_full |= fill;
                    }
                }
            }
            let side_by_side =
                re_side.map_or(0, |re| re.find_iter(body).count()) >= 2 || tab_count >= 2;
            let is_narrow = tab_count > 0
                && narrow_cols > 0
                && narrow_cols < WIDE_TABLE_MIN_COLS
                && wide_cols == 0
                && !spans_full
                && !side_by_side;

            let tag = re_lbl
                .and_then(|re| re.captures(body))
                .map(|c| c[1].trim().to_owned())
                .unwrap_or_else(|| env.to_owned());

            let in_onecol = has_explicit_onecolumn_in_two_col
                && stripped[..start].rfind("\\onecolumn").is_some_and(|op| {
                    stripped[..start]
                        .rfind("\\twocolumn")
                        .is_none_or(|tp| op > tp)
                });

            if is_narrow && (env == "table*" || in_onecol) {
                issues.push(json!({
                    "code": "skinny_table_layout",
                    "severity": "warning",
                    "section": sid,
                    "message": format!(
                        "{sid}: full-width \\begin{{{env}}} ({tag}) has only {narrow_cols} narrow column(s) with no wide (p/m/b/X) column or width span; convert to single-column \\begin{{table}}, pair two narrow tables side-by-side in minipages, or use tabularx/tabular* + \\extracolsep{{\\fill}}"
                    ),
                }));
            }

            if is_narrow {
                if let Some((ref prev_tag, prev_cols, prev_end)) = prev_narrow {
                    let gap = &stripped[prev_end..start];
                    let has_break = re_break.is_some_and(|re| re.is_match(gap));
                    let gap_words = count_prose_words(gap);
                    if !has_break && gap_words <= CCFA_MEDIAN_SENTENCE_WORDS {
                        issues.push(json!({
                            "code": "consecutive_skinny_tables",
                            "severity": "warning",
                            "section": sid,
                            "message": format!(
                                "{sid}: consecutive narrow tables '{prev_tag}' ({prev_cols} cols) and '{tag}' ({narrow_cols} cols) are separated by only {gap_words} word(s); pair side-by-side in one table* with minipages or merge into a unified comparison table"
                            ),
                        }));
                        prev_narrow = None;
                    } else {
                        prev_narrow = Some((tag, narrow_cols, end));
                    }
                } else {
                    prev_narrow = Some((tag, narrow_cols, end));
                }
            } else {
                prev_narrow = None;
            }
            cursor = end;
        }
    }

    let min_words_for_fig = ((page_limit.clamp(4, 12) as usize) * 320).min(1_280);
    if main_figs == 0 && (app_figs > 0 || total_body_words >= min_words_for_fig) {
        let detail = if app_figs > 0 {
            format!("main body has 0 figures while the appendix contains {app_figs}")
        } else {
            format!(
                "main body has 0 figures across {total_body_words} words (Best Paper median: 8)"
            )
        };
        issues.insert(
            0,
            json!({
                "code": "main_body_zero_figures",
                "severity": "error",
                "section": "main",
                "message": format!(
                    "{detail}; promote a flagship overview, method, or headline result figure into the main body"
                ),
            }),
        );
    } else if main_figs > 0
        && main_figs < CCFA_BODY_FIGURES_IQR_LOW
        && app_figs >= APPENDIX_FIGURE_DUMP_RATIO * main_figs
    {
        issues.insert(
            0,
            json!({
                "code": "appendix_figure_dump",
                "severity": "warning",
                "section": "main",
                "message": format!(
                    "main body contains only {main_figs} figure(s) (CCF-A Best Paper IQR: 5–9) while appendix holds {app_figs} (>= {APPENDIX_FIGURE_DUMP_RATIO}x main body); move key result figures into the main narrative"
                ),
            }),
        );
    }

    (main_figs, app_figs, issues)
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
    let mut method_identified = false;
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
        Regex::new(r"\\(ref|eqref|autoref|cref|Cref)\*?\s*\{([^{}]+)\}")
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
            method_identified = true;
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

    if method_identified && method_equations == 0 {
        warnings.push(
            "method section has 0 display equations. If a mathematical operation is central to the claim, check whether a displayed formula would clarify it.".to_string(),
        );
    }

    // Verify EVERY generated/planned figure, table, or algorithm label is referenced in prose.
    let referenced: HashSet<&str> = re_ref
        .captures_iter(&all_body)
        .flat_map(|cap| {
            let (_, [command, keys]) = cap.extract();
            let list = matches!(command, "cref" | "Cref");
            keys.split(move |ch| list && ch == ',').map(str::trim)
        })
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

    let (main_body_figures, appendix_figures, layout_issues) =
        audit_manuscript_layout(sections, page_limit, total_body_words);
    for iss in &layout_issues {
        let code = iss["code"].as_str().unwrap_or("layout");
        if let Some(msg) = iss["message"].as_str() {
            warnings.push(format!("[layout:{code}] {msg}"));
        }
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
        "main_body_figures": main_body_figures,
        "appendix_figures": appendix_figures,
        "layout_issues": layout_issues,
        "warnings": warnings,
    })
}

/// Surface assertions that require external checks when inheriting a manuscript.
/// Keep these reminders out of the draft rejection and number-provenance gates.
pub fn evidence_review_advice(latex: &str) -> Vec<&'static str> {
    static DATES: OnceLock<Regex> = OnceLock::new();
    static ATTESTATION: OnceLock<Regex> = OnceLock::new();
    let prose = prose_only_view(latex);
    let dates = DATES.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)\b(?:post[-‐‑–\s]+(?:training[-\s]+)?cut[-\s]?off\s+(?:documents?|articles?|facts?|data(?:sets?)?|knowledge|questions?|wikipedia)",
            r"|(?:created|published|appeared|written|released)\s+after\s+(?:the\s+)?(?:model(?:'s|’s)?\s+)?(?:pre[-\s]?)?training\s+cut[-\s]?offs?)\b",
            r"|(?:模型)?(?:预)?训练截止(?:日期|时间|日)?(?:之|以)?后"
        )).expect("temporal data claim")
    });
    let attestation = ATTESTATION.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)\b(?:(?:human\s+)?authors\s+(?:have\s+)?(?:independently\s+)?(?:verified|checked|validated|designed|ran)\s+(?:every|all)\s+",
            r"|(?:verified|checked|validated)\s+(?:every|all)\s+(?:reported\s+)?(?:statistics?|numbers?|results?)\b",
            r"|(?:all|every)\s+(?:reported\s+)?(?:statistics?|numbers?|results?)\s+(?:was|were)\s+(?:manually|independently)\s+verified\b)",
            r"|(?:所有|全部)(?:结果|统计量|实验|数值)均?由作者(?:逐项|独立|人工)?(?:核验|检查|验证|完成|设计)"
        )).expect("author attestation")
    });
    let mut advice = Vec::new();
    if dates.is_match(&prose) {
        advice.push("Check the time claim against the original content and model cutoff. Resolve each redirect, match the target and revision IDs, and separate publication from crawl or edit dates. Report unresolved cases and rerun the comparison on verified records. A recent document can contain older facts.");
    }
    if attestation.is_match(&prose) {
        advice.push("Seek author confirmation of universal verification or contribution claims for this revision. Distinguish human checks from automated checks and disclose the work actually performed.");
    }
    advice
}

/// Editorial advice only. Scale may itself be the contribution.
pub fn title_scope_advice(main_tex: &str) -> Option<&'static str> {
    let tex = strip_tex_comments_only(main_tex);
    let cmd = opt_re(r"\\title\b")?.find(&tex)?;
    let (title, _) = next_brace_arg(&tex, cmd.end())?;
    let inventory = opt_re(
        r"(?i)\b\d+(?:\.\d+)?\s*[bm]\s*(?:--?|–|—|to)\s*\d+(?:\.\d+)?\s*[bm]\s+(?:study|analysis|evaluation|investigation|experiment[s]?)\b",
    )?;
    inventory.is_match(title).then_some("Does performance change across the model sizes in the title? If scale only describes coverage, move it into the setup and name the measured contrast in the title.")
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
        "title" => {
            "Propose a finding-led title and a question-led title. Name the measured behavior. A proxy needs an argument before it can stand for a latent ability. Keep a number when it changes the claim or describes the resource contributed. Move a run inventory to the setup. For each candidate name the supporting result, the closest prior claim and the case where this wording would mislead. Preserve the author's title until they choose."
        }
        "abstract" => {
            "Write ONE crisp, self-contained paragraph of 160–215 printed words (including inline math; 22-paper Best/Oral median 198w, hard ceiling 261w — MUST fit cleanly inside Column 1 in two-column templates). Open with the specific problem or counterintuitive observation; NEVER start with \"In recent years\". State the core mechanism cleanly and include at most 2–4 decisive headline numbers in original units (NEVER dump 20+ numbers, raw p-values, equations, \\textbf{} marketing highlights, or monospace \\texttt{} code names into the abstract). Leave run inventories, hyperparameters, and secondary breakdowns to Experiments. End with the scientific consequence for the reader."
        }
        "introduction" => {
            "Start where an informed reader expects one outcome and the evidence or a worked example gives another. Develop the failed prediction instead of copy-pasting the abstract's stat string. Give the closest approach its strongest case with \\citep{...} and identify the assumption at issue. Anchor Figure 1 (a genuine visual Problem/Mechanism/Method graphic at 0.92–1.00\\textwidth, never a SaaS KPI card) naturally in the narrative. Introduce the smallest change and the experiment that could disprove it. Let the argument determine paragraph breaks; avoid repeating the exact same numeric ranges verbatim from the abstract."
        }
        "related_work" => {
            "Organize by the competing explanations or operations, using descriptive \\paragraph{...} headings where useful. Compare what the closest cited methods hold fixed and what they change. Identify where they succeed and what remains unresolved. Separate incompatible metrics and budgets. Treat missing comparisons as unknown."
        }
        "method" => {
            "Make the mechanism reproducible. Define inputs, outputs and notation, then work through the simplest revealing case before generalizing. Show exactly which operation changes relative to the strongest alternative and what is lost if it is removed. Use equations where they sharpen the explanation. State assumptions and cost. Include a theorem only when you can justify it."
        }
        "experiments" => {
            "Organize paragraphs by the scientific question answered, NOT as a table-to-text experiment log (22-paper Best/Oral median is 4.3 numbers per 100 words in Experiments prose — NEVER recite every table cell or chain 10+ inline `a -> b` transitions and p-values in prose!). Verify before drafting that main backbones are current-generation same-scale models (not superseded local cache leftovers like Gemma-2/Qwen2.5/Llama-3.1) and that classic datasets are paired with at least one contemporary peer benchmark from the past 18–24 months. Lead each paragraph with the analytical insight and causal mechanism, cite 1–2 anchor numbers to prove the point, and give each main table one comparison. Group outcomes separately from costs, align decimals, put units and direction in headers, define uncertainty once, and highlight only the decisive contrast. Retain strongest baselines and adverse tradeoffs. Link the full matrix and secondary diagnostics in the appendix. Report reversals, null results, distinguishing ablations, and measured cost honestly. For temporal novelty, distinguish source publication from redirect creation, edits and retrieval. Never turn correlation into a causal explanation."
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
             - Address data licensing/privacy, potential dual-use or misuse risks, demographic/language coverage biases, and annotator/compute transparency concretely (aligning with the ARR Responsible NLP Checklist).\n\
             - Require author confirmation before attributing work or checks to people. Revisit inherited disclosures after new experiments or AI assistance. Distinguish existing human annotations from new collection."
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
    let human_layout_note = "\nHuman-reader narrative & layout discipline:\n\
         - Write one claim per sentence. Split em-dash asides and long inventories into direct sentences. Explain the intuition and scope before notation. Keep essential assumptions and results visible; cross-reference full derivations and auxiliary lemmas in the appendix.\n\
         - Lead every section with the intuitive reader takeaway, crisp topic sentences, and clean visual hierarchy; never read like a bureaucratic audit log (move file paths, SHA256 hashes, macro counts, and checkout inventories into a concise reproducibility note or appendix).\n\
         - Keep flagship conceptual, method, and headline result figures inside the main body (never banish all figures to the appendix); size wide `figure*` floats to share a page with text (`[t]`/`[tb]`, height compact enough for `\\dbltopfraction`) so LaTeX does not defer them past References.\n\
         - Avoid lonely single-float pages (avoid bare `[p]`, pair complementary floats, tune `\\floatpagefraction`/`\\dbltopfraction`) and avoid isolated skinny tables surrounded by whitespace (use single-column `table`, pair consecutive narrow tables side-by-side in `minipage`s inside one `table*`, or use `tabularx`/`tabular*` with `\\extracolsep{\\fill}`).";
    format!("Target venue: {venue}.\n{body}{acl_note}{human_layout_note}")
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
            "Experiments evaluate current-generation same-scale backbones and contemporary peer benchmarks (never solely superseded 2+ year-old models or pre-2023 datasets), report strong baselines, distinguishing ablations isolating the core mechanism, and uncertainty/efficiency accounting",
        ),
        (
            "visual_table_quality",
            "Flagship figures live inside the main body (never banished to the appendix or deferred past References), pages avoid lonely single-float `[p]` gaps and isolated skinny tables with huge margins (pair narrow tables in minipages or use single-column/tabularx), and every figure/table/citation is discussed with explicit analytical takeaways rather than passive restatement",
        ),
        (
            "calibrated_human_prose",
            "Prose reads like a top human CCF-A author writing for human reviewers: intuitive lead takeaways, crisp topic sentences, free of bureaucratic audit-log bookkeeping (move file/SHA256/checkout provenance to a reproducibility note or appendix), AI-slop clichés, defensive fences, and universal overclaims",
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
    fn reader_first_body_and_appendix() {
        let dense = r"\begin{theorem}Let $G=(V,E)$, $x\in V$, $p>0$, $y=f(x)$, $d>0$, $a=1$, $b=2$, $c=3$. Then $y>0$.\end{theorem}";
        for dash in ["—", "---", r"\textemdash{}"] {
            let text = format!("We tested{dash}on five tasks{dash}the method. {dense}");
            let issues = lint_academic_prose("main", &text).join(" ");
            assert!(issues.contains("prose_em_dash"), "{issues}");
            assert!(issues.contains("dense_formal_statement"), "{issues}");
        }
        let clean = format!(
            r"In 2024--2026, $x---y$ held. % ---
\begin{{theorem}}Every path ends at $v$.\end{{theorem}}
\begin{{tabular}}{{lc}}A & ---\end{{tabular}}\appendix {dense}"
        );
        assert!(lint_academic_prose("main", &clean).is_empty());
        assert!(lint_academic_prose("appendix", dense).is_empty());
    }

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
    fn evidence_review_distinguishes_claims_from_tex_metadata() {
        let notes = evidence_review_advice(
            r"Post-cutoff documents
            created after model training cutoffs. Human authors designed all experiments
            and verified every reported statistic.",
        );
        assert_eq!(notes.len(), 2);
        assert!(notes[0].contains("redirect"));
        assert!(notes[1].contains("author confirmation"));
        assert!(evidence_review_advice(
            r"% post-cutoff data
            \label{sec:post-cutoff-data}
            $post-cutoff$ The cutoff for the classifier is fixed.
            We cannot establish when the target first appeared."
        )
        .is_empty());
        assert!(
            evidence_review_advice("We test claims of contamination in existing corpora.")
                .is_empty()
        );
        assert_eq!(
            evidence_review_advice("所有结果均由作者逐项核验。数据均来自模型训练截止日期之后。")
                .len(),
            2
        );
        assert!(section_writing_blueprint("experiments", "ACL").contains("redirect"));
        assert!(section_writing_blueprint("ethics", "ACL").contains("author confirmation"));
    }

    #[test]
    fn title_advice_distinguishes_a_run_inventory_from_a_scale_result() {
        assert!(title_scope_advice(r"\title{Stored but Not Extractable: A 0.6B–3B Study of bf16 Master-Weight Rounding in Knowledge Injection}").is_some());
        assert!(title_scope_advice(
            r"\title{Scaling Reverses Transfer Between 0.6B and 3B Parameters}"
        )
        .is_none());
        assert!(title_scope_advice(
            "% \\title{A 1B--7B Study of A}\n\\title{Mapping 1,000+ Language Models}"
        )
        .is_none());
        assert!(section_writing_blueprint("title", "ACL").contains("proxy"));
    }

    #[test]
    fn blueprints_emit_section_specific_latex_structure_and_venue_fallback() {
        let expected_directives: &[(&str, &str)] = &[
            ("abstract", "NEVER start with \"In recent years\""),
            ("introduction", r"\citep{...}"),
            ("related_work", r"\paragraph{...}"),
            ("method", "simplest revealing case"),
            ("experiments", "distinguishing ablation"),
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
    fn review_source_distinguishes_visible_prose_and_unknown_section_structure() {
        let text = r"\section{Mechanism} \[w'=w+u\] \label{tofu-pipeline-body-end}";
        let feedback = lint_academic_prose("main", text);
        assert!(
            !feedback.iter().any(|msg| msg.contains("internal pipeline")),
            "{feedback:?}"
        );
        let audit = audit_manuscript_depth(&[json!({"id":"main", "latex":text})], 8, &[]);
        assert!(!audit["warnings"]
            .to_string()
            .contains("0 display equations"));
        assert!(lint_academic_prose("main", "Generated by tofu-pipeline.")
            .iter()
            .any(|msg| msg.contains("internal pipeline")));
    }

    #[test]
    fn grouped_cross_references_credit_each_named_visual() {
        let sections = [
            json!({"id":"results","latex":r"\cref{tab:a, tab:b} \Cref* {fig:c, fig:d} \ref{tab:e,f}"}),
        ];
        let labels =
            ["tab:a", "tab:b", "fig:c", "fig:d", "tab:e,f", "fig:missing"].map(String::from);
        let audit = audit_manuscript_depth(&sections, 8, &labels);
        assert_eq!(audit["unreferenced_labels"], json!(["fig:missing"]));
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

    #[test]
    fn lint_catches_audit_log_bookkeeping_in_body_only() {
        let audit_prose = "Every number comes from the committed snapshot and snapshot sha256 manifest in this checkout via 541 macro invocations.";
        let body_issues = lint_academic_prose("results", audit_prose);
        assert!(
            body_issues
                .iter()
                .any(|s| s.contains("audit-log bookkeeping phrase \"committed snapshot\"")),
            "{body_issues:?}"
        );
        assert!(lint_academic_prose("appendix", audit_prose).is_empty());
        assert!(lint_academic_prose("reproducibility", audit_prose).is_empty());
    }

    #[test]
    fn layout_audit_catches_zero_main_figures_appendix_dump_and_skinny_tables() {
        // Note: `appendix` placed BEFORE `method` (matching alphabetical `BTreeMap` order).
        let secs = vec![
            json!({"id": "appendix", "latex": "\\begin{figure}\\includegraphics{a1.pdf}\\end{figure}"}),
            json!({"id": "method", "latex": "\\begin{equation}x=1\\end{equation} We compute $x$.\n\\begin{table*}\\label{tab:s}\\begin{tabular}{lcc}a&b&c\\end{tabular}\\end{table*}\n\\begin{table}\\label{tab:n1}\\begin{tabular}{lc}1&2\\end{tabular}\\end{table}\n\\begin{table}\\label{tab:n2}\\begin{tabular}{lc}3&4\\end{tabular}\\end{table}"}),
        ];
        let audit = audit_manuscript_depth(&secs, 8, &[]);
        assert_eq!(audit["main_body_figures"], 0);
        assert_eq!(audit["appendix_figures"], 1);
        let codes: Vec<&str> = audit["layout_issues"]
            .as_array()
            .expect("layout_issues")
            .iter()
            .filter_map(|v| v["code"].as_str())
            .collect();
        assert!(codes.contains(&"main_body_zero_figures"), "{codes:?}");
        assert!(codes.contains(&"skinny_table_layout"), "{codes:?}");
        assert!(codes.contains(&"consecutive_skinny_tables"), "{codes:?}");

        let bp = section_writing_blueprint("introduction", "ICML 2027");
        assert!(bp.contains("main body"));
        assert!(bp.contains("lonely single-float"));
        assert!(bp.contains("audit log"));
        let checklist = ccfa_critique_checklist();
        assert!(checklist
            .iter()
            .any(|(k, d)| *k == "visual_table_quality" && d.contains("skinny tables")));
    }

    #[test]
    fn lint_catches_ai_excessive_inline_bold_in_body_prose_while_allowing_tables_and_items() {
        let padding = "Our scheduler separates independent subgoals from dependent bridge hops across open-world corpora. ".repeat(18);
        let ai_bold_body = format!(
            "{padding} We observe \\textbf{{0.94 EM}}, \\textbf{{0.00 waste}}, \\textbf{{+46 pts}}, \\textbf{{strictly dominates}}, \\textbf{{every family}}, and \\textbf{{zero regressions}}."
        );
        let bad = lint_academic_prose("experiments", &ai_bold_body);
        assert!(
            bad.iter().any(|f| f.contains("ai_excessive_inline_bold")),
            "expected ai_excessive_inline_bold: {bad:?}"
        );

        let clean_body = format!(
            "\\paragraph{{Results.}} {padding}\n\\begin{{itemize}}\n\\item \\textbf{{HotpotQA:}} Clean item lead-in.\n\\item \\textbf{{MuSiQue:}} Clean item lead-in.\n\\end{{itemize}}\n\\begin{{table}}\\begin{{tabular}}{{lc}}\\textbf{{0.94}} & \\textbf{{0.00}}\\end{{tabular}}\\end{{table}}"
        );
        let ok = lint_academic_prose("experiments", &clean_body);
        assert!(
            !ok.iter().any(|f| f.contains("ai_excessive_inline_bold")),
            "tables and item lead-ins must not trigger ai_excessive_inline_bold: {ok:?}"
        );
    }
}
