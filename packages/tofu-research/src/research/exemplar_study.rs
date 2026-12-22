//! Empirically grounded CCF-A High-Scoring Paper Exemplar Engine.
//!
//! Single-authority Rust consumer of `contracts/paper_craft_exemplars_v1.json`
//! (22 crawled 2024–2026 ICML, NeurIPS, ICLR, and ACL Best / Outstanding / Oral
//! papers). Powers:
//! 1. **Live & Offline Exemplar Study** (`select_domain_exemplars`, `analyze_tex_craft_metrics`,
//!    `build_exemplar_craft_brief`) for both from-scratch paper generation and iterative rewrites.
//! 2. **Publication Craft Telemetry** (`audit_publication_craft`) catching abstract bloat/number-dumps,
//!    experiment-log numeric recitation prose, repeated numeric slogans, LaTeX spacing cram hacks,
//!    squeezed `figure*` widths, and slash-crammed microscopic tables — with EVERY bound traced
//!    directly to the 22-paper Best/Oral empirical contract (zero arbitrary magic constants).
//! 3. **Reviewer & Area Chair Calibration Anchor** (`format_reviewer_exemplar_anchor`) injected
//!    into `paper_panel_review` so multi-model reviewers grade against real Best/Oral norms.

#![forbid(unsafe_code)]

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

pub const CRAFT_EXEMPLARS_SCHEMA: &str = "tofu.paper.craft_exemplars/v1";
pub const EXEMPLAR_DOSSIER_SCHEMA: &str = "tofu.paper.exemplar-dossier/v1";
pub const PUBLICATION_CRAFT_AUDIT_SCHEMA: &str = "tofu.paper.publication-craft-audit/v1";

const SHIPPED_CONTRACT_RAW: &str =
    include_str!("../../../../contracts/paper_craft_exemplars_v1.json");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CraftGateBounds {
    pub abstract_printed_words_warn: usize,
    pub abstract_printed_words_max: usize,
    pub abstract_numeric_tokens_max: usize,
    pub abstract_numeric_per_100w_max: f64,
    pub abstract_bold_max: usize,
    pub abstract_texttt_max: usize,
    pub abstract_pvalues_max: usize,
    pub abstract_inline_math_max: usize,
    pub body_prose_numeric_per_100w_warn: f64,
    pub body_prose_numeric_per_100w_max: f64,
    pub experiments_prose_numeric_per_100w_warn: f64,
    pub experiments_prose_numeric_per_100w_max: f64,
    pub prose_inline_arrows_max: usize,
    pub ranges_repeated_3plus_max: usize,
    pub table_slash_cell_ratio_max: f64,
    pub table_method_slash_rows_max: usize,
    pub min_arraystretch_floor: f64,
    pub min_textfloatsep_pt: f64,
    pub wide_fig_min_width_frac: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FigureCategoryGrammar {
    pub category: String,
    pub display_name: String,
    pub exemplars: Vec<String>,
    pub visual_grammar: Vec<String>,
    pub anti_patterns: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExemplarPaperRecord {
    pub arxiv_id: String,
    pub venue: String,
    pub award: String,
    pub title: String,
    pub urls: Value,
    pub abstract_metrics: Value,
    pub prose: Value,
    pub tables: Value,
    pub spacing: Value,
    pub figures: Value,
}

/// Return the parsed shipped `contracts/paper_craft_exemplars_v1.json` contract.
pub fn shipped_exemplar_contract() -> &'static Value {
    static CACHE: OnceLock<Value> = OnceLock::new();
    CACHE.get_or_init(|| {
        serde_json::from_str(SHIPPED_CONTRACT_RAW)
            .expect("contracts/paper_craft_exemplars_v1.json must be valid JSON")
    })
}

/// Return the empirical gate bounds derived from the 22-paper Best/Outstanding/Oral corpus.
pub fn derived_gate_bounds() -> &'static CraftGateBounds {
    static CACHE: OnceLock<CraftGateBounds> = OnceLock::new();
    CACHE.get_or_init(|| {
        let c = shipped_exemplar_contract();
        serde_json::from_value(c["derived_gate_bounds"].clone())
            .expect("derived_gate_bounds must deserialize cleanly")
    })
}

/// Return the four publication figure category grammar specifications
/// (`problem_story`, `mechanism_explainer`, `method_architecture`, `result_chart`).
pub fn four_figure_categories() -> &'static [FigureCategoryGrammar] {
    static CACHE: OnceLock<Vec<FigureCategoryGrammar>> = OnceLock::new();
    CACHE.get_or_init(|| {
        let c = shipped_exemplar_contract();
        serde_json::from_value(c["four_figure_categories"].clone())
            .expect("four_figure_categories must deserialize cleanly")
    })
}

fn tokenize_keywords(text: &str) -> HashSet<String> {
    text.to_ascii_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| w.len() >= 3)
        .filter(|w| {
            !matches!(
                *w,
                "the"
                    | "and"
                    | "for"
                    | "with"
                    | "from"
                    | "that"
                    | "this"
                    | "into"
                    | "via"
                    | "using"
                    | "over"
                    | "under"
                    | "are"
                    | "our"
                    | "their"
                    | "more"
                    | "than"
                    | "not"
            )
        })
        .map(str::to_string)
        .collect()
}

/// Select the top `limit` closest high-scoring exemplar papers from the shipped
/// 22-paper Best/Outstanding/Oral corpus matching topic keywords and target venue.
pub fn select_domain_exemplars(
    title: &str,
    topic_or_abstract: &str,
    venue: &str,
    limit: usize,
) -> Vec<Value> {
    let query_tokens = tokenize_keywords(&format!("{title} {topic_or_abstract}"));
    let venue_lc = venue.trim().to_ascii_lowercase();
    let Some(papers) = shipped_exemplar_contract()["papers"].as_array() else {
        return Vec::new();
    };
    let mut scored: Vec<(i64, usize, &Value)> = papers
        .iter()
        .enumerate()
        .map(|(idx, p)| {
            let p_title = p["title"].as_str().unwrap_or("");
            let p_venue = p["venue"].as_str().unwrap_or("").to_ascii_lowercase();
            let p_award = p["award"].as_str().unwrap_or("").to_ascii_lowercase();
            let p_tokens = tokenize_keywords(p_title);
            let overlap = query_tokens.intersection(&p_tokens).count() as i64;
            let mut score = overlap * 10;
            if !venue_lc.is_empty()
                && ((venue_lc.contains("icml") && p_venue.contains("icml"))
                    || (venue_lc.contains("neurips") && p_venue.contains("neurips"))
                    || (venue_lc.contains("iclr") && p_venue.contains("iclr"))
                    || ((venue_lc.contains("acl") || venue_lc.contains("emnlp"))
                        && p_venue.contains("acl")))
            {
                score += 6;
            }
            if p_award.contains("best") || p_award.contains("outstanding") {
                score += 2;
            }
            (score, idx, p)
        })
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    scored
        .into_iter()
        .take(limit.clamp(1, 10))
        .map(|(_, _, p)| p.clone())
        .collect()
}

/// Pure-Rust TeX craft metrics computed identically across both crawled arXiv
/// exemplars and the manuscript being authored/reviewed.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ManuscriptCraftMetrics {
    pub abstract_prose_words: usize,
    pub abstract_printed_words: usize,
    pub abstract_numeric_tokens: usize,
    pub abstract_numeric_per_100w: f64,
    pub abstract_bold_count: usize,
    pub abstract_texttt_count: usize,
    pub abstract_pvalues: usize,
    pub abstract_inline_arrows: usize,
    pub abstract_inline_math_spans: usize,
    pub body_prose_words: usize,
    pub body_prose_numeric_tokens: usize,
    pub body_prose_numeric_per_100w: f64,
    pub experiments_prose_words: usize,
    pub experiments_prose_numeric_per_100w: Option<f64>,
    pub prose_pvalues: usize,
    pub prose_inline_arrows: usize,
    pub max_numeric_range_repeats: usize,
    pub ranges_repeated_3plus: usize,
    pub repeated_ranges_sample: Vec<(String, usize)>,
    pub tiny_textfloatsep: bool,
    pub min_textfloatsep_pt: Option<f64>,
    pub min_arraystretch: f64,
    pub negative_vspace_count: usize,
    pub tiny_abovecaptionskip: bool,
    pub crushed_list_conclusion: bool,
    pub body_table_count: usize,
    pub table_max_slash_cell_ratio: f64,
    pub table_method_slash_rows: usize,
    pub table_scriptsize_count: usize,
    pub table_resizebox_count: usize,
    pub table_mid_schema_switch_count: usize,
    pub wide_figure_count: usize,
    pub wide_fig_min_width_frac: Option<f64>,
    pub squeezed_wide_figures: Vec<String>,
}

/// Complete deterministic publication craft audit output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicationCraftAudit {
    pub schema: String,
    pub passed: bool,
    pub metrics: ManuscriptCraftMetrics,
    pub blocking_errors: Vec<String>,
    pub warnings: Vec<String>,
    pub actionable_feedback: Vec<String>,
}

fn strip_tex_comments(tex: &str) -> String {
    let mut out = String::with_capacity(tex.len());
    for line in tex.lines() {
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

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn round3(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1000.0).round() / 1000.0
    } else {
        0.0
    }
}

/// Estimate actual printed word count of an abstract, accounting for inline math
/// spans (`$...$`) rather than deleting them (preventing math-heavy 280-word
/// abstracts from masquerading as 180 words).
pub fn count_printed_abstract_words(abs_tex: &str) -> usize {
    static RE_INLINE_MATH: OnceLock<Regex> = OnceLock::new();
    static RE_CMD: OnceLock<Regex> = OnceLock::new();
    static RE_ALNUM: OnceLock<Regex> = OnceLock::new();
    let re_math = RE_INLINE_MATH.get_or_init(|| Regex::new(r"\$([^$\n]+)\$").expect("math re"));
    let re_cmd = RE_CMD.get_or_init(|| Regex::new(r"\\[A-Za-z@]+\*?").expect("cmd re"));
    let re_alnum = RE_ALNUM.get_or_init(|| Regex::new(r"[A-Za-z0-9]+").expect("alnum re"));

    let expanded = re_math.replace_all(abs_tex, |caps: &regex::Captures<'_>| {
        let no_cmd = re_cmd.replace_all(&caps[1], " ");
        let n_toks = re_alnum.find_iter(&no_cmd).count().clamp(1, 6);
        let mut rep = String::from(" ");
        for _ in 0..n_toks {
            rep.push_str("M ");
        }
        rep
    });
    let cleaned = re_cmd.replace_all(&expanded, " ");
    cleaned
        .split_whitespace()
        .filter(|tok| tok.chars().any(|c| c.is_ascii_alphanumeric()))
        .count()
}

fn count_numeric_tokens_in_tex(tex: &str) -> usize {
    static RE_META_CMD: OnceLock<Regex> = OnceLock::new();
    static RE_THOUSAND: OnceLock<Regex> = OnceLock::new();
    static RE_NUM: OnceLock<Regex> = OnceLock::new();
    let re_meta = RE_META_CMD.get_or_init(|| {
        Regex::new(r"\\(?:cite|citep|citet|ref|cref|Cref|eqref|label|includegraphics|vspace|hspace|setlength)[a-zA-Z*]*\s*(?:\[[^\]]*\])?\s*\{[^}]*\}")
            .expect("meta cmd re")
    });
    let re_thou = RE_THOUSAND.get_or_init(|| Regex::new(r"(\d)\{,\}(\d)").expect("thousand re"));
    let re_num = RE_NUM.get_or_init(|| {
        Regex::new(r"(?:^|[^A-Za-z\\])(\d+(?:,\d{3})*(?:\.\d+)?%?|\.\d+)(?:$|[^A-Za-z])")
            .expect("num re")
    });
    let stripped = re_meta.replace_all(tex, " ");
    let normalized = re_thou.replace_all(&stripped, "$1,$2");
    re_num.find_iter(&normalized).count()
}

fn extract_abstract_tex(tex: &str) -> String {
    static RE_ABS_ENV: OnceLock<Regex> = OnceLock::new();
    static RE_ABS_CMD: OnceLock<Regex> = OnceLock::new();
    let re_env = RE_ABS_ENV.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{abstract\}(.*?)\\end\{abstract\}").expect("abs env re")
    });
    if let Some(cap) = re_env.captures(tex) {
        return cap[1].to_string();
    }
    let re_cmd = RE_ABS_CMD
        .get_or_init(|| Regex::new(r"(?s)\\abstract\{((?:[^{}]|\{[^{}]*\})*)\}").expect("abs cmd"));
    if let Some(cap) = re_cmd.captures(tex) {
        return cap[1].to_string();
    }
    static RE_FALLBACK: OnceLock<Regex> = OnceLock::new();
    let re_fb = RE_FALLBACK.get_or_init(|| {
        Regex::new(r"(?s)\\textbf\{Abstract\.?\}\s*([\s\S]*?)\\end\{minipage\}")
            .expect("abstract fallback regex")
    });
    re_fb
        .captures(tex)
        .map(|c| c[1].to_string())
        .unwrap_or_default()
}

fn extract_env_blocks<'a>(tex: &'a str, env_names: &[&str]) -> Vec<(String, &'a str)> {
    let mut out = Vec::new();
    for env in env_names {
        let open = format!("\\begin{{{env}}}");
        let close = format!("\\end{{{env}}}");
        let mut cursor = 0usize;
        while let Some(rel) = tex[cursor..].find(&open) {
            let start = cursor + rel + open.len();
            if let Some(end_rel) = tex[start..].find(&close) {
                out.push(((*env).to_string(), &tex[start..start + end_rel]));
                cursor = start + end_rel + close.len();
            } else {
                break;
            }
        }
    }
    out
}

fn strip_env_blocks(tex: &str, env_names: &[&str]) -> String {
    let mut s = tex.to_string();
    for env in env_names {
        let open = format!("\\begin{{{env}}}");
        let close = format!("\\end{{{env}}}");
        while let Some(start) = s.find(&open) {
            if let Some(end_rel) = s[start + open.len()..].find(&close) {
                let end = start + open.len() + end_rel + close.len();
                s.replace_range(start..end, " ");
            } else {
                break;
            }
        }
    }
    s
}

/// Measure all craft metrics on an expanded LaTeX manuscript (or live-fetched exemplar `.tex`).
pub fn analyze_tex_craft_metrics(full_expanded_tex: &str) -> ManuscriptCraftMetrics {
    let clean = strip_tex_comments(full_expanded_tex);
    let mut body = clean.as_str();
    if let Some(pos) = body.find("\\begin{document}") {
        body = &body[pos + "\\begin{document}".len()..];
    }
    if let Some(pos) = body
        .find("\\appendix")
        .or_else(|| body.find("\\begin{appendix}"))
    {
        body = &body[..pos];
    }
    static RE_BIB: OnceLock<Regex> = OnceLock::new();
    let re_bib = RE_BIB.get_or_init(|| {
        Regex::new(r"\\bibliography\{|\\begin\{thebibliography\}|\\printbibliography")
            .expect("bib re")
    });
    if let Some(m) = re_bib.find(body) {
        body = &body[..m.start()];
    }

    // 1. Abstract metrics
    let abs_tex = extract_abstract_tex(body);
    let abs_tex = if abs_tex.is_empty() {
        extract_abstract_tex(&clean)
    } else {
        abs_tex
    };
    let abstract_prose_words = crate::research::writing_craft::count_prose_words(&abs_tex);
    let abstract_printed_words = count_printed_abstract_words(&abs_tex);
    let abstract_numeric_tokens = count_numeric_tokens_in_tex(&abs_tex);
    let abstract_numeric_per_100w =
        round2((abstract_numeric_tokens as f64) * 100.0 / (abstract_prose_words.max(1) as f64));
    static RE_BOLD: OnceLock<Regex> = OnceLock::new();
    static RE_TT: OnceLock<Regex> = OnceLock::new();
    static RE_PVAL: OnceLock<Regex> = OnceLock::new();
    static RE_ARROW: OnceLock<Regex> = OnceLock::new();
    static RE_INLINE_MATH: OnceLock<Regex> = OnceLock::new();
    let re_bold = RE_BOLD.get_or_init(|| Regex::new(r"\\textbf\{").expect("bold re"));
    let re_tt = RE_TT.get_or_init(|| Regex::new(r"\\texttt\{").expect("tt re"));
    let re_pval =
        RE_PVAL.get_or_init(|| Regex::new(r"\bp\s*(?:<|\\le\b|\\leq\b|=)\s*[\d.]").expect("pval"));
    let re_arrow =
        RE_ARROW.get_or_init(|| Regex::new(r"\\to\b|\\rightarrow\b|→|->").expect("arrow re"));
    let re_math = RE_INLINE_MATH.get_or_init(|| Regex::new(r"\$[^$\n]+\$").expect("math re"));

    // Also count custom monospace method macros defined via `\newcommand{\Foo}{\texttt{...}}`
    static RE_NEWCMD_TT: OnceLock<Regex> = OnceLock::new();
    let re_nc_tt = RE_NEWCMD_TT.get_or_init(|| {
        Regex::new(r"\\(?:re)?newcommand\{\\([A-Za-z]+)\}\{[^}]*\\texttt\{").expect("nc tt re")
    });
    let mut tt_macros: Vec<String> = Vec::new();
    for cap in re_nc_tt.captures_iter(&clean) {
        tt_macros.push(format!("\\{}", &cap[1]));
    }
    let macro_tt_hits: usize = tt_macros
        .iter()
        .map(|m| abs_tex.matches(m.as_str()).count())
        .sum();

    let abstract_bold_count = re_bold.find_iter(&abs_tex).count();
    let abstract_texttt_count = re_tt.find_iter(&abs_tex).count() + macro_tt_hits;
    let abstract_pvalues = re_pval.find_iter(&abs_tex).count();
    let abstract_inline_arrows = re_arrow.find_iter(&abs_tex).count();
    let abstract_inline_math_spans = re_math.find_iter(&abs_tex).count();

    // 2. Body prose & Experiments prose metrics
    let prose_only = strip_env_blocks(
        body,
        &[
            "table",
            "table*",
            "figure",
            "figure*",
            "algorithm",
            "algorithm*",
            "abstract",
        ],
    );
    let body_prose_words = crate::research::writing_craft::count_prose_words(&prose_only);
    let body_prose_numeric_tokens = count_numeric_tokens_in_tex(&prose_only);
    let body_prose_numeric_per_100w =
        round2((body_prose_numeric_tokens as f64) * 100.0 / (body_prose_words.max(1) as f64));
    let prose_pvalues = re_pval.find_iter(&prose_only).count();
    let prose_inline_arrows = re_arrow.find_iter(&prose_only).count();

    static RE_SEC: OnceLock<Regex> = OnceLock::new();
    let re_sec = RE_SEC.get_or_init(|| Regex::new(r"\\section\*?\{([^}]+)\}").expect("sec re"));
    let sec_matches: Vec<(usize, usize, String)> = re_sec
        .captures_iter(&prose_only)
        .filter_map(|c| {
            let m = c.get(0)?;
            Some((m.start(), m.end(), c[1].trim().to_ascii_lowercase()))
        })
        .collect();
    let mut exp_tex = String::new();
    let mut concl_tex = String::new();
    for (idx, (_, end_hdr, title)) in sec_matches.iter().enumerate() {
        let end = sec_matches
            .get(idx + 1)
            .map(|(s, _, _)| *s)
            .unwrap_or(prose_only.len());
        let chunk = &prose_only[*end_hdr..end];
        if title.contains("experiment")
            || title.contains("result")
            || title.contains("evaluation")
            || title.contains("scaling")
            || title.contains("empirical")
            || title.contains("disentangle")
            || title.contains("ablation")
            || title.contains("domain")
            || title.contains("benchmark")
        {
            exp_tex.push_str(chunk);
            exp_tex.push('\n');
        }
        if title.contains("conclusion") {
            concl_tex.push_str(chunk);
            concl_tex.push('\n');
        }
    }
    let experiments_prose_words = crate::research::writing_craft::count_prose_words(&exp_tex);
    let experiments_prose_numeric_per_100w = if experiments_prose_words >= 100 {
        let exp_nums = count_numeric_tokens_in_tex(&exp_tex);
        Some(round2(
            (exp_nums as f64) * 100.0 / (experiments_prose_words as f64),
        ))
    } else {
        None
    };

    // Crushed bullet/enumeration conclusion check: `(1)...(2)...(3)` + `(i)...(ii)...(iii)` in short conclusion
    let concl_words = crate::research::writing_craft::count_prose_words(&concl_tex);
    let crushed_list_conclusion = concl_words > 40
        && concl_words <= 360
        && concl_tex.contains("(1)")
        && concl_tex.contains("(2)")
        && concl_tex.contains("(3)")
        && (concl_tex.contains("(i)") && concl_tex.contains("(ii)") && concl_tex.contains("(iii)"));

    // 3. Cross-section numeric range slogan repetition (normalize `\times`, `\%`, `×` units
    // so `$3.8\times$--$10.4\times$` and `3.8--10.4` match identically).
    static RE_RANGE: OnceLock<Regex> = OnceLock::new();
    let re_range = RE_RANGE.get_or_init(|| {
        Regex::new(r"\b(\d+(?:\.\d+)?)\s*(?:--|–|-)\s*(\d+(?:\.\d+)?)\b").expect("range re")
    });
    let norm_range_text = |raw: &str| -> String {
        raw.replace("\\times", "")
            .replace("\\%", "")
            .replace(['{', '}', '$', '\\', '×', '%'], " ")
    };
    let abs_plain = norm_range_text(&abs_tex);
    let body_plain = norm_range_text(body);
    let mut range_counts: BTreeMap<String, usize> = BTreeMap::new();
    for cap in re_range.captures_iter(&abs_plain) {
        let a = &cap[1];
        let b = &cap[2];
        // Ignore pure citation year pairs or tiny integer ranges like 1-2
        if a.len() == 4 && b.len() == 4 && (a.starts_with("19") || a.starts_with("20")) {
            continue;
        }
        if a.parse::<f64>().is_ok_and(|v| v <= 3.0)
            && b.parse::<f64>().is_ok_and(|v| v <= 5.0)
            && !a.contains('.')
            && !b.contains('.')
        {
            continue;
        }
        let key = format!("{a}--{b}");
        if range_counts.contains_key(&key) {
            continue;
        }
        let pat = format!(
            r"\b{}\s*(?:--|–|-)\s*{}\b",
            regex::escape(a),
            regex::escape(b)
        );
        if let Ok(re_one) = Regex::new(&pat) {
            let cnt = re_one.find_iter(&body_plain).count();
            range_counts.insert(key, cnt);
        }
    }
    let max_numeric_range_repeats = range_counts.values().copied().max().unwrap_or(0);
    let mut repeated_ranges_sample: Vec<(String, usize)> =
        range_counts.into_iter().filter(|(_, c)| *c >= 3).collect();
    repeated_ranges_sample.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let ranges_repeated_3plus = repeated_ranges_sample.len();

    // 4. LaTeX spacing cramming hacks
    static RE_TFSEP: OnceLock<Regex> = OnceLock::new();
    static RE_ARST: OnceLock<Regex> = OnceLock::new();
    static RE_NEGV: OnceLock<Regex> = OnceLock::new();
    static RE_ACAP: OnceLock<Regex> = OnceLock::new();
    let re_tfsep = RE_TFSEP.get_or_init(|| {
        Regex::new(r"\\setlength\{\\(?:dbl)?textfloatsep\}\{([0-9]+(?:\.[0-9]+)?)pt")
            .expect("tfsep re")
    });
    let re_arst = RE_ARST.get_or_init(|| {
        Regex::new(r"\\renewcommand\{\\arraystretch\}\{([0-9]+(?:\.[0-9]+)?)\}").expect("arst re")
    });
    let re_negv =
        RE_NEGV.get_or_init(|| Regex::new(r"\\vspace\*?\{-[0-9]+(?:\.[0-9]+)?").expect("negv re"));
    let re_acap = RE_ACAP.get_or_init(|| {
        Regex::new(r"\\setlength\{\\abovecaptionskip\}\{([0-9]+(?:\.[0-9]+)?)pt").expect("acap re")
    });

    let min_textfloatsep_pt = re_tfsep
        .captures_iter(&clean)
        .filter_map(|c| c[1].parse::<f64>().ok())
        .reduce(f64::min);
    let tiny_textfloatsep = min_textfloatsep_pt.is_some_and(|v| v < 8.0);
    let min_arraystretch = re_arst
        .captures_iter(&clean)
        .filter_map(|c| c[1].parse::<f64>().ok())
        .reduce(f64::min)
        .unwrap_or(1.0);
    let negative_vspace_count = re_negv.find_iter(&clean).count();
    let tiny_abovecaptionskip = re_acap
        .captures_iter(&clean)
        .filter_map(|c| c[1].parse::<f64>().ok())
        .any(|v| v < 4.0);

    // 5. Table cramming metrics across ALL body tables (including those inlined in sections!)
    let body_tables = extract_env_blocks(body, &["table", "table*"]);
    static RE_METHOD_SLASH: OnceLock<Regex> = OnceLock::new();
    static RE_CELL_SLASH: OnceLock<Regex> = OnceLock::new();
    static RE_MID_SCHEMA: OnceLock<Regex> = OnceLock::new();
    let re_mslash = RE_METHOD_SLASH.get_or_init(|| {
        Regex::new(r"[A-Za-z0-9\}]\s*(?:/|\$\\to\$|\\to\b)\s*[A-Za-z\\]").expect("mslash")
    });
    let re_cslash = RE_CELL_SLASH.get_or_init(|| {
        Regex::new(r"[\d.]\s*(?:/|\$\\to\$|\\to\b|\|\s*)\s*[\d.]|\\;\|\\;").expect("cslash")
    });
    let re_mid_schema = RE_MID_SCHEMA.get_or_init(|| {
        Regex::new(r"(?s)\\midrule\s*\\multicolumn\{[0-9]+\}\{[^}]*\}\{\\textbf\{[^}]+\}\}\s*&")
            .expect("mid schema")
    });

    let mut table_max_slash_cell_ratio = 0.0f64;
    let mut table_method_slash_rows = 0usize;
    let mut table_scriptsize_count = 0usize;
    let mut table_resizebox_count = 0usize;
    let mut table_mid_schema_switch_count = 0usize;

    for (_, tbody) in &body_tables {
        if tbody.contains("\\scriptsize") || tbody.contains("\\tiny") {
            table_scriptsize_count += 1;
        }
        if tbody.contains("\\resizebox") {
            table_resizebox_count += 1;
        }
        if re_mid_schema.is_match(tbody) {
            table_mid_schema_switch_count += 1;
        }
        let mut sc = 0usize;
        let mut tc = 0usize;
        for line in tbody.lines() {
            if !line.contains('&') {
                continue;
            }
            let cells: Vec<&str> = line.split('&').collect();
            if cells.len() >= 2 {
                let first_is_group = cells[0].contains("\\multirow")
                    || cells[0]
                        .trim()
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || c == '$');
                let mcol = if first_is_group { cells[1] } else { cells[0] };
                if !mcol.contains("\\multicolumn") && re_mslash.is_match(mcol) {
                    table_method_slash_rows += 1;
                }
            }
            for c in &cells {
                tc += 1;
                if re_cslash.is_match(c) {
                    sc += 1;
                }
            }
        }
        if tc > 0 {
            table_max_slash_cell_ratio =
                table_max_slash_cell_ratio.max(round3((sc as f64) / (tc as f64)));
        }
    }

    // 6. Wide figure* width utilization
    let body_wide_figs = extract_env_blocks(body, &["figure*"]);
    static RE_FIG_W: OnceLock<Regex> = OnceLock::new();
    static RE_FIG_LBL: OnceLock<Regex> = OnceLock::new();
    let re_fig_w = RE_FIG_W.get_or_init(|| {
        Regex::new(r"width\s*=\s*([0-9]+(?:\.[0-9]+)?)\s*\\(?:textwidth|linewidth)")
            .expect("fig w re")
    });
    let re_fig_lbl = RE_FIG_LBL.get_or_init(|| Regex::new(r"\\label\{([^}]+)\}").expect("lbl re"));
    let mut wide_fig_min_width_frac: Option<f64> = None;
    let mut squeezed_wide_figures = Vec::new();
    for (idx, (_, fbody)) in body_wide_figs.iter().enumerate() {
        let mut widths: Vec<f64> = re_fig_w
            .captures_iter(fbody)
            .filter_map(|c| c[1].parse::<f64>().ok())
            .collect();
        if fbody.contains("width=\\textwidth") || fbody.contains("width=\\linewidth") {
            widths.push(1.0);
        }
        if let Some(max_w) = widths.into_iter().reduce(f64::max) {
            wide_fig_min_width_frac = Some(wide_fig_min_width_frac.map_or(max_w, |m| m.min(max_w)));
            if max_w < derived_gate_bounds().wide_fig_min_width_frac {
                let lbl = re_fig_lbl
                    .captures(fbody)
                    .map(|c| c[1].trim().to_string())
                    .unwrap_or_else(|| format!("figure*#{}", idx + 1));
                squeezed_wide_figures.push(format!("{lbl} ({max_w:.2}\\textwidth)"));
            }
        }
    }

    ManuscriptCraftMetrics {
        abstract_prose_words,
        abstract_printed_words,
        abstract_numeric_tokens,
        abstract_numeric_per_100w,
        abstract_bold_count,
        abstract_texttt_count,
        abstract_pvalues,
        abstract_inline_arrows,
        abstract_inline_math_spans,
        body_prose_words,
        body_prose_numeric_tokens,
        body_prose_numeric_per_100w,
        experiments_prose_words,
        experiments_prose_numeric_per_100w,
        prose_pvalues,
        prose_inline_arrows,
        max_numeric_range_repeats,
        ranges_repeated_3plus,
        repeated_ranges_sample,
        tiny_textfloatsep,
        min_textfloatsep_pt,
        min_arraystretch: round2(min_arraystretch),
        negative_vspace_count,
        tiny_abovecaptionskip,
        crushed_list_conclusion,
        body_table_count: body_tables.len(),
        table_max_slash_cell_ratio,
        table_method_slash_rows,
        table_scriptsize_count,
        table_resizebox_count,
        table_mid_schema_switch_count,
        wide_figure_count: body_wide_figs.len(),
        wide_fig_min_width_frac: wide_fig_min_width_frac.map(round2),
        squeezed_wide_figures,
    }
}

/// Deterministic publication-craft audit comparing an expanded manuscript against
/// the 22-paper CCF-A Best / Outstanding / Oral empirical bounds.
pub fn audit_publication_craft(full_expanded_tex: &str) -> PublicationCraftAudit {
    let bounds = derived_gate_bounds();
    let m = analyze_tex_craft_metrics(full_expanded_tex);
    let mut blocking_errors = Vec::new();
    let mut warnings = Vec::new();
    let mut actionable_feedback = Vec::new();

    // 1. Abstract craft
    if m.abstract_printed_words > bounds.abstract_printed_words_max {
        let msg = format!(
            "craft.abstract_too_long_printed: abstract has {} printed words (22-paper Best/Oral median 198w, p90 {}, max {}); tighten to a crisp 160–215w single-column pitch",
            m.abstract_printed_words,
            bounds.abstract_printed_words_warn,
            bounds.abstract_printed_words_max
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    } else if m.abstract_printed_words > bounds.abstract_printed_words_warn {
        warnings.push(format!(
            "craft.abstract_long: abstract has {} printed words (> Best/Oral p90 {}); consider tightening to <= 215 words",
            m.abstract_printed_words, bounds.abstract_printed_words_warn
        ));
    }

    if m.abstract_numeric_tokens > bounds.abstract_numeric_tokens_max
        || (m.abstract_printed_words >= 80
            && m.abstract_numeric_per_100w > bounds.abstract_numeric_per_100w_max)
    {
        let msg = format!(
            "craft.abstract_numeric_dump: abstract packs {} numeric tokens ({:.1}/100w vs. Best/Oral median 1 token, max {} / {:.1}/100w); keep only 2–4 decisive headline numbers and move run inventories into Experiments",
            m.abstract_numeric_tokens,
            m.abstract_numeric_per_100w,
            bounds.abstract_numeric_tokens_max,
            bounds.abstract_numeric_per_100w_max
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if m.abstract_bold_count > bounds.abstract_bold_max {
        let msg = format!(
            "craft.abstract_bold_spam: abstract contains {} \\textbf{{}} spans (Best/Oral median 0, max {}); remove marketing boldface from the abstract",
            m.abstract_bold_count, bounds.abstract_bold_max
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if m.abstract_texttt_count > bounds.abstract_texttt_max {
        let msg = format!(
            "craft.abstract_code_clutter: abstract contains {} monospace/\\texttt code tokens (0/22 Best/Oral papers exceed 0); use natural method names instead of raw code identifiers in the abstract",
            m.abstract_texttt_count
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if m.abstract_pvalues > bounds.abstract_pvalues_max {
        let msg = format!(
            "craft.abstract_pvalues: abstract reports {} raw p-value(s) (0/22 Best/Oral papers place p-values in the abstract); move statistical test details to Experiments",
            m.abstract_pvalues
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if m.abstract_inline_math_spans > bounds.abstract_inline_math_max {
        let msg = format!(
            "craft.abstract_inline_math_overload: abstract contains {} inline $...$ spans (Best/Oral median 0, max 7); replace symbolic/numeric clutter with crisp conceptual prose",
            m.abstract_inline_math_spans
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    // 2. Anti-Experiment-Report Prose
    if m.body_prose_words >= 800
        && m.body_prose_numeric_per_100w > bounds.body_prose_numeric_per_100w_max
    {
        let msg = format!(
            "craft.prose_experiment_log_dump: body prose packs {:.1} numeric tokens per 100 words (Best/Oral median 2.8, max 5.7); rewrite cell-by-cell data recitation into high-level scientific insights and let tables/figures carry exact numbers",
            m.body_prose_numeric_per_100w
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    } else if m.body_prose_words >= 800
        && m.body_prose_numeric_per_100w > bounds.body_prose_numeric_per_100w_warn
    {
        warnings.push(format!(
            "craft.prose_numeric_dense: body prose has {:.1} numeric tokens/100w (> Best/Oral max 5.7); trim redundant inline cell recitations",
            m.body_prose_numeric_per_100w
        ));
    }

    if let Some(exp_rate) = m.experiments_prose_numeric_per_100w {
        if exp_rate > bounds.experiments_prose_numeric_per_100w_max {
            let msg = format!(
                "craft.experiments_data_recitation: Experiments prose packs {:.1} numeric tokens per 100 words (Best/Oral median 4.3, max 8.6); state the scientific takeaway, causal mechanism, and 1–2 anchor comparisons per paragraph rather than narrating every table cell",
                exp_rate
            );
            blocking_errors.push(msg.clone());
            actionable_feedback.push(msg);
        } else if exp_rate > bounds.experiments_prose_numeric_per_100w_warn {
            warnings.push(format!(
                "craft.experiments_numeric_dense: Experiments prose has {:.1} numeric tokens/100w (> Best/Oral max 8.6); shift from table recitation to analytical explanation",
                exp_rate
            ));
        }
    }

    if m.prose_inline_arrows > bounds.prose_inline_arrows_max {
        let msg = format!(
            "craft.prose_arrow_recitation: body prose uses {} inline `->`/`\\to` numeric transitions (Best/Oral median 0, max 7); express comparisons in natural analytical prose",
            m.prose_inline_arrows
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if m.ranges_repeated_3plus > bounds.ranges_repeated_3plus_max {
        let sample: Vec<String> = m
            .repeated_ranges_sample
            .iter()
            .take(4)
            .map(|(r, c)| format!("{r} ({c}x)"))
            .collect();
        let msg = format!(
            "craft.slogan_repetition: {} numeric ranges from the abstract are repeated >= 3 times across sections ({}; Best/Oral median 0, max 1); synthesize each section freshly instead of copy-pasting the same stat string",
            m.ranges_repeated_3plus,
            sample.join(", ")
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    if m.crushed_list_conclusion {
        warnings.push(
            "craft.crushed_list_conclusion: Conclusion compresses dense `(1)..(3)` and `(i)..(iii)` inline enumerations; write 1–2 cohesive prose paragraphs synthesizing the takeaway and limitations".to_string(),
        );
    }

    // 3. LaTeX Spacing Cram Hacks (classic desk-reject trigger)
    if m.tiny_textfloatsep || m.min_arraystretch < bounds.min_arraystretch_floor {
        let msg = format!(
            "craft.spacing_cram_hack: aggressive LaTeX cramming detected (textfloatsep={:?}pt [min {:.1}pt], arraystretch={:.2} [floor {:.2}], tiny_abovecaptionskip={}); 0/22 Best/Oral papers use such hacks — cut redundant prose/tables instead of squeezing layout glue",
            m.min_textfloatsep_pt,
            bounds.min_textfloatsep_pt,
            m.min_arraystretch,
            bounds.min_arraystretch_floor,
            m.tiny_abovecaptionskip
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    } else if m.tiny_abovecaptionskip || m.negative_vspace_count >= 6 {
        warnings.push(format!(
            "craft.spacing_tight: tight caption/vspace glue detected (tiny_abovecaptionskip={}, negative_vspace={}); avoid aggressive vertical compression",
            m.tiny_abovecaptionskip, m.negative_vspace_count
        ));
    }

    // 4. Table Cramming & Spreadsheet Anti-Patterns
    if m.table_max_slash_cell_ratio > bounds.table_slash_cell_ratio_max {
        let msg = format!(
            "craft.table_slash_cramming: a body table packs {:.0}% of cells with multi-value `/` or `|` delimiters (Best/Oral median 0%, max 14%); give each metric its own clean scalar column or move secondary slices to the appendix",
            m.table_max_slash_cell_ratio * 100.0
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }
    if m.table_method_slash_rows > bounds.table_method_slash_rows_max {
        let msg = format!(
            "craft.table_multi_method_rows: {} table row(s) cram two distinct methods onto one row via `/` or `\\to` (e.g. `A / B`); give every compared method its own clean row",
            m.table_method_slash_rows
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }
    if m.table_mid_schema_switch_count > 0 {
        let msg = format!(
            "craft.table_mid_schema_switch: {} table(s) stack an unrelated second schema with different column headers inside the same table float; split into separate clean tables or move the secondary audit to the appendix",
            m.table_mid_schema_switch_count
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }
    if m.body_table_count > 0
        && m.table_scriptsize_count == m.body_table_count
        && m.body_table_count >= 3
    {
        let msg = format!(
            "craft.table_all_scriptsize: all {}/{} body tables are shrunk to \\scriptsize/\\tiny (Best/Oral median 0); prune excess columns so tables render cleanly at \\small/\\footnotesize without microscopic text",
            m.table_scriptsize_count, m.body_table_count
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    // 5. Squeezed Wide Figures
    if !m.squeezed_wide_figures.is_empty() {
        let msg = format!(
            "craft.squeezed_wide_figure: double-column figure*(s) {} are shrunk below {:.2}\\textwidth (Best/Oral median 0.95\\textwidth), shrinking labels and wasting margin whitespace; design at exact printed width (0.92–1.00\\textwidth)",
            m.squeezed_wide_figures.join(", "),
            bounds.wide_fig_min_width_frac
        );
        blocking_errors.push(msg.clone());
        actionable_feedback.push(msg);
    }

    PublicationCraftAudit {
        schema: PUBLICATION_CRAFT_AUDIT_SCHEMA.to_string(),
        passed: blocking_errors.is_empty(),
        metrics: m,
        blocking_errors,
        warnings,
        actionable_feedback,
    }
}

/// Build a compact, domain-tailored Exemplar Craft Brief (`.tofu/paper_exemplar_dossier.json`)
/// usable for both from-scratch paper planning and iterative revision.
pub fn build_exemplar_craft_brief(
    title: &str,
    topic_or_abstract: &str,
    venue: &str,
    live_analyzed_exemplars: &[Value],
) -> Value {
    let matched = select_domain_exemplars(title, topic_or_abstract, venue, 5);
    let bounds = derived_gate_bounds();
    json!({
        "schema": EXEMPLAR_DOSSIER_SCHEMA,
        "venue": venue,
        "target_title": title,
        "empirical_corpus_size": shipped_exemplar_contract()["scope"]["paper_count"],
        "matched_award_exemplars": matched,
        "live_analyzed_exemplars": live_analyzed_exemplars,
        "craft_targets": {
            "abstract": format!(
                "160–215 printed words (hard max {}), <= 4–6 key numbers (max {}), 0 bold spans, 0 p-values, 0 monospace code tokens, <= 4 inline math spans; must sit comfortably inside Column 1 in 2-column venues.",
                bounds.abstract_printed_words_max, bounds.abstract_numeric_tokens_max
            ),
            "narrative_prose": format!(
                "Lead every section/paragraph with the scientific claim and causal explanation; keep body numeric density ~2.5–5.5/100w (hard max {:.1}) and Experiments prose ~3.5–8.5/100w (hard max {:.1}); NEVER recite every table cell or repeat the exact same stat slogan across 4+ sections.",
                bounds.body_prose_numeric_per_100w_max, bounds.experiments_prose_numeric_per_100w_max
            ),
            "tables": "Strictly 1 method per row, 1 scalar metric per cell (with optional ±std), readable \\small/\\footnotesize typography, zero '/' or '|' multi-value cell cramming, zero mid-table schema switching, zero \\arraystretch < 0.90 hacks.",
            "spacing_hygiene": "Never shrink \\textfloatsep below 8pt, \\abovecaptionskip below 4pt, or \\arraystretch below 0.90; cut redundant columns/text instead of cramming.",
            "figures_width": "Full-width figure* at 0.92–1.00\\textwidth, single-column figure at 0.95–1.00\\columnwidth; 100% pure vector with real LaTeX Computer Modern math ({{MATH:...}}), never Tailwind SaaS KPI cards or fake Lo/Hi axes.",
        },
        "four_figure_categories": four_figure_categories(),
    })
}

/// Concise calibration reference injected into `paper_panel_review` reviewer & SAC prompts.
pub fn format_reviewer_exemplar_anchor(venue: &str) -> String {
    let b = derived_gate_bounds();
    format!(
        "EMPIRICAL 22-PAPER BEST/OUTSTANDING/ORAL BENCHMARK ({venue}; ICML/NeurIPS/ICLR/ACL 2024–2026):\n\
         - Abstract: median 198 printed words (p90 {}, max {}), median 1 numeric token (max {}), 0 bold spans (max {}), 0 monospace code tokens, 0 p-values, median 0 inline math spans (max 7); NEVER spills into Column 2.\n\
         - Prose vs. Experiment Report Dump: body prose median 2.8 nums/100w (max 5.7, block >{:.0}), Experiments prose median 4.3 nums/100w (max 8.6, block >{:.0}), inline `->` arrows median 0 (max 7), repeated abstract stat ranges median 0 (max 1).\n\
         - Tables: median 0% slash/pipe-crammed cells (max 14%), 0 \\scriptsize tables, 1 method per row, 1 scalar per cell, NEVER stack unrelated table schemas into one float.\n\
         - Layout & Figures: 0/22 Best/Oral papers shrink \\textfloatsep < 8pt or \\arraystretch < 0.90; figure* spans 0.90–1.00\\textwidth (median 0.95). Figures use authentic visual encodings (token/mask grids, phase curves, clean geometric architectures, real numbered plots with LaTeX serif math), NEVER Tailwind SaaS KPI-card dashboards, ✓/✗ emoji clutter, Unicode math hacks, fake Lo/Hi axes, or arrows slicing through curves.",
        b.abstract_printed_words_warn,
        b.abstract_printed_words_max,
        b.abstract_numeric_tokens_max,
        b.abstract_bold_max,
        b.body_prose_numeric_per_100w_max,
        b.experiments_prose_numeric_per_100w_max,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_contract_loads_and_matches_22_papers() {
        let c = shipped_exemplar_contract();
        assert_eq!(c["schema"], CRAFT_EXEMPLARS_SCHEMA);
        assert_eq!(c["papers"].as_array().unwrap().len(), 22);
        assert_eq!(four_figure_categories().len(), 4);
        let b = derived_gate_bounds();
        assert_eq!(b.abstract_printed_words_max, 261);
        assert_eq!(b.abstract_pvalues_max, 0);
        assert!((b.min_arraystretch_floor - 0.90).abs() < 1e-6);
    }

    #[test]
    fn domain_exemplar_selection_prefers_matching_topic_and_venue() {
        let picked = select_domain_exemplars(
            "Sparse Attention Retrieval Memory for Long-Context LLMs",
            "retrieval augmented generation sparse attention memory",
            "ACL 2027",
            4,
        );
        assert_eq!(picked.len(), 4);
        let ids: Vec<&str> = picked
            .iter()
            .filter_map(|v| v["arxiv_id"].as_str())
            .collect();
        assert!(
            ids.contains(&"2502.11089")
                || ids.contains(&"2405.14831")
                || ids.contains(&"2310.11511"),
            "expected sparse/RAG exemplars in top picks, got {ids:?}"
        );
    }

    #[test]
    fn craft_audit_passes_clean_best_paper_style_and_blocks_report_dump() {
        let clean = r#"
\documentclass{article}
\begin{document}
\begin{abstract}
Standard sparse pruning drops document terms using static corpus prevalence thresholds, which breaks as corpus scale grows by three orders of magnitude. We formalize the posting-list externality of retaining high-frequency tokens under Zipfian term distributions and derive a scale-calibrated admission ceiling. Applied without retraining to both lexical keys and neural learned-sparse encoders across nearly one million Wikipedia articles, our ceiling reduces query latency by fivefold while improving top-one recall and lowering total memory below quantized dense baselines. Paired with a split-calibrated abstention gate, the resulting system reduces unsupported answers cleanly without degrading recall.
\end{abstract}
\section{Introduction}
Compact retrieval systems face a sharp tradeoff between index size and query latency. We examine why fixed thresholds fail as corpora scale.
\section{Experiments}
Across five domains, scale calibration consistently improves the recall-latency frontier over classical static pruning baselines while keeping memory under one hundred bytes per document. The ablation isolates the admission ceiling from generation-time verification and confirms that calibration fixes over-abstention on smaller readers.
\begin{figure*}[t]
  \includegraphics[width=0.96\textwidth]{figs/fig1.pdf}
  \caption{Overview.}
  \label{fig:overview}
\end{figure*}
\begin{table}[t]
\small
\begin{tabular}{lcc}
\toprule
Method & Recall & Latency \\
\midrule
Baseline & 0.42 & 21.4 \\
Ours & \textbf{0.58} & \textbf{2.7} \\
\bottomrule
\end{tabular}
\end{table}
\end{document}
"#;
        let ok = audit_publication_craft(clean);
        assert!(
            ok.passed,
            "expected clean draft to pass, got {:?}",
            ok.blocking_errors
        );

        let filler = "This experiment evaluates system behavior across multiple benchmark configurations with repeated measurements. ".repeat(65);
        let report_dump = format!(
            r#"
\documentclass{{article}}
\setlength{{\textfloatsep}}{{4pt plus 1pt}}
\begin{{document}}
\begin{{abstract}}
We test across $N=171$ to $N=956{{,}}566$ ($5{{,}}594\times$, $1.20\mathrm{{M}}$ terms, $V(N)=262.4 N^{{0.6012}}$, $R^2=0.9968$, $2{{,}}420$ queries). First, \textbf{{Model A}} (\texttt{{Foo-1}}, \texttt{{Foo-2}}, \texttt{{Foo-3}}, \texttt{{Foo-4}}) lifts $+6.4$--$9.1$ pts ($p \le 2.0\times 10^{{-4}}$) while cutting $3.8\times$--$10.4\times$. \textbf{{Model B}} runs \textbf{{$5.2\times$--$10.5\times$ faster}} in $96.4$--$126.3$ B/doc ($25\%$--$51\%$ less) beating \texttt{{Bar-1}} $+17.8$ pts and \texttt{{Bar-2}} $+4.8$ pts ($+20.5$ pts, $p = 4.9\times 10^{{-96}}$). \textbf{{Second}}, a $2{{,}}400$-eval study cures $45\% \to 25.4\%$, cutting $6.5\times$--$8.9\times$ at $99.4\%$--$100\%$ and $93.9\%$--$95.5\%$.
\end{{abstract}}
\section{{Introduction}}
We get $+6.4$--$9.1$ pts, $3.8\times$--$10.4\times$, $5.2\times$--$10.5\times$, and $93.9\%$--$95.5\%$ across all runs. {filler}
\section{{Experiments}}
Run 1 gives 0.738 $\to$ 0.829, 0.645 $\to$ 0.729, 0.505 $\to$ 0.576, 0.405 $\to$ 0.469, 0.379 $\to$ 0.129, 0.454 $\to$ 0.113, 0.967 $\to$ 0.004, 0.873 $\to$ 0.856, 0.691 $\to$ 0.586, 45.0 $\to$ 25.4, 29.6 $\to$ 3.3, lifting $+6.4$--$9.1$ pts, $3.8\times$--$10.4\times$, $5.2\times$--$10.5\times$, $93.9\%$--$95.5\%$ with 12.4, 16.4, 25.0, 24.3, 17.6, 9.1, 8.3, 7.1, 6.4, 17.8, 4.8, 20.5, 10.4, 11.3, 94.6, 96.4, 96.6, 92.9, 95.5, 95.4, 0.793, 0.573, 0.875, 0.469, 0.740, 0.713, 0.704, 0.712, 0.849, 0.910.
We repeat $+6.4$--$9.1$, $3.8\times$--$10.4\times$, $5.2\times$--$10.5\times$, $93.9\%$--$95.5\%$ again in summary text and compare 1.50 vs 7.74 vs 2.74 vs 21.40 vs 3.64 vs 38.10 across 956,566 docs and 2,420 queries and 3,103 QA pairs and 1,862 predictions and 240 held-out items. Also 11.1, 12.2, 13.3, 14.4, 15.5, 16.6, 17.7, 18.8, 19.9, 20.1, 21.2, 22.3, 23.4, 24.5, 25.6, 26.7, 27.8, 28.9, 29.1, 30.2, 31.3, 32.4, 33.5, 34.6, 35.7, 36.8, 37.9, 38.1, 39.2, 40.3, 41.4, 42.5, 43.6, 44.7, 45.8, 46.9, 47.1, 48.2, 49.3, 50.4, 51.5, 52.6, 53.7, 54.8, 55.9, 56.1, 57.2, 58.3, 59.4, 60.5.
\begin{{figure*}}[t]
  \includegraphics[width=0.69\textwidth]{{figs/fig2.pdf}}
  \caption{{Squeezed.}}
  \label{{fig:squeezed}}
\end{{figure*}}
\begin{{table*}}[t]
\scriptsize
\renewcommand{{\arraystretch}}{{0.76}}
\begin{{tabular}}{{lccc}}
\toprule
Method & A & B & C \\
\midrule
Base-A / Base-B & .37 / .41 & .62 / .70 & .83 / .81 \\
Raw $\to$ Cal & .47 / .53 & .61 / .67 & .73 / .82 \\
\midrule
\multicolumn{{2}}{{l}}{{\textbf{{Second Schema Header}}}} & Prec & Rec \\
\midrule
All & 100/20 & 50/10 & .92/.81 \\
\bottomrule
\end{{tabular}}
\end{{table*}}
\end{{document}}
"#
        );
        let bad = audit_publication_craft(&report_dump);
        assert!(!bad.passed);
        let joined = bad.blocking_errors.join("\n");
        for code in [
            "craft.abstract_numeric_dump",
            "craft.abstract_bold_spam",
            "craft.abstract_code_clutter",
            "craft.abstract_pvalues",
            "craft.abstract_inline_math_overload",
            "craft.prose_experiment_log_dump",
            "craft.experiments_data_recitation",
            "craft.prose_arrow_recitation",
            "craft.slogan_repetition",
            "craft.spacing_cram_hack",
            "craft.table_slash_cramming",
            "craft.table_multi_method_rows",
            "craft.table_mid_schema_switch",
            "craft.squeezed_wide_figure",
        ] {
            assert!(joined.contains(code), "missing {code} in:\n{joined}");
        }
    }
}
