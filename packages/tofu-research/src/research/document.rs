//! Pure gates for the native document (paper) pipeline: LaTeX syntax,
//! numeric provenance, citation keys, outline/dossier/evidence gates and
//! the lexicographic review-badness measure driving monotonic revision.
//! The resident executor owns model calls and file writes; every stage
//! boundary here is deterministic and unit-tested.

use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

/// Required section ids in order for a research paper draft.
pub const REQUIRED_SECTIONS: [&str; 5] = [
    "abstract",
    "introduction",
    "method",
    "experiments",
    "conclusion",
];

fn is_math_env(env: &str) -> bool {
    matches!(
        env,
        "equation"
            | "equation*"
            | "align"
            | "align*"
            | "gather"
            | "gather*"
            | "multline"
            | "multline*"
            | "flalign"
            | "flalign*"
            | "eqnarray"
            | "eqnarray*"
            | "math"
            | "displaymath"
    )
}

fn is_underscore_safe_command(name: &str) -> bool {
    name.starts_with("cite")
        || matches!(
            name,
            "nocite"
                | "label"
                | "ref"
                | "eqref"
                | "autoref"
                | "cref"
                | "Cref"
                | "pageref"
                | "nameref"
                | "input"
                | "include"
                | "includegraphics"
                | "url"
                | "href"
                | "texttt"
                | "path"
                | "bibliography"
                | "bibliographystyle"
                | "bibitem"
                | "definecolor"
                | "textcolor"
                | "rowcolor"
                | "cellcolor"
                | "color"
                | "usepackage"
                | "documentclass"
        )
}

fn skip_balanced_group(bytes: &[u8], start: usize, open: u8, close: u8) -> Option<usize> {
    if start >= bytes.len() || bytes[start] != open {
        return None;
    }
    let mut depth = 0usize;
    let mut i = start;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(i + 1);
            }
        }
        i += 1;
    }
    None
}

/// Check drafted LaTeX prose for the mechanical classes that silently break
/// compilation: bare `%`/`_` outside comments/commands/math, unbalanced
/// braces, and mismatched `\begin`/`\end` environments. Returns error texts
/// suitable as micro-repair feedback (empty = pass).
pub fn latex_syntax_errors(text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut brace_depth: i64 = 0;
    let mut env_stack: Vec<String> = Vec::new();
    let mut in_inline_math = false;
    let mut in_bracket_math = false;
    let mut math_env_depth: usize = 0;
    let mut at_line_start = true;
    while i < bytes.len() {
        let b = bytes[i];
        let in_math = in_inline_math || in_bracket_math || math_env_depth > 0;
        match b {
            b'\n' => {
                at_line_start = true;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => {
                i += 1;
            }
            b'%' => {
                if at_line_start {
                    // Genuine full-line LaTeX comment: skip to newline.
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
                } else {
                    if (i == 0 || bytes[i - 1] != b'\\') && !in_math {
                        errors.push(
                            "bare % in prose (comments out the rest of the line) - escape as \\%"
                                .to_string(),
                        );
                    }
                    i += 1;
                }
            }
            b'$' => {
                at_line_start = false;
                // Handle $$ display math toggle symmetrically.
                if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
                    in_inline_math = !in_inline_math;
                    i += 2;
                } else {
                    in_inline_math = !in_inline_math;
                    i += 1;
                }
            }
            b'\\' => {
                at_line_start = false;
                if i + 1 < bytes.len() {
                    match bytes[i + 1] {
                        b'[' | b'(' => {
                            in_bracket_math = true;
                            i += 2;
                            continue;
                        }
                        b']' | b')' => {
                            in_bracket_math = false;
                            i += 2;
                            continue;
                        }
                        _ => {}
                    }
                }
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'@') {
                    j += 1;
                }
                let name = &text[start..j];
                if name == "begin" || name == "end" {
                    let mut k = j;
                    while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'{' {
                        let mut e = k + 1;
                        while e < bytes.len() && bytes[e] != b'}' {
                            e += 1;
                        }
                        if e < bytes.len() {
                            let env = &text[k + 1..e];
                            if name == "begin" {
                                if is_math_env(env) {
                                    math_env_depth += 1;
                                }
                                env_stack.push(env.to_string());
                            } else {
                                if is_math_env(env) && math_env_depth > 0 {
                                    math_env_depth -= 1;
                                }
                                if env_stack.pop().as_deref() != Some(env) {
                                    errors.push(format!("\\end{{{env}}} without matching \\begin"));
                                }
                            }
                            i = e + 1;
                            continue;
                        }
                    }
                } else if is_underscore_safe_command(name) {
                    // Skip optional [...] and identifier {...} args so underscores in
                    // \label{fig:foo_bar}, \ref{tab:main_res}, \cite{smith_2025}, \texttt{k_v} pass.
                    let mut k = j;
                    if k < bytes.len() && bytes[k] == b'*' {
                        k += 1;
                    }
                    loop {
                        while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'[' {
                            if let Some(end) = skip_balanced_group(bytes, k, b'[', b']') {
                                k = end;
                                continue;
                            }
                            break;
                        }
                        if k < bytes.len() && bytes[k] == b'{' {
                            if let Some(end) = skip_balanced_group(bytes, k, b'{', b'}') {
                                k = end;
                                // For \href{url}{text}, only the first arg is a raw URL; stop after 1 arg.
                                if matches!(name, "href" | "textcolor" | "colorbox") {
                                    break;
                                }
                                continue;
                            }
                            break;
                        }
                        break;
                    }
                    i = k;
                    continue;
                }
                if j == start {
                    i = (start + 1).min(bytes.len());
                } else {
                    i = j;
                }
            }
            b'{' => {
                at_line_start = false;
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                at_line_start = false;
                brace_depth -= 1;
                if brace_depth < 0 {
                    errors.push("unbalanced closing brace".to_string());
                    brace_depth = 0;
                }
                i += 1;
            }
            b'_' => {
                at_line_start = false;
                if !in_math && (i == 0 || bytes[i - 1] != b'\\') {
                    errors.push("bare _ in prose - escape as \\_ or use math mode".to_string());
                }
                i += 1;
            }
            _ => {
                at_line_start = false;
                i += 1;
            }
        }
    }
    if brace_depth != 0 {
        errors.push("unbalanced braces at end of section".to_string());
    }
    for env in &env_stack {
        errors.push(format!("unclosed environment {env}"));
    }
    if in_inline_math || in_bracket_math {
        errors.push("unclosed math mode ($ without closing $)".to_string());
    }
    errors
}

fn is_non_content_command(name: &str) -> bool {
    name.starts_with("cite")
        || matches!(
            name,
            "nocite"
                | "ref"
                | "eqref"
                | "autoref"
                | "cref"
                | "Cref"
                | "vref"
                | "pageref"
                | "nameref"
                | "label"
                | "includegraphics"
                | "url"
                | "input"
                | "include"
                | "usepackage"
                | "RequirePackage"
                | "documentclass"
                | "bibliography"
                | "bibliographystyle"
                | "bibitem"
                | "setlength"
                | "addtolength"
                | "setcounter"
                | "addtocounter"
                | "vspace"
                | "hspace"
                | "vskip"
                | "hskip"
                | "cline"
                | "cmidrule"
                | "definecolor"
                | "color"
                | "begin"
                | "end"
                | "fontsize"
                | "linespread"
                | "hypersetup"
                | "captionsetup"
                | "rule"
        )
}

fn non_content_leading_args(name: &str) -> usize {
    match name {
        "multicolumn" | "multirow" | "resizebox" => 2,
        "scalebox" | "raisebox" | "rotatebox" | "textcolor" | "colorbox" | "cellcolor"
        | "rowcolor" | "href" | "parbox" | "adjustbox" => 1,
        _ => 0,
    }
}

/// Blank LaTeX layout tokens (comments, dimensions like `0.85\linewidth` or
/// `12pt`, `\label`/`\ref`/`\cite`/`\cmidrule`/`\definecolor` arguments,
/// `\multicolumn{3}{c}` column counts, optional `[...]` layout args) so
/// numeric provenance audits only real scientific numbers in prose and tables.
pub fn latex_content_view(text: &str) -> String {
    // 1. Strip full-line comments (% at line start).
    let mut work = String::with_capacity(text.len());
    for line in text.lines() {
        if line.trim_start().starts_with('%') {
            work.push('\n');
        } else {
            work.push_str(line);
            work.push('\n');
        }
    }

    let mut mask = vec![false; work.len()];
    let mut blank = |start: usize, end: usize| {
        for slot in &mut mask[start.min(work.len())..end.min(work.len())] {
            *slot = true;
        }
    };

    // 2. Blank LaTeX dimensions, arraystretch, linebreak spacing, and cmidrule trim specs.
    static RE_DIM: OnceLock<Regex> = OnceLock::new();
    let re_dim = RE_DIM.get_or_init(|| {
        Regex::new(
            r"-?(?:\d+(?:\.\d*)?|\.\d+)(?:(?:pt|mm|cm|em|ex|bp|sp|pc|dd|mu|in)\b|\s*\\(?:line|text|column|paper)(?:width|height)|\s*\\(?:hsize|vsize|baselineskip|tabcolsep|arraycolsep|fill)\b)",
        )
        .unwrap()
    });
    for m in re_dim.find_iter(&work) {
        blank(m.start(), m.end());
    }

    static RE_ARRAYSTRETCH: OnceLock<Regex> = OnceLock::new();
    let re_arr = RE_ARRAYSTRETCH.get_or_init(|| {
        Regex::new(
            r"\\(?:renewcommand\s*\{?\s*\\arraystretch\s*\}?|def\s*\\arraystretch)\s*\{[^{}]*\}",
        )
        .unwrap()
    });
    for m in re_arr.find_iter(&work) {
        blank(m.start(), m.end());
    }

    static RE_LINEBREAK_OPT: OnceLock<Regex> = OnceLock::new();
    let re_lb = RE_LINEBREAK_OPT.get_or_init(|| Regex::new(r"\\\\\*?\s*\[[^\]]*\]").unwrap());
    for m in re_lb.find_iter(&work) {
        blank(m.start(), m.end());
    }

    // 3. Blank non-content command arguments and optional [...] brackets.
    static RE_CMD: OnceLock<Regex> = OnceLock::new();
    let re_cmd = RE_CMD.get_or_init(|| Regex::new(r"\\([A-Za-z@]+)\*?").unwrap());
    let bytes = work.as_bytes();
    for caps in re_cmd.captures_iter(&work) {
        let full = caps.get(0).unwrap();
        let name = &caps[1];
        let all_args = is_non_content_command(name);
        let leading = non_content_leading_args(name);
        let mut i = full.end();
        let mut braces = 0usize;
        loop {
            while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'(' && name == "cmidrule" {
                if let Some(end) = skip_balanced_group(bytes, i, b'(', b')') {
                    blank(i, end);
                    i = end;
                    continue;
                }
                break;
            }
            if i < bytes.len() && bytes[i] == b'[' {
                if let Some(end) = skip_balanced_group(bytes, i, b'[', b']') {
                    blank(i, end);
                    i = end;
                    continue;
                }
                break;
            }
            if i < bytes.len() && bytes[i] == b'{' && (all_args || braces < leading) {
                if let Some(end) = skip_balanced_group(bytes, i, b'{', b'}') {
                    blank(i, end);
                    i = end;
                    braces += 1;
                    continue;
                }
                break;
            }
            break;
        }
    }

    let mut out = String::with_capacity(work.len());
    for (idx, ch) in work.char_indices() {
        if mask[idx] && ch != '\n' {
            out.push(' ');
        } else {
            out.push(ch);
        }
    }
    out
}

fn numbers_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let starts_number = c.is_ascii_digit()
            || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit());
        if starts_number {
            // Skip digits embedded in names (BF16, GPT-2, model_v3).
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let embedded = prev.is_some_and(|p| p.is_alphanumeric() || p == '_');
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_digit() || chars[i] == '.' || chars[i] == ',')
            {
                i += 1;
            }
            if !embedded {
                let raw: String = chars[start..i].iter().collect();
                let cleaned = raw.trim_end_matches(['.', ',']).replace(',', "");
                if !cleaned.is_empty() && cleaned != "." {
                    out.push(cleaned);
                }
            }
            continue;
        }
        i += 1;
    }
    out
}

fn number_matches(needle: &str, haystack_numbers: &[String]) -> bool {
    // Exact, or rounded-source at the precision written (0.8734 -> 0.873),
    // or fraction<->percent restatement (0.87 <-> 87%).
    let Ok(n) = needle.parse::<f64>() else {
        return false;
    };
    haystack_numbers.iter().any(|candidate| {
        let Ok(c) = candidate.parse::<f64>() else {
            return false;
        };
        if c == n {
            return true;
        }
        let decimals = needle.split('.').nth(1).map_or(0, |frac| frac.len());
        let factor = 10f64.powi(decimals as i32);
        (c * factor).round() / factor == n
            || (c * 100.0 * factor).round() / factor == n
            || (c / 100.0 * factor).round() / factor == n
    })
}

/// Every scientific number written in `text` (after stripping LaTeX layout
/// dimensions, comments, `\label`/`\ref`/`\cite`/`\cmidrule` metadata, and
/// `\multicolumn` counts) must trace to `sources`. Returns unsourced numerals.
pub fn unsourced_numbers(text: &str, sources: &[String]) -> Vec<String> {
    let corpus: Vec<String> = sources.iter().flat_map(|s| numbers_in(s)).collect();
    let content = latex_content_view(text);
    numbers_in(&content)
        .into_iter()
        .filter(|n| !number_matches(n, &corpus))
        .collect()
}

/// Citation keys referenced by \cite{...} (andnatbib \citep/\citet variants).
pub fn cited_keys(text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("\\cite") {
        let after = &rest[pos + 5..];
        let Some(open) = after.find('{') else { break };
        // Only accept when the command name ends right before the brace
        // (allow *, p, t, alp, author, year suffixes).
        let between = &after[..open];
        if !between.chars().all(|c| c.is_ascii_alphabetic() || c == '*') {
            rest = after;
            continue;
        }
        let Some(close) = after[open..].find('}') else {
            break;
        };
        for key in after[open + 1..open + close].split(',') {
            let key = key.trim();
            if !key.is_empty() && !keys.iter().any(|existing: &String| existing == key) {
                keys.push(key.to_string());
            }
        }
        rest = &after[open + close + 1..];
    }
    keys
}

/// BibTeX entry keys defined in a .bib source.
pub fn bib_keys(bib: &str) -> HashSet<String> {
    let mut keys = HashSet::new();
    let mut rest = bib;
    while let Some(pos) = rest.find('@') {
        let after = &rest[pos + 1..];
        let Some(open) = after.find('{') else { break };
        let entry_type = after[..open].trim().to_lowercase();
        if entry_type == "string" || entry_type == "preamble" || entry_type == "comment" {
            rest = &after[open + 1..];
            continue;
        }
        let Some(comma) = after[open..].find(',') else {
            break;
        };
        let key = after[open + 1..open + comma].trim();
        if !key.is_empty() {
            keys.insert(key.to_string());
        }
        rest = &after[open + comma..];
    }
    keys
}

/// Outline gate: required sections present in order, distinct takeaways.
pub fn outline_errors(outline: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(sections) = outline["sections"].as_array() else {
        return vec!["outline.sections must be an array".to_string()];
    };
    let ids: Vec<String> = sections
        .iter()
        .map(|s| s["id"].as_str().unwrap_or("").to_string())
        .collect();
    let mut cursor = 0usize;
    for required in REQUIRED_SECTIONS {
        match ids.iter().skip(cursor).position(|id| id == required) {
            Some(offset) => cursor += offset + 1,
            None => errors.push(format!(
                "required section {required} missing or out of order"
            )),
        }
    }
    let mut takeaways: HashSet<String> = HashSet::new();
    for (index, section) in sections.iter().enumerate() {
        let takeaway = section["takeaway"].as_str().unwrap_or("").trim();
        if takeaway.is_empty() {
            errors.push(format!("section {} has no reader takeaway", ids[index]));
        } else if !takeaways.insert(takeaway.to_lowercase()) {
            errors.push(format!("section {} repeats a takeaway", ids[index]));
        }
    }
    errors
}

/// Dossier gate: every fact carries text and a source reference; numbers in
/// fact text trace to that named source's text (when supplied).
pub fn dossier_errors(
    facts: &Value,
    sources: &std::collections::HashMap<String, String>,
) -> Vec<String> {
    let mut errors = Vec::new();
    let Some(rows) = facts.as_array() else {
        return vec!["dossier.facts must be an array".to_string()];
    };
    if rows.is_empty() {
        errors.push("dossier has no facts".to_string());
    }
    for (index, fact) in rows.iter().enumerate() {
        let text = fact["text"].as_str().unwrap_or("");
        let source = fact["source"].as_str().unwrap_or("");
        if text.trim().is_empty() {
            errors.push(format!("fact {index} has no text"));
        }
        if source.trim().is_empty() {
            errors.push(format!("fact {index} has no source"));
            continue;
        }
        if let Some(source_text) = sources.get(source) {
            for unsourced in unsourced_numbers(text, std::slice::from_ref(source_text)) {
                errors.push(format!(
                    "fact {index} number {unsourced} not in source {source}"
                ));
            }
        }
    }
    errors
}

/// Lexicographic badness for monotonic revision:
/// (failed checklist items, -overall, -rubric_sum, open findings).
/// Lower is better; revision adopts only on strict decrease.
pub fn review_badness(critique: &Value) -> (i64, i64, i64, i64) {
    let failed = critique["checklist"]
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter(|row| row["pass"].as_bool() != Some(true))
                .count() as i64
        })
        .unwrap_or(0);
    let overall = critique["overall"].as_i64().unwrap_or(0);
    let rubric_sum: i64 = critique["rubric"]
        .as_object()
        .map(|scores| scores.values().filter_map(Value::as_i64).sum::<i64>())
        .unwrap_or(0);
    let findings = critique["findings"]
        .as_array()
        .map_or(0, |rows| rows.len() as i64);
    (failed, -overall, -rubric_sum, findings)
}

/// Parse pdflatex `.log`, `.aux`, and BibTeX `.blg` diagnostics:
/// overfull hbox/vbox warnings (>1pt), undefined references & citations,
/// BibTeX errors, and body page count from `\newlabel{tofu-pipeline-body-end}`.
pub fn parse_compile_logs(log_text: &str, aux_text: Option<&str>, blg_text: Option<&str>) -> Value {
    static RE_OVERFULL: OnceLock<Regex> = OnceLock::new();
    static RE_UNDEF_REF: OnceLock<Regex> = OnceLock::new();
    static RE_UNDEF_CITE: OnceLock<Regex> = OnceLock::new();
    static RE_BIB_ERR: OnceLock<Regex> = OnceLock::new();
    static RE_BODY_END: OnceLock<Regex> = OnceLock::new();

    let re_over = RE_OVERFULL.get_or_init(|| {
        Regex::new(r"(?m)^Overfull \\[hv]box \(([\d.]+)pt too \w+\)(.*)$").unwrap()
    });
    let re_ref = RE_UNDEF_REF.get_or_init(|| {
        Regex::new(r"LaTeX Warning: Reference `([^']+)' on page \d+ undefined").unwrap()
    });
    let re_cite = RE_UNDEF_CITE.get_or_init(|| {
        Regex::new(r"(?:LaTeX|Package natbib) Warning: Citation `([^']+)' on page \d+ undefined")
            .unwrap()
    });
    let re_bib = RE_BIB_ERR.get_or_init(|| Regex::new(r"(?m)^(.*)---line \d+ of file").unwrap());
    let re_body = RE_BODY_END.get_or_init(|| {
        Regex::new(r"\\newlabel\{tofu-pipeline-body-end\}\{\{[^}]*\}\{(\d+)\}").unwrap()
    });

    let mut overfull = Vec::new();
    for cap in re_over.captures_iter(log_text) {
        let pts = cap[1].parse::<f64>().unwrap_or(0.0);
        if pts > 1.0 {
            overfull.push(json!({
                "pt": (pts * 100.0).round() / 100.0,
                "context": cap[2].trim(),
            }));
        }
    }

    let mut undef_refs: Vec<String> = re_ref
        .captures_iter(log_text)
        .map(|c| c[1].to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    undef_refs.sort();

    let mut undef_cites: Vec<String> = re_cite
        .captures_iter(log_text)
        .map(|c| c[1].to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    undef_cites.sort();

    let bib_errors: Vec<String> = blg_text
        .map(|blg| {
            re_bib
                .captures_iter(blg)
                .map(|c| c[1].trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let body_pages =
        aux_text.and_then(|aux| re_body.captures(aux).and_then(|c| c[1].parse::<u64>().ok()));

    let clean = overfull.is_empty()
        && undef_refs.is_empty()
        && undef_cites.is_empty()
        && bib_errors.is_empty();

    json!({
        "clean": clean,
        "overfull_count": overfull.len(),
        "overfull_boxes": overfull,
        "undefined_references": undef_refs,
        "undefined_citations": undef_cites,
        "bibtex_errors": bib_errors,
        "body_pages": body_pages,
    })
}

/// Render a publication-grade pure-vector pgfplots chart from `(label, x, y)`
/// series rows, grouping distinct series labels into color/marker-encoded
/// curves with clean CCF-A typography via `research::figures`.
pub fn tikz_chart(series: &[(String, f64, f64)], xlabel: &str, ylabel: &str) -> String {
    use crate::research::figures::{render_line_chart_tex, LineChartSpec, LinePoint, LineSeries};
    let mut grouped: BTreeMap<String, Vec<LinePoint>> = BTreeMap::new();
    let mut order: Vec<String> = Vec::new();
    for (label, x, y) in series {
        let key = if label.trim().is_empty() {
            "Series".to_string()
        } else {
            label.trim().to_string()
        };
        if !grouped.contains_key(&key) {
            order.push(key.clone());
        }
        grouped.entry(key).or_default().push(LinePoint {
            x: *x,
            y: *y,
            err: None,
        });
    }
    let clean_xlabel = xlabel.replace(['{', '}', '\\'], "");
    let clean_ylabel = ylabel.replace(['{', '}', '\\'], "");
    let line_series: Vec<LineSeries> = order
        .into_iter()
        .filter_map(|name| {
            let pts = grouped.remove(&name)?;
            let is_ours = name.to_lowercase().contains("ours");
            Some(LineSeries {
                name,
                points: pts,
                is_ours,
                dashed: false,
            })
        })
        .collect();
    render_line_chart_tex(&LineChartSpec {
        title: None,
        xlabel: clean_xlabel,
        ylabel: clean_ylabel,
        log_x: false,
        reference_line: None,
        series: line_series,
        width_cm: None,
        height_cm: None,
        palette: Some("editorial".to_string()),
    })
}

/// Parse a simple three-column CSV (`label,x,y`) from results text. Rows
/// that do not parse as two finite numbers are skipped.
pub fn parse_xy_csv(text: &str) -> Vec<(String, f64, f64)> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() < 3 {
            continue;
        }
        if let (Ok(x), Ok(y)) = (parts[1].parse::<f64>(), parts[2].parse::<f64>()) {
            if x.is_finite() && y.is_finite() {
                rows.push((parts[0].to_string(), x, y));
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn latex_gate_catches_bare_percent_and_unclosed_env() {
        let pct_errs = latex_syntax_errors("accuracy of 61.5% overall");
        assert!(
            pct_errs
                .iter()
                .any(|e| e.to_lowercase().contains("percent") || e.contains('%')),
            "expected bare percent diagnostic, got: {pct_errs:?}"
        );
        assert!(latex_syntax_errors("accuracy of 61.5\\% overall").is_empty());
        let env_errs = latex_syntax_errors(r"\begin{itemize} x");
        assert!(
            env_errs.iter().any(|e| e.contains("itemize")),
            "expected unclosed itemize diagnostic, got: {env_errs:?}"
        );
        assert!(latex_syntax_errors(r"\begin{itemize} x \end{itemize}").is_empty());
        assert!(latex_syntax_errors("cost $x_1$ fine").is_empty());
    }

    #[test]
    fn provenance_traces_numbers_and_rounded_forms() {
        let sources = vec!["accuracy 0.8734 on the held-out split, 250 samples".to_string()];
        assert!(
            unsourced_numbers("We reach 0.873 accuracy over 250 samples.", &sources).is_empty()
        );
        assert_eq!(
            unsourced_numbers("We reach 0.999 accuracy.", &sources),
            vec!["0.999".to_string()]
        );
    }

    #[test]
    fn cites_and_bib_keys_round_trip() {
        let text = r"Prior work \citep{vaswani2017,devlin2019} and \citet{smith2020}.";
        assert_eq!(
            cited_keys(text),
            vec!["vaswani2017", "devlin2019", "smith2020"]
        );
        let bib = "@inproceedings{vaswani2017, title={Attention}, author={Vaswani, A}, year={2017}}\n@article{devlin2019, title={BERT}, author={Devlin, J}, year={2019}}";
        let keys = bib_keys(bib);
        assert!(keys.contains("vaswani2017") && keys.contains("devlin2019"));
    }

    #[test]
    fn latex_gate_allows_underscores_in_refs_and_math_envs() {
        let good = r"See Figure~\ref{fig:ablation_curve} and Table~\ref{tab:main_results} \citep{smith_2025}.
\begin{equation}
\mathcal{L}_{\text{total}} = \alpha_1 x_1 + \beta_2 x_2.
\end{equation}";
        assert!(
            latex_syntax_errors(good).is_empty(),
            "{:?}",
            latex_syntax_errors(good)
        );
    }

    #[test]
    fn provenance_ignores_latex_layout_dimensions_and_cmidrule() {
        let sources = vec!["accuracy 88.4% and latency 12.3 ms".to_string()];
        let tex = r"\begin{table}[t]\centering
\renewcommand{\arraystretch}{1.15}
\resizebox{0.95\linewidth}{!}{\begin{tabular}{lcc}\toprule
\multicolumn{2}{c}{Model} & Acc \\ \cmidrule(lr){1-2}
Ours & \ref{fig:curve_1} & 88.4\% \\ \bottomrule
\end{tabular}}
\vspace{4pt}
Latency is 12.3 ms.
\end{table}";
        assert!(
            unsourced_numbers(tex, &sources).is_empty(),
            "{:?}",
            unsourced_numbers(tex, &sources)
        );
    }

    #[test]
    fn compile_log_parser_extracts_body_pages_and_warnings() {
        let log = "Overfull \\hbox (14.25pt too wide) in paragraph at lines 10--12\n\
                   Overfull \\hbox (0.5pt too wide) in paragraph at lines 14--15\n\
                   LaTeX Warning: Reference `fig:missing' on page 3 undefined.\n\
                   Package natbib Warning: Citation `ghost2025' on page 4 undefined.\n";
        let aux = "\\newlabel{tofu-pipeline-body-end}{{5}{9}{Conclusion}{section.5}{}}\n";
        let parsed = parse_compile_logs(log, Some(aux), None);
        assert_eq!(parsed["clean"], false);
        assert_eq!(parsed["overfull_count"], 1);
        assert_eq!(parsed["undefined_references"], json!(["fig:missing"]));
        assert_eq!(parsed["undefined_citations"], json!(["ghost2025"]));
        assert_eq!(parsed["body_pages"], 9);
    }

    #[test]
    fn tikz_chart_escapes_labels_and_emits_coordinates() {
        let rows = parse_xy_csv("baseline,1,0.5\nours,2,0.75\njunk,row,here\n");
        assert_eq!(rows.len(), 2);
        let chart = tikz_chart(&rows, "scale {x}", "acc%");
        assert!(chart.contains("(1,0.5)"), "{chart}");
        assert!(chart.contains("(2,0.75)"), "{chart}");
        assert!(
            chart.contains("baseline") && chart.contains("ours"),
            "{chart}"
        );
        assert!(!chart.contains("scale {x}"), "{chart}");
    }

    #[test]
    fn badness_orders_lexicographically() {
        let good =
            json!({"overall":8,"rubric":{"a":8,"b":9},"checklist":[{"pass":true}],"findings":[]});
        let worse_overall =
            json!({"overall":7,"rubric":{"a":8,"b":9},"checklist":[{"pass":true}],"findings":[]});
        let worse_checklist =
            json!({"overall":9,"rubric":{"a":9,"b":9},"checklist":[{"pass":false}],"findings":[]});
        assert!(review_badness(&good) < review_badness(&worse_overall));
        assert!(review_badness(&worse_overall) < review_badness(&worse_checklist));
    }
}
