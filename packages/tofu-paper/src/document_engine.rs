//! Pure-Rust CCF-A document structural gates, promise-to-table completeness audit,
//! TikZ/pgfplots & booktabs publication-quality checks, and closed-loop simulated
//! PC review convergence state machine.
//!
//! Zero CPython / `libpython` linkage; `unsafe_code = "forbid"`.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

// ── 1. LaTeX prose & structural syntax gate ──────────────────────────────

const ARGUMENT_COMMANDS: &[&str] = &[
    "includegraphics",
    "multicolumn",
    "citeauthor",
    "setlength",
    "usepackage",
    "resizebox",
    "scalebox",
    "citeyear",
    "cmidrule",
    "autoref",
    "hspace",
    "vspace",
    "citep",
    "citet",
    "eqref",
    "label",
    "begin",
    "input",
    "cline",
    "cite",
    "cref",
    "Cref",
    "href",
    "ref",
    "url",
    "end",
];

const MATH_ENV_NAMES: &[&str] = &[
    "equation",
    "align",
    "gather",
    "multline",
    "eqnarray",
    "math",
    "displaymath",
    "flalign",
    "alignat",
];

fn arg_cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let alts = ARGUMENT_COMMANDS.join("|");
        Regex::new(&format!(
            r"\\(?:{alts})\*?(?:\[[^\]]*\])*(?:\{{[^{{}}]*\}})*"
        ))
        .unwrap()
    })
}

fn code_cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:texttt|path|nolinkurl|lstinline|code)\*?\{[^{}]*\}").unwrap()
    })
}

fn math_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let alts = MATH_ENV_NAMES.join("|");
        Regex::new(&format!(
            r"(?s)\\begin\{{({alts})\*?\}}.*?\\end\{{(?:{alts})\*?\}}"
        ))
        .unwrap()
    })
}

fn display_math_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\$\$.*?\$\$|\\\[.*?\\\]|\\\(.*?\\\)").unwrap())
}

fn env_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(begin|end)\{([A-Za-z0-9*]+)\}").unwrap())
}

fn tabular_begin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\{(tabular\*?)\}").unwrap())
}

/// Extract a single balanced `{...}` group starting at `start` (skipping leading whitespace).
/// Returns `(inner_slice, byte_index_after_closing_brace)`.
fn extract_balanced_brace(text: &str, mut pos: usize) -> Option<(&str, usize)> {
    let bytes = text.as_bytes();
    while pos < bytes.len() && bytes[pos].is_ascii_whitespace() {
        pos += 1;
    }
    if pos >= bytes.len() || bytes[pos] != b'{' {
        return None;
    }
    let content_start = pos + 1;
    let mut depth = 1usize;
    let mut i = content_start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == b'{' {
            depth += 1;
        } else if b == b'}' {
            depth -= 1;
            if depth == 0 {
                return Some((&text[content_start..i], i + 1));
            }
        }
        i += 1;
    }
    None
}

fn strip_verb_spans(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"\\verb") {
            let mut j = i + 5;
            if j < bytes.len() && bytes[j] == b'*' {
                j += 1;
            }
            if j < bytes.len() {
                let delim = bytes[j];
                if !delim.is_ascii_alphabetic() && !delim.is_ascii_whitespace() {
                    if let Some(end_rel) = bytes[j + 1..].iter().position(|&b| b == delim) {
                        out.push(' ');
                        i = j + 1 + end_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = text[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn strip_unescaped_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for (idx, line) in text.split('\n').enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        let trimmed = line.trim_start();
        if trimmed.starts_with('%') {
            continue;
        }
        let mut prev_bs = false;
        let mut cut = line.len();
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        for (pos, &(byte_idx, ch)) in chars.iter().enumerate() {
            if ch == '%' && !prev_bs {
                let prev_non_ws = chars[..pos]
                    .iter()
                    .rev()
                    .find(|(_, c)| !c.is_whitespace())
                    .map(|(_, c)| *c);
                if prev_non_ws.map(|c| c.is_ascii_digit()).unwrap_or(false) {
                    prev_bs = false;
                    continue;
                }
                cut = byte_idx;
                break;
            }
            prev_bs = ch == '\\' && !prev_bs;
        }
        out.push_str(&line[..cut]);
    }
    out
}

fn strip_inline_math(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut i = 0usize;
    while i < n {
        let (_, ch) = chars[i];
        let escaped = i > 0 && chars[i - 1].1 == '\\';
        if ch == '$' && !escaped {
            let mut j = i + 1;
            let mut closed = None;
            while j < n {
                let (_, cj) = chars[j];
                if cj == '\n' {
                    break;
                }
                let esc_j = chars[j - 1].1 == '\\';
                if cj == '$' && !esc_j {
                    closed = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end_idx) = closed {
                out.push(' ');
                i = end_idx + 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn find_unescaped_pct_samples(raw: &str) -> Vec<String> {
    let mut samples: Vec<String> = Vec::new();
    for line in raw.lines() {
        let stripped = line.trim_start();
        if stripped.is_empty() || stripped.starts_with('%') {
            continue;
        }
        let no_verb = strip_verb_spans(line);
        let chars: Vec<(usize, char)> = no_verb.char_indices().collect();
        for (pos, &(byte_idx, ch)) in chars.iter().enumerate() {
            if ch != '%' {
                continue;
            }
            let mut bs = 0usize;
            let mut k = pos;
            while k > 0 && chars[k - 1].1 == '\\' {
                bs += 1;
                k -= 1;
            }
            if bs % 2 == 1 {
                continue;
            }
            let prev_non_ws = chars[..pos]
                .iter()
                .rev()
                .find(|(_, c)| !c.is_whitespace())
                .map(|(_, c)| *c);
            let is_num_pct = prev_non_ws.map(|c| c.is_ascii_digit()).unwrap_or(false);
            let prev_is_prose = pos > 0
                && matches!(
                    chars[pos - 1].1,
                    'A'..='Z' | 'a'..='z' | '0'..='9' | '.' | ',' | ';' | ':' | ')'
                );
            let rest_has_text = !no_verb[byte_idx + 1..].trim().is_empty();
            if is_num_pct || (prev_is_prose && rest_has_text) {
                let lo = pos.saturating_sub(12);
                let hi = (pos + 18).min(chars.len());
                let start_b = chars[lo].0;
                let end_b = if hi < chars.len() {
                    chars[hi].0
                } else {
                    no_verb.len()
                };
                samples.push(no_verb[start_b..end_b].trim().to_string());
                break;
            }
        }
    }
    samples
}

fn count_tabular_columns(spec: &str) -> usize {
    let mut cols = 0usize;
    let mut depth = 0usize;
    let mut chars = spec.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            'l' | 'c' | 'r' | 'p' | 'm' | 'b' | 'X' | 'S' if depth == 0 => cols += 1,
            '*' if depth == 0 => {
                while let Some(&nc) = chars.peek() {
                    if nc.is_whitespace() {
                        chars.next();
                    } else {
                        break;
                    }
                }
                if chars.peek() == Some(&'{') {
                    chars.next();
                    let mut num_s = String::new();
                    for nc in chars.by_ref() {
                        if nc == '}' {
                            break;
                        }
                        num_s.push(nc);
                    }
                    let mult = num_s.trim().parse::<usize>().unwrap_or(1);
                    if chars.peek() == Some(&'{') {
                        chars.next();
                        let mut inner = String::new();
                        let mut d = 1usize;
                        for nc in chars.by_ref() {
                            if nc == '{' {
                                d += 1;
                            } else if nc == '}' {
                                d -= 1;
                                if d == 0 {
                                    break;
                                }
                            }
                            inner.push(nc);
                        }
                        cols += mult * count_tabular_columns(&inner);
                    }
                }
            }
            _ => {}
        }
    }
    cols
}

fn check_tabular_columns(section_id: &str, structural: &str, errors: &mut Vec<String>) {
    let mut search_from = 0usize;
    while let Some(m) = tabular_begin_re().captures(&structural[search_from..]) {
        let full = m.get(0).unwrap();
        let env_name = m.get(1).unwrap().as_str();
        let mut cursor = search_from + full.end();
        if env_name == "tabular*" {
            let Some((_, next_pos)) = extract_balanced_brace(structural, cursor) else {
                search_from = cursor;
                continue;
            };
            cursor = next_pos;
        }
        let bytes = structural.as_bytes();
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor < bytes.len() && bytes[cursor] == b'[' {
            if let Some(close_rel) = structural[cursor + 1..].find(']') {
                cursor = cursor + 1 + close_rel + 1;
            }
        }
        let Some((spec, body_start)) = extract_balanced_brace(structural, cursor) else {
            search_from = cursor;
            continue;
        };
        let expected_cols = count_tabular_columns(spec);
        let end_rel = structural[body_start..].find("\\end{tabular");
        let Some(end_offset) = end_rel else {
            break;
        };
        let body = &structural[body_start..body_start + end_offset];
        search_from = body_start + end_offset + 12;

        if expected_cols == 0 {
            continue;
        }
        for row in body.split("\\\\") {
            let trimmed = row.trim();
            if trimmed.is_empty()
                || trimmed.contains("\\multicolumn")
                || trimmed.starts_with("\\toprule")
                || trimmed.starts_with("\\midrule")
                || trimmed.starts_with("\\bottomrule")
                || trimmed.starts_with("\\hline")
                || trimmed.starts_with("\\cmidrule")
            {
                let after_rules: String = trimmed
                    .lines()
                    .filter(|l| {
                        let lt = l.trim();
                        !lt.is_empty()
                            && !lt.starts_with("\\toprule")
                            && !lt.starts_with("\\midrule")
                            && !lt.starts_with("\\bottomrule")
                            && !lt.starts_with("\\hline")
                            && !lt.starts_with("\\cmidrule")
                            && !lt.starts_with("\\cline")
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                if after_rules.trim().is_empty() || after_rules.contains("\\multicolumn") {
                    continue;
                }
                let amp_count = count_unescaped_ampersands(&after_rules);
                if amp_count > 0 && amp_count + 1 != expected_cols {
                    errors.push(format!(
                        "draft.latex-syntax: section {section_id:?} tabular declares {expected_cols} columns ({spec:?}) but row has {} cells: {:?}",
                        amp_count + 1,
                        after_rules.chars().take(60).collect::<String>()
                    ));
                    break;
                }
                continue;
            }
            let amp_count = count_unescaped_ampersands(trimmed);
            if amp_count > 0 && amp_count + 1 != expected_cols {
                errors.push(format!(
                    "draft.latex-syntax: section {section_id:?} tabular declares {expected_cols} columns ({spec:?}) but row has {} cells: {:?}",
                    amp_count + 1,
                    trimmed.chars().take(60).collect::<String>()
                ));
                break;
            }
        }
    }
}

fn count_unescaped_ampersands(s: &str) -> usize {
    let mut cnt = 0usize;
    let mut prev_bs = false;
    for ch in s.chars() {
        if ch == '&' && !prev_bs {
            cnt += 1;
        }
        prev_bs = ch == '\\' && !prev_bs;
    }
    cnt
}

/// Pure-Rust deterministic LaTeX prose & structural syntax gate.
pub fn latex_syntax_audit(section_id: &str, text: &str, check_balance: bool) -> Vec<String> {
    let mut errors: Vec<String> = Vec::new();
    let pct_samples = find_unescaped_pct_samples(text);
    if !pct_samples.is_empty() {
        let preview: Vec<String> = pct_samples.into_iter().take(3).collect();
        errors.push(format!(
            "draft.latex-syntax: section {section_id:?} has unescaped \"%\" in prose (must be \"\\%\" or it comments out the rest of the line): {preview:?}"
        ));
    }

    let mut prose = strip_unescaped_comments(text);
    prose = strip_verb_spans(&prose);
    prose = math_env_re().replace_all(&prose, " ").into_owned();
    prose = display_math_re().replace_all(&prose, " ").into_owned();
    prose = strip_inline_math(&prose);
    prose = code_cmd_re().replace_all(&prose, " ").into_owned();
    prose = arg_cmd_re().replace_all(&prose, " ").into_owned();

    let pchars: Vec<(usize, char)> = prose.char_indices().collect();
    for (pos, &(_, ch)) in pchars.iter().enumerate() {
        if ch == '_' {
            let mut bs = 0usize;
            let mut k = pos;
            while k > 0 && pchars[k - 1].1 == '\\' {
                bs += 1;
                k -= 1;
            }
            if bs % 2 == 0 {
                let lo = pos.saturating_sub(12);
                let hi = (pos + 12).min(pchars.len());
                let sb = pchars[lo].0;
                let eb = if hi < pchars.len() {
                    pchars[hi].0
                } else {
                    prose.len()
                };
                let sample = prose[sb..eb].trim();
                errors.push(format!(
                    "draft.latex-syntax: section {section_id:?} has unescaped \"_\" outside math/code ({sample:?}); escape as \"\\_\" or wrap in math/\\texttt"
                ));
                break;
            }
        }
    }

    if !check_balance {
        return errors;
    }

    let structural = strip_verb_spans(&strip_unescaped_comments(text));

    let mut env_stack: Vec<String> = Vec::new();
    for cap in env_token_re().captures_iter(&structural) {
        let kind = &cap[1];
        let name = cap[2].to_string();
        if kind == "begin" {
            env_stack.push(name);
        } else if env_stack.last().map(String::as_str) == Some(name.as_str()) {
            env_stack.pop();
        } else {
            errors.push(format!(
                "draft.latex-syntax: section {section_id:?} has unmatched \\end{{{name}}}"
            ));
            break;
        }
    }
    if !env_stack.is_empty() {
        let preview: Vec<String> = env_stack.into_iter().take(3).collect();
        errors.push(format!(
            "draft.latex-syntax: section {section_id:?} has unclosed environment(s): {preview:?}"
        ));
    }

    let mut depth = 0_i64;
    let mut prev_bs = false;
    let mut unbalanced = false;
    for ch in structural.chars() {
        if prev_bs {
            prev_bs = false;
            continue;
        }
        if ch == '\\' {
            prev_bs = true;
            continue;
        }
        if ch == '{' {
            depth += 1;
        } else if ch == '}' {
            depth -= 1;
            if depth < 0 {
                unbalanced = true;
                break;
            }
        }
    }
    if unbalanced || depth != 0 {
        errors.push(format!(
            "draft.latex-syntax: section {section_id:?} has unbalanced curly braces {{ / }}"
        ));
    }

    check_tabular_columns(section_id, &structural, &mut errors);
    errors
}

// ── 2. Promise-to-Table & Ablation Completeness Audit ────────────────────

fn label_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\label\{([^}]+)\}").unwrap())
}

fn ref_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(?:ref|eqref|autoref|cref|Cref)\{([^}]+)\}").unwrap())
}

fn placeholder_cell_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:TBD|TODO|XXX|FIXME)\b").unwrap())
}

/// Verify that every promised experimental arm/ablation appears in the experiments
/// section/tables, no placeholder tokens (`TBD`/`TODO`) remain, and all internal
/// `\ref{...}` resolve to defined `\label{...}`.
pub fn promise_table_ablation_audit(
    sections: &serde_json::Map<String, Value>,
    required_arms: &[String],
) -> Value {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let mut all_labels: HashSet<String> = HashSet::new();
    let mut all_refs: Vec<(String, String)> = Vec::new();
    let mut experiments_text = String::new();

    for (sid, val) in sections {
        let Some(body) = val.as_str() else {
            continue;
        };
        if placeholder_cell_re().is_match(body) {
            errors.push(format!(
                "paper.completeness: section {sid:?} contains unfinished placeholder (TBD/TODO/FIXME)"
            ));
        }
        for cap in label_re().captures_iter(body) {
            all_labels.insert(cap[1].trim().to_string());
        }
        for cap in ref_re().captures_iter(body) {
            all_refs.push((sid.clone(), cap[1].trim().to_string()));
        }
        if sid.contains("experiment") || sid.contains("result") || sid.contains("eval") {
            experiments_text.push_str(body);
            experiments_text.push('\n');
        }
    }

    let exp_lc = experiments_text
        .replace("\\_", "_")
        .replace("\\-", "-")
        .replace("\\&", "&")
        .replace("\\%", "%")
        .to_lowercase();
    let mut missing_arms: Vec<String> = Vec::new();
    for arm in required_arms {
        let cleaned = arm.trim();
        if cleaned.is_empty() {
            continue;
        }
        let norm_space = cleaned.replace('_', " ").to_lowercase();
        let norm_dash = cleaned.replace('_', "-").to_lowercase();
        let norm_raw = cleaned.to_lowercase();
        if !exp_lc.contains(&norm_raw)
            && !exp_lc.contains(&norm_space)
            && !exp_lc.contains(&norm_dash)
        {
            missing_arms.push(cleaned.to_string());
        }
    }
    if !missing_arms.is_empty() {
        errors.push(format!(
            "paper.ablation-completeness: experiments section omits required baseline/ablation arm(s): {missing_arms:?}"
        ));
    }

    let mut dangling: Vec<String> = Vec::new();
    for (sid, target) in all_refs {
        if !all_labels.contains(&target) && !target.starts_with("fig:") {
            dangling.push(format!("{sid}:\\ref{{{target}}}"));
        }
    }
    if !dangling.is_empty() {
        warnings.push(format!(
            "unresolved internal cross-references within drafted sections: {:?}",
            dangling.iter().take(6).collect::<Vec<_>>()
        ));
    }

    json!({
        "passed": errors.is_empty(),
        "errors": errors,
        "warnings": warnings,
        "missing_arms": missing_arms,
        "defined_labels": all_labels.len(),
    })
}

// ── 3. TikZ/pgfplots Figure Quality Audit ────────────────────────────────

/// Deterministic publication-quality audit over generated TikZ/pgfplots/composite `.tex`
/// sources, calibrated against our empirical CCF-A LaTeX corpus standards (all 12 archetypes).
pub fn pgfplots_figure_quality_audit(figures: &[(String, String)]) -> Value {
    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for (name, tex) in figures {
        let has_vector_env = tex.contains("\\begin{axis}")
            || tex.contains("\\begin{groupplot}")
            || tex.contains("\\begin{tikzpicture}")
            || (tex.contains("\\begin{minipage}") && tex.contains("\\begin{tikzpicture}"));
        if !has_vector_env {
            errors.push(format!(
                "figure {name:?}: missing TikZ/pgfplots vector environment"
            ));
            continue;
        }
        if tex.contains("\\tiny") {
            warnings.push(format!(
                "figure {name:?}: uses \\tiny font which hurts readability in two-column CCF-A PDFs"
            ));
        }
        if tex.contains("\\resizebox{\\linewidth}{!}") {
            warnings.push(format!(
                "figure {name:?}: uses \\resizebox{{\\linewidth}}{{!}} which scales up small figures; prefer shrink-only \\begin{{adjustbox}}{{max width=\\linewidth}}"
            ));
        }
        if tex.contains("\\begin{axis}") {
            let is_horizontal = tex.contains("xbar");
            if is_horizontal {
                if !tex.contains("xlabel") {
                    errors.push(format!(
                        "figure {name:?}: horizontal pgfplots bar axis missing xlabel"
                    ));
                }
                if !tex.contains("ylabel")
                    && !tex.contains("symbolic y coords")
                    && !tex.contains("yticklabels")
                {
                    errors.push(format!(
                        "figure {name:?}: horizontal pgfplots bar axis missing yticklabels"
                    ));
                }
            } else {
                if !tex.contains("ylabel") {
                    errors.push(format!("figure {name:?}: pgfplots axis missing ylabel"));
                }
                if !tex.contains("xlabel")
                    && !tex.contains("symbolic x coords")
                    && !tex.contains("xticklabels")
                {
                    errors.push(format!(
                        "figure {name:?}: pgfplots axis missing xlabel or categorical xticklabels"
                    ));
                }
            }
            if tex.contains("nodes near coords")
                && !tex.contains("enlarge y limits")
                && !is_horizontal
            {
                warnings.push(format!(
                    "figure {name:?}: nodes near coords without enlarge y limits risks clipping bar labels"
                ));
            }
            if !tex.contains("axis lines") && !tex.contains("axis x line") {
                warnings.push(format!(
                    "figure {name:?}: boxed 4-spine axis; CCF-A top papers prefer clean open spines (axis lines*=left)"
                ));
            }
            if !tex.contains("definecolor") && !tex.contains("tofu") && !tex.contains("oiBlue") {
                warnings.push(format!(
                    "figure {name:?}: relies on default primary pgfplots colors instead of a curated publication palette"
                ));
            }
        }
    }

    json!({
        "passed": errors.is_empty(),
        "errors": errors,
        "warnings": warnings,
        "checked_figures": figures.len(),
    })
}

// ── 4. Closed-Loop CCF-A Simulated PC Review Convergence Engine ──────────

fn classify_revision_action(section: &str, text: &str) -> &'static str {
    let combined = format!("{} {}", section.to_lowercase(), text.to_lowercase());
    if combined.contains("novelty")
        || combined.contains("incremental")
        || combined.contains("contribution")
        || combined.contains("prior work")
        || combined.contains("related work")
    {
        "novelty_positioning"
    } else if combined.contains("ablation")
        || combined.contains("baseline")
        || combined.contains("control")
    {
        "ablation_completion"
    } else if combined.contains("theorem")
        || combined.contains("proof")
        || combined.contains("bias")
        || combined.contains("bound")
        || combined.contains("theory")
        || combined.contains("pseudocode")
    {
        "theory_rigor"
    } else if combined.contains("experiment")
        || combined.contains("dataset")
        || combined.contains("benchmark")
        || combined.contains("runtime")
        || combined.contains("latency")
        || combined.contains("memory")
        || combined.contains("seed")
    {
        "experiment_expansion"
    } else if combined.contains("figure")
        || combined.contains("table")
        || combined.contains("plot")
        || combined.contains("visual")
        || combined.contains("caption")
    {
        "figure_table_upgrade"
    } else {
        "writing_clarity"
    }
}

fn pc_badness_tuple(report: &Value) -> (i64, i64, i64, i64, i64, i64) {
    let ac_meta = report
        .get("area_chair")
        .and_then(|v| v.get("meta"))
        .unwrap_or(&Value::Null);
    let fatal_count = ac_meta
        .get("fatal_flaws")
        .and_then(Value::as_array)
        .map(|a| a.len() as i64)
        .unwrap_or(0);
    let overall_x10 =
        (report.get("overall").and_then(Value::as_f64).unwrap_or(0.0) * 10.0).round() as i64;
    let mean_overall_x100 = (report
        .get("mean_overall")
        .and_then(Value::as_f64)
        .unwrap_or(0.0)
        * 100.0)
        .round() as i64;
    let scores = report.get("mean_scores").and_then(Value::as_object);
    let score_x100 = |k: &str| -> i64 {
        (scores
            .and_then(|m| m.get(k))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            * 100.0)
            .round() as i64
    };
    (
        fatal_count,
        -overall_x10,
        -mean_overall_x100,
        -score_x100("novelty"),
        -score_x100("soundness"),
        -score_x100("evidence"),
    )
}

/// Evaluate a simulated 3-reviewer CCF-A PC committee report against strict top-venue
/// acceptance criteria and produce deterministic closed-loop routing directives.
///
/// Strict CCF-A Accept bar (zero prompt softening, zero magic round limits):
///   - `decision` in `{"accept", "strong_accept", "weak_accept"}`
///   - Area Chair `overall >= 7` AND reviewer `mean_overall >= 6.5`
///   - `mean_scores.novelty >= 7.0`, `soundness >= 7.0`, `clarity >= 7.0`, `evidence >= 6.5`
///   - Zero `fatal_flaws`
pub fn review_loop_convergence(history: &[Value], latest_report: &Value) -> Value {
    let decision = latest_report
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let overall = latest_report
        .get("overall")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mean_overall = latest_report
        .get("mean_overall")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let scores = latest_report.get("mean_scores").and_then(Value::as_object);
    let score = |k: &str| -> f64 {
        scores
            .and_then(|m| m.get(k))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
    };
    let ac_meta = latest_report
        .get("area_chair")
        .and_then(|v| v.get("meta"))
        .unwrap_or(&Value::Null);
    let fatal_flaws: Vec<String> = ac_meta
        .get("fatal_flaws")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();

    let mut blocking_gaps: Vec<String> = Vec::new();
    if !matches!(
        decision.as_str(),
        "accept" | "strong_accept" | "weak_accept"
    ) {
        blocking_gaps.push(format!(
            "AC consensus decision is {decision:?} (need accept)"
        ));
    }
    if overall < 7.0 {
        blocking_gaps.push(format!("AC overall {overall:.1}/10 < 7.0"));
    }
    if mean_overall < 6.5 {
        blocking_gaps.push(format!("PC reviewer mean {mean_overall:.2}/10 < 6.5"));
    }
    for (axis, bar) in [
        ("novelty", 7.0),
        ("soundness", 7.0),
        ("clarity", 7.0),
        ("evidence", 6.5),
    ] {
        let v = score(axis);
        if v < bar {
            blocking_gaps.push(format!("mean {axis} {v:.2}/10 < {bar:.1}"));
        }
    }
    if !fatal_flaws.is_empty() {
        blocking_gaps.push(format!("{} fatal flaw(s) remain open", fatal_flaws.len()));
    }

    let mut action_buckets: HashMap<&'static str, Vec<Value>> = HashMap::new();
    if let Some(plan) = ac_meta.get("revision_plan").and_then(Value::as_array) {
        for item in plan {
            let sec = item
                .get("section")
                .and_then(Value::as_str)
                .unwrap_or("general");
            let act = item.get("action").and_then(Value::as_str).unwrap_or("");
            if !act.is_empty() {
                let bucket = classify_revision_action(sec, act);
                action_buckets
                    .entry(bucket)
                    .or_default()
                    .push(json!({"section": sec, "action": act, "priority": item.get("priority").cloned().unwrap_or_else(|| json!("high"))}));
            }
        }
    }
    for flaw in &fatal_flaws {
        let bucket = classify_revision_action("fatal", flaw);
        action_buckets
            .entry(bucket)
            .or_default()
            .push(json!({"section": "fatal_flaw", "action": flaw, "priority": "critical"}));
    }

    let current_badness = pc_badness_tuple(latest_report);
    let prior_best_badness = history.iter().map(pc_badness_tuple).min();
    let strictly_improved = prior_best_badness.is_none_or(|best| current_badness < best);

    let accepted = blocking_gaps.is_empty();
    let status = if accepted {
        "ccfa_accept_reached"
    } else if strictly_improved {
        "revise_and_rerun"
    } else {
        "stalled_keep_best"
    };

    json!({
        "status": status,
        "accepted": accepted,
        "strictly_improved": strictly_improved,
        "blocking_gaps": blocking_gaps,
        "fatal_flaws": fatal_flaws,
        "action_buckets": action_buckets,
        "round": history.len() + 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latex_syntax_audit_catches_bare_percent_underscore_and_column_mismatch() {
        let bad =
            "Accuracy jumped 12.5% on raw_task.\n\\begin{tabular}{lcc}\nA & B \\\\\n\\end{tabular}";
        let errs = latex_syntax_audit("experiments", bad, true);
        assert!(
            errs.iter().any(|e| e.contains("unescaped \"%\"")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("unescaped \"_\"")),
            "{errs:?}"
        );
        assert!(
            errs.iter().any(|e| e.contains("declares 3 columns")),
            "{errs:?}"
        );

        let good = r"Accuracy jumped 12.5\% on \texttt{raw_task} with $x_i > 0$.
\begin{tabular}{lp{0.17\linewidth}c}
\toprule
Method & Notes & Acc \\
\midrule
Ours & Stable & 91.2 \\
\bottomrule
\end{tabular}";
        let ok = latex_syntax_audit("experiments", good, true);
        assert!(ok.is_empty(), "unexpected errors: {ok:?}");
    }

    #[test]
    fn promise_table_ablation_audit_checks_required_arms_and_placeholders() {
        let mut secs = serde_json::Map::new();
        secs.insert(
            "experiments".into(),
            json!(r"We compare Base and Ours\_Full on MMLU. See \ref{tab:main}."),
        );
        let res = promise_table_ablation_audit(
            &secs,
            &["Base".into(), "Ours_Full".into(), "No_Regularizer".into()],
        );
        assert_eq!(res["passed"], false);
        assert_eq!(res["missing_arms"], json!(["No_Regularizer"]));
    }

    #[test]
    fn review_loop_convergence_routes_strictly_on_monotonic_badness() {
        let r1 = json!({
            "decision": "borderline_reject",
            "overall": 5,
            "mean_overall": 5.3,
            "mean_scores": {"novelty": 6.0, "soundness": 5.5, "clarity": 6.5, "evidence": 5.0},
            "area_chair": {"meta": {"fatal_flaws": ["Missing ablation of key regularizer"], "revision_plan": [{"section": "experiments", "action": "Add ablation", "priority": "high"}]}}
        });
        let step1 = review_loop_convergence(&[], &r1);
        assert_eq!(step1["status"], "revise_and_rerun");

        let r2 = json!({
            "decision": "accept",
            "overall": 8,
            "mean_overall": 7.7,
            "mean_scores": {"novelty": 8.0, "soundness": 7.8, "clarity": 8.0, "evidence": 7.5},
            "area_chair": {"meta": {"fatal_flaws": [], "revision_plan": []}}
        });
        let step2 = review_loop_convergence(&[r1], &r2);
        assert_eq!(step2["status"], "ccfa_accept_reached");
        assert_eq!(step2["accepted"], true);

        // When round 2 fails to strictly improve over round 1, convergence halts as `stalled_keep_best`.
        let r1_again = json!({
            "decision": "borderline_reject",
            "overall": 5,
            "mean_overall": 5.3,
            "mean_scores": {"novelty": 6.0, "soundness": 5.5, "clarity": 6.5, "evidence": 5.0},
            "area_chair": {"meta": {"fatal_flaws": ["Missing ablation"], "revision_plan": []}}
        });
        let stalled = review_loop_convergence(std::slice::from_ref(&r1_again), &r1_again);
        assert_eq!(stalled["status"], "stalled_keep_best");
        assert_eq!(stalled["strictly_improved"], false);
        assert_eq!(stalled["accepted"], false);
        assert_eq!(stalled["round"], 2);
    }
}
