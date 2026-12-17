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
        .expect("static regex")
    })
}

fn code_cmd_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\\(?:texttt|path|nolinkurl|lstinline|code)\*?\{[^{}]*\}")
            .expect("static regex")
    })
}

fn math_env_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        let alts = MATH_ENV_NAMES.join("|");
        Regex::new(&format!(
            r"(?s)\\begin\{{({alts})\*?\}}.*?\\end\{{(?:{alts})\*?\}}"
        ))
        .expect("static regex")
    })
}

fn display_math_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)\$\$.*?\$\$|\\\[.*?\\\]|\\\(.*?\\\)").expect("static regex"))
}

fn env_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\(begin|end)\{([A-Za-z0-9*]+)\}").expect("static regex"))
}

fn tabular_begin_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\\begin\{(tabular\*?)\}").expect("static regex"))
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
        let Some(ch) = text[i..].chars().next() else {
            break;
        };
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
        let full = m.get_match();
        let Some(env_match) = m.get(1) else {
            search_from += full.end();
            continue;
        };
        let env_name = env_match.as_str();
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
    RE.get_or_init(|| Regex::new(r"\\label\s*\{([^{}]+)\}").expect("static regex"))
}

fn placeholder_cell_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(?:TBD|TODO|XXX|FIXME)\b").expect("static regex"))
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
        for (_, key) in crate::tex_diagnostics::reference_targets(body) {
            all_refs.push((sid.clone(), key.to_string()));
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
/// sources, calibrated against our empirical CCF-A/ACL LaTeX corpus standards (all 12 archetypes).
pub fn pgfplots_figure_quality_audit(figures: &[(String, String)]) -> Value {
    static LEGEND_NAME_RE: OnceLock<Regex> = OnceLock::new();
    static TINY_SCALE_RE: OnceLock<Regex> = OnceLock::new();
    let leg_name_re = LEGEND_NAME_RE.get_or_init(|| {
        Regex::new(r"legend\s+to\s+name\s*=\s*([A-Za-z0-9_:-]+)").expect("static regex")
    });
    let tiny_scale_re = TINY_SCALE_RE.get_or_init(|| {
        Regex::new(r"(?:scale\s*=|\\scalebox\{)\s*0\.[0-5]\d*").expect("static regex")
    });

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut legend_name_owners: HashMap<String, Vec<String>> = HashMap::new();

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
                "figure {name:?}: uses \\tiny font which hurts readability in two-column CCF-A/ACL PDFs"
            ));
        }
        if tiny_scale_re.is_match(tex) {
            warnings.push(format!(
                "figure {name:?}: aggressive scale<=0.59 shrinks embedded typography below publication legibility"
            ));
        }
        if tex.contains("\\resizebox{\\linewidth}{!}") {
            warnings.push(format!(
                "figure {name:?}: uses \\resizebox{{\\linewidth}}{{!}} which scales up small figures; prefer shrink-only \\begin{{adjustbox}}{{max width=\\linewidth}}"
            ));
        }
        for cap in leg_name_re.captures_iter(tex) {
            let leg_id = cap[1].to_string();
            let owners = legend_name_owners.entry(leg_id).or_default();
            if !owners.contains(name) {
                owners.push(name.clone());
            }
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
            if tex.contains("legend pos=") && !tex.contains("legend pos=outer") {
                warnings.push(format!(
                    "figure {name:?}: inside-plot `legend pos=` risks occluding curves or markers; prefer a borderless top legend outside the data area"
                ));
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
                    "figure {name:?}: boxed 4-spine axis; CCF-A/ACL top papers prefer clean open spines (axis x line*=bottom, axis y line*=left)"
                ));
            }
            if !tex.contains("definecolor") && !tex.contains("tofu") && !tex.contains("oiBlue") {
                warnings.push(format!(
                    "figure {name:?}: relies on default primary pgfplots colors instead of a curated publication palette"
                ));
            }
        }
    }

    for (leg_id, owners) in legend_name_owners {
        if owners.len() > 1 {
            errors.push(format!(
                "duplicate legend to name={leg_id:?} shared across figures {owners:?} causes pgfplots legend clobbering"
            ));
        }
    }

    json!({
        "passed": errors.is_empty(),
        "errors": errors,
        "warnings": warnings,
        "checked_figures": figures.len(),
    })
}

/// Deterministic ACL/CCF-A publication quality audit over LaTeX tables.
/// Checks: zero vertical rules (`|`), `booktabs` (`\toprule`/`\bottomrule`, no `\hline`),
/// shrink-only `adjustbox` on wide tables (`>= 5` columns), `\label`, and caption terminal punctuation.
pub fn booktabs_table_quality_audit(tables: &[(String, String)]) -> Value {
    booktabs_table_quality_audit_in_project(tables, [])
}

/// Table names here are relative to the project's tables directory.
pub fn booktabs_table_quality_audit_in_project<'a>(
    tables: &[(String, String)],
    sources: impl IntoIterator<Item = &'a str>,
) -> Value {
    let labelled_inputs = crate::tex_diagnostics::labelled_table_inputs(sources);
    static TABULAR_SPEC_RE: OnceLock<Regex> = OnceLock::new();
    static CAPTION_RE: OnceLock<Regex> = OnceLock::new();
    let tab_re = TABULAR_SPEC_RE.get_or_init(|| {
        Regex::new(r"\\begin\{tabular\*?\}(?:\{[^}]*\})?\{([^}]*)\}").expect("static regex")
    });
    let cap_re =
        CAPTION_RE.get_or_init(|| Regex::new(r"\\caption\{([^{}]*)\}").expect("static regex"));

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    for (name, tex) in tables {
        if !tex.contains("\\begin{tabular") {
            continue;
        }
        let mut max_cols = 0usize;
        for cap in tab_re.captures_iter(tex) {
            let spec = &cap[1];
            if spec.contains('|') {
                errors.push(format!(
                    "table {name:?}: tabular spec {spec:?} contains vertical rules (|); ACL/CCF-A publication tables require booktabs horizontal rules only"
                ));
            }
            let cols = spec
                .chars()
                .filter(|c| matches!(c, 'l' | 'c' | 'r' | 'p' | 'm' | 'b' | 'X' | 'S'))
                .count();
            max_cols = max_cols.max(cols);
        }
        if tex.contains("\\hline") || !tex.contains("\\toprule") || !tex.contains("\\bottomrule") {
            errors.push(format!(
                "table {name:?}: missing booktabs rules (\\toprule/\\bottomrule) or uses raw \\hline"
            ));
        }
        if max_cols >= 5
            && !tex.contains("adjustbox")
            && !tex.contains("\\resizebox")
            && !tex.contains("tabularx")
        {
            warnings.push(format!(
                "table {name:?}: {max_cols}-column tabular lacks shrink-only adjustbox{{max width=\\linewidth}} overflow protection"
            ));
        }
        if tex.contains("\\resizebox{\\linewidth}{!}") {
            warnings.push(format!(
                "table {name:?}: uses \\resizebox{{\\linewidth}}{{!}} which scales up narrow tables; prefer \\begin{{adjustbox}}{{max width=\\linewidth}}"
            ));
        }
        if !labelled_inputs.contains(name) && !crate::tex_diagnostics::has_tex_label(tex) {
            warnings.push(format!("table {name:?}: missing \\label{{tab:...}}"));
        }
        if let Some(cap) = cap_re.captures(tex) {
            let ctxt = cap[1].trim();
            if !ctxt.is_empty() && !ctxt.ends_with(['.', '?', '!']) {
                warnings.push(format!(
                    "table {name:?}: caption should end with terminal punctuation"
                ));
            }
        }
    }

    for finding in crate::tex_diagnostics::layout_quality_rows(tables) {
        let code = finding.get("code").and_then(Value::as_str).unwrap_or("");
        if matches!(code, "skinny_table_layout" | "consecutive_skinny_tables") {
            if let Some(msg) = finding.get("message").and_then(Value::as_str) {
                let file = finding.get("file").and_then(Value::as_str).unwrap_or("");
                if file.is_empty() {
                    errors.push(format!("[{code}] {msg}"));
                } else {
                    errors.push(format!("table {file:?}: [{code}] {msg}"));
                }
            }
        }
    }

    json!({
        "passed": errors.is_empty(),
        "errors": errors,
        "warnings": warnings,
        "checked_tables": tables.len(),
    })
}

// ── 3b. Quantitative PDF Visual Geometry Auditor (`pdftotext -bbox-layout`) ─

/// Word bounding box parsed from `pdftotext -bbox-layout` XML (in PDF points, 72 pt = 1 in).
#[derive(Debug, Clone)]
pub struct PdfWordBox {
    pub text: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    pub line_id: usize,
}

impl PdfWordBox {
    pub fn width(&self) -> f64 {
        (self.x_max - self.x_min).max(0.0)
    }

    pub fn height(&self) -> f64 {
        (self.y_max - self.y_min).max(0.0)
    }
}

/// Parsed page geometry from `pdftotext -bbox-layout`.
#[derive(Debug, Clone)]
pub struct PdfPageBoxes {
    pub page: usize,
    pub width_pt: f64,
    pub height_pt: f64,
    pub words: Vec<PdfWordBox>,
}

/// Audit target geometry mode (exact TeX/venue physical dimensions; zero magic knobs).
#[derive(Debug, Clone, Copy)]
pub enum PdfVisualMode {
    /// Standalone cropped vector figure PDF that will be inserted via `adjustbox{max width=\linewidth}`.
    StandaloneFigure { target_width_cm: f64 },
    /// Full compiled manuscript PDF with known venue page margins and column layout.
    ManuscriptPage {
        two_column: bool,
        margin_left_pt: f64,
        margin_right_pt: f64,
        is_acl_review: bool,
    },
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

/// Parse Poppler's `pdftotext -bbox-layout` XHTML/XML output into per-page word boxes.
pub fn parse_pdftotext_bbox_xml(xml: &str) -> Vec<PdfPageBoxes> {
    static PAGE_RE: OnceLock<Regex> = OnceLock::new();
    static WORD_RE: OnceLock<Regex> = OnceLock::new();
    let page_re = PAGE_RE.get_or_init(|| {
        Regex::new(r#"<page\s+width="([0-9.]+)"\s+height="([0-9.]+)">"#).expect("static regex")
    });
    let word_re = WORD_RE.get_or_init(|| {
        Regex::new(r#"<word\s+xMin="([0-9.eE+-]+)"\s+yMin="([0-9.eE+-]+)"\s+xMax="([0-9.eE+-]+)"\s+yMax="([0-9.eE+-]+)">([^<]*)</word>"#).expect("static regex")
    });

    let mut pages = Vec::new();
    let mut current: Option<PdfPageBoxes> = None;
    let mut line_id = 0usize;

    for raw_line in xml.lines() {
        let line = raw_line.trim();
        if let Some(cap) = page_re.captures(line) {
            if let Some(prev) = current.take() {
                pages.push(prev);
            }
            let width_pt = cap[1].parse::<f64>().unwrap_or(0.0);
            let height_pt = cap[2].parse::<f64>().unwrap_or(0.0);
            current = Some(PdfPageBoxes {
                page: pages.len() + 1,
                width_pt,
                height_pt,
                words: Vec::new(),
            });
            continue;
        }
        if line.contains("<line ") || line == "<line>" {
            line_id += 1;
        }
        if line.contains("</page>") {
            if let Some(prev) = current.take() {
                pages.push(prev);
            }
            continue;
        }
        if let Some(page) = current.as_mut() {
            for cap in word_re.captures_iter(line) {
                let text = xml_unescape(cap[5].trim());
                if text.is_empty() {
                    continue;
                }
                let x_min = cap[1].parse::<f64>().unwrap_or(0.0);
                let y_min = cap[2].parse::<f64>().unwrap_or(0.0);
                let x_max = cap[3].parse::<f64>().unwrap_or(0.0);
                let y_max = cap[4].parse::<f64>().unwrap_or(0.0);
                page.words.push(PdfWordBox {
                    text,
                    x_min,
                    y_min,
                    x_max,
                    y_max,
                    line_id,
                });
            }
        }
    }
    if let Some(prev) = current.take() {
        pages.push(prev);
    }
    pages
}

fn looks_like_math_script(small: &PdfWordBox, big: &PdfWordBox) -> bool {
    let small_chars = small.text.chars().count();
    if small_chars > 3 {
        return false;
    }
    let h_ratio = small.height() / big.height().max(1e-6);
    if h_ratio > 0.78 {
        return false;
    }
    // Superscript sits near the top edge of `big`; subscript sits near the bottom edge.
    let small_cy = 0.5 * (small.y_min + small.y_max);
    let big_span = big.height().max(1e-6);
    let rel_y = (small_cy - big.y_min) / big_span;
    rel_y < 0.35 || rel_y > 0.65
}

/// Deterministic quantitative visual geometry audit over Poppler `pdftotext -bbox-layout` XML.
/// Detects exact colliding word bounding boxes, sub-`\tiny` rendered typography (`< 4.5pt`
/// effective height after `adjustbox` scaling), margin intrusions, severe figure downscaling,
/// and sparse/unbalanced pages.
pub fn audit_pdf_visual_geometry(xml: &str, mode: PdfVisualMode) -> Value {
    const PT_PER_CM: f64 = 28.3465;
    // TeX 10pt/11pt `\tiny` is 5pt/6pt; anything below 4.5pt is strictly sub-`\tiny` and illegible.
    const MIN_LEGIBLE_FONT_PT: f64 = 4.5;

    let pages = parse_pdftotext_bbox_xml(xml);
    let mut text_overlaps: Vec<Value> = Vec::new();
    let mut tiny_font_words: Vec<Value> = Vec::new();
    let mut margin_overflows: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut page_metrics: Vec<Value> = Vec::new();

    let total_pages = pages.len();
    for pg in &pages {
        let effective_scale = match mode {
            PdfVisualMode::StandaloneFigure { target_width_cm } => {
                let w_cm = pg.width_pt / PT_PER_CM;
                if w_cm > 0.1 {
                    (target_width_cm / w_cm).min(1.0)
                } else {
                    1.0
                }
            }
            PdfVisualMode::ManuscriptPage { .. } => 1.0,
        };

        if let PdfVisualMode::StandaloneFigure { target_width_cm } = mode {
            let w_cm = pg.width_pt / PT_PER_CM;
            let h_cm = pg.height_pt / PT_PER_CM;
            if effective_scale < 0.65 {
                warnings.push(format!(
                    "figure natural width {w_cm:.2}cm exceeds target {target_width_cm:.2}cm (adjustbox shrink factor {effective_scale:.2}x risks mismatched tiny typography)"
                ));
            }
            if h_cm > 0.1 && w_cm / h_cm > 5.0 {
                warnings.push(format!(
                    "figure aspect ratio {w_cm:.2}cm x {h_cm:.2}cm is unusually flat ({:.1}:1)",
                    w_cm / h_cm
                ));
            }
        }

        // 1. Pairwise word bounding-box overlap detection.
        let n = pg.words.len();
        let mut page_overlaps = 0usize;
        for i in 0..n {
            let a = &pg.words[i];
            if a.width() < 0.5 || a.height() < 0.5 {
                continue;
            }
            for b in pg.words.iter().skip(i + 1) {
                if b.width() < 0.5 || b.height() < 0.5 {
                    continue;
                }
                let ix = (a.x_max.min(b.x_max) - a.x_min.max(b.x_min)).max(0.0);
                if ix <= 1.2 {
                    continue;
                }
                let iy = (a.y_max.min(b.y_max) - a.y_min.max(b.y_min)).max(0.0);
                if iy <= 1.2 {
                    continue;
                }
                // Filter genuine inline math sub/superscripts and adjacent kerning on the same line.
                if a.line_id == b.line_id {
                    let min_w = a.width().min(b.width());
                    let min_h = a.height().min(b.height());
                    if ix < 0.40 * min_w || iy < 0.40 * min_h {
                        continue;
                    }
                }
                if looks_like_math_script(a, b) || looks_like_math_script(b, a) {
                    continue;
                }
                let area_min = (a.width() * a.height())
                    .min(b.width() * b.height())
                    .max(1e-6);
                let ratio = (ix * iy) / area_min;
                if ratio >= 0.12 {
                    page_overlaps += 1;
                    if text_overlaps.len() < 24 {
                        text_overlaps.push(json!({
                            "page": pg.page,
                            "word_a": a.text,
                            "word_b": b.text,
                            "overlap_ratio": (ratio * 100.0).round() / 100.0,
                        }));
                    }
                }
            }
        }

        // 2. Rendered font-size floor + margin intrusion + vertical fill / column balance.
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut left_words = 0usize;
        let mut right_words = 0usize;

        for w in &pg.words {
            min_y = min_y.min(w.y_min);
            max_y = max_y.max(w.y_max);
            let eff_h = w.height() * effective_scale;
            if w.text.chars().count() >= 3
                && w.text.chars().any(|c| c.is_ascii_alphabetic())
                && eff_h > 0.2
                && eff_h < MIN_LEGIBLE_FONT_PT
                && tiny_font_words.len() < 16
            {
                tiny_font_words.push(json!({
                    "page": pg.page,
                    "word": w.text,
                    "effective_height_pt": (eff_h * 100.0).round() / 100.0,
                }));
            }

            if let PdfVisualMode::ManuscriptPage {
                two_column,
                margin_left_pt,
                margin_right_pt,
                is_acl_review,
            } = mode
            {
                let in_header_footer = pg.height_pt > 100.0
                    && (w.y_max < pg.height_pt * 0.06 || w.y_min > pg.height_pt * 0.94);
                if !in_header_footer {
                    if two_column {
                        let mid = pg.width_pt * 0.5;
                        let cx = 0.5 * (w.x_min + w.x_max);
                        if cx < mid {
                            left_words += 1;
                        } else {
                            right_words += 1;
                        }
                    }
                    // ACL's two-column review class numbers the outer edge
                    // of each column. Numbers crossing the text boundary
                    // still count as overflow.
                    let is_review_lineno = is_acl_review
                        && (w.x_max <= margin_left_pt + 2.0
                            || (two_column && w.x_min >= pg.width_pt - margin_right_pt - 2.0))
                        && w.text.chars().all(|c| c.is_ascii_digit());
                    if !is_review_lineno {
                        if w.x_max > pg.width_pt - margin_right_pt + 4.0 {
                            if margin_overflows.len() < 16 {
                                margin_overflows.push(json!({
                                    "page": pg.page,
                                    "side": "right",
                                    "word": w.text,
                                    "overflow_pt": ((w.x_max - (pg.width_pt - margin_right_pt)) * 10.0).round() / 10.0,
                                }));
                            }
                        } else if w.x_min < margin_left_pt - 4.0 && margin_overflows.len() < 16 {
                            margin_overflows.push(json!({
                                "page": pg.page,
                                "side": "left",
                                "word": w.text,
                                "overflow_pt": ((margin_left_pt - w.x_min) * 10.0).round() / 10.0,
                            }));
                        }
                    }
                }
            }
        }

        let vertical_fill = if pg.height_pt > 1.0 && min_y.is_finite() && max_y >= min_y {
            ((max_y - min_y) / pg.height_pt).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let PdfVisualMode::ManuscriptPage { two_column, .. } = mode {
            if pg.page < total_pages && pg.words.len() < 20 && vertical_fill < 0.35 {
                warnings.push(format!(
                    "page {} appears sparsely populated ({} words, {:.0}% height) — check for orphan float pages",
                    pg.page,
                    pg.words.len(),
                    vertical_fill * 100.0
                ));
            }
            page_metrics.push(json!({
                "page": pg.page,
                "width_pt": (pg.width_pt * 10.0).round() / 10.0,
                "height_pt": (pg.height_pt * 10.0).round() / 10.0,
                "word_count": pg.words.len(),
                "vertical_fill": (vertical_fill * 1000.0).round() / 1000.0,
                "overlaps": page_overlaps,
                "two_column": two_column,
                "left_col_words": left_words,
                "right_col_words": right_words,
            }));
        } else {
            page_metrics.push(json!({
                "page": pg.page,
                "width_cm": ((pg.width_pt / PT_PER_CM) * 100.0).round() / 100.0,
                "height_cm": ((pg.height_pt / PT_PER_CM) * 100.0).round() / 100.0,
                "effective_scale": (effective_scale * 1000.0).round() / 1000.0,
                "word_count": pg.words.len(),
                "overlaps": page_overlaps,
            }));
        }
    }

    let mut layout_findings: Vec<Value> = Vec::new();
    let mut layout_error_count = 0usize;
    if matches!(mode, PdfVisualMode::ManuscriptPage { .. }) {
        let mut lonely_pages: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for finding in crate::tex_diagnostics::audit_pdf_layout_from_bbox_xml(xml) {
            let code = finding.get("code").and_then(Value::as_str).unwrap_or("");
            let sev = finding
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("warning");
            if sev == "error" {
                layout_error_count += 1;
            }
            if code == "lonely_float_page" {
                if let Some(pg) = finding.get("line").and_then(Value::as_i64) {
                    lonely_pages.insert(pg);
                }
            }
            if let Some(msg) = finding.get("message").and_then(Value::as_str) {
                warnings.push(format!("[{code}] {msg}"));
            }
            layout_findings.push(finding);
        }
        if !lonely_pages.is_empty() {
            warnings.retain(|w| {
                !w.contains("appears sparsely populated")
                    || !lonely_pages
                        .iter()
                        .any(|pg| w.starts_with(&format!("page {pg} ")))
            });
        }
    }

    let mut blocking_errors: Vec<String> = Vec::with_capacity(
        text_overlaps.len() + margin_overflows.len() + tiny_font_words.len() + layout_error_count,
    );
    for ov in &text_overlaps {
        let page = ov.get("page").and_then(Value::as_u64).unwrap_or(0);
        let word_a = ov.get("word_a").and_then(Value::as_str).unwrap_or("");
        let word_b = ov.get("word_b").and_then(Value::as_str).unwrap_or("");
        let ratio = ov
            .get("overlap_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        blocking_errors.push(format!(
            "[text_overlap] page {page}: overlapping words {word_a:?} and {word_b:?} (overlap_ratio={ratio:.2})"
        ));
    }
    for mo in &margin_overflows {
        let page = mo.get("page").and_then(Value::as_u64).unwrap_or(0);
        let side = mo.get("side").and_then(Value::as_str).unwrap_or("margin");
        let word = mo.get("word").and_then(Value::as_str).unwrap_or("");
        let overflow_pt = mo.get("overflow_pt").and_then(Value::as_f64).unwrap_or(0.0);
        blocking_errors.push(format!(
            "[margin_overflow] page {page}: word {word:?} overflows {side} margin by {overflow_pt:.1}pt"
        ));
    }
    for tw in &tiny_font_words {
        let page = tw.get("page").and_then(Value::as_u64).unwrap_or(0);
        let word = tw.get("word").and_then(Value::as_str).unwrap_or("");
        let eff_pt = tw
            .get("effective_height_pt")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        blocking_errors.push(format!(
            "[tiny_font] page {page}: word {word:?} rendered at {eff_pt:.2}pt (below {MIN_LEGIBLE_FONT_PT:.1}pt floor)"
        ));
    }
    for finding in &layout_findings {
        if finding.get("severity").and_then(Value::as_str) == Some("error") {
            let code = finding
                .get("code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("layout");
            let msg = finding.get("message").and_then(Value::as_str).unwrap_or("");
            if msg.is_empty() {
                blocking_errors.push(format!("[{code}] blocking layout error"));
            } else {
                blocking_errors.push(format!("[{code}] {msg}"));
            }
        }
    }

    let total_text_overlaps = text_overlaps.len();
    let passed = blocking_errors.is_empty();

    json!({
        "passed": passed,
        "pages_checked": total_pages,
        "total_text_overlaps": total_text_overlaps,
        "text_overlaps": text_overlaps,
        "tiny_font_words": tiny_font_words,
        "margin_overflows": margin_overflows,
        "layout_findings": layout_findings,
        "blocking_errors": blocking_errors,
        "warnings": warnings,
        "pages": page_metrics,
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
    fn grouped_cross_references_report_only_the_missing_member() {
        let mut sections = serde_json::Map::new();
        sections.insert(
            "tables".into(),
            json!(r"\label{tab:a}\label{tab:b}\label{sec:a,b}"),
        );
        sections.insert("main".into(), json!(r"\cref{tab:a, tab:b} \ref{sec:a,b}"));

        assert_eq!(
            promise_table_ablation_audit(&sections, &[])["warnings"],
            json!([])
        );
        sections.insert("main".into(), json!(r"\Cref* {tab:b, tab:lost, tab:a}"));
        let warnings = promise_table_ablation_audit(&sections, &[])["warnings"].clone();
        let message = warnings[0].as_str().unwrap();
        assert!(message.contains("tab:lost") && !message.contains("tab:b"));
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

    #[test]
    fn acl_review_numbers_belong_in_both_outer_margins() {
        let xml = r#"<doc><page width="600" height="810">
        <line><word xMin="10" yMin="80" xMax="26" yMax="90">001</word></line>
        <line><word xMin="575" yMin="100" xMax="590" yMax="110">045</word></line>
        <line><word xMin="525" yMin="120" xMax="570" yMax="130">1000</word></line>
        </page></doc>"#;
        for (is_acl_review, expected) in [(true, 1), (false, 3)] {
            let report = audit_pdf_visual_geometry(
                xml,
                PdfVisualMode::ManuscriptPage {
                    two_column: true,
                    margin_left_pt: 65.,
                    margin_right_pt: 65.,
                    is_acl_review,
                },
            );
            assert_eq!(
                report["margin_overflows"].as_array().unwrap().len(),
                expected,
                "{report}"
            );
        }
    }

    #[test]
    fn pdf_visual_geometry_audit_detects_text_overlaps_tiny_fonts_and_margin_overflow() {
        // Synthetic pdftotext -bbox-layout XML containing two colliding words ("75" and "QA")
        // plus a tiny over-shrunk word (height 3.8pt) and a right-margin overflow word!
        let xml = r#"<!DOCTYPE html><html><body><doc>
  <page width="595.28" height="841.89">
    <flow>
      <block xMin="100.0" yMin="100.0" xMax="140.0" yMax="110.0">
        <line xMin="100.0" yMin="100.0" xMax="140.0" yMax="110.0">
          <word xMin="100.0" yMin="100.0" xMax="125.0" yMax="110.0">SpecFold</word>
        </line>
      </block>
      <block xMin="110.0" yMin="102.0" xMax="135.0" yMax="112.0">
        <line xMin="110.0" yMin="102.0" xMax="135.0" yMax="112.0">
          <word xMin="110.0" yMin="102.0" xMax="135.0" yMax="112.0">64K</word>
        </line>
      </block>
      <block xMin="120.0" yMin="200.0" xMax="150.0" yMax="203.8">
        <line xMin="120.0" yMin="200.0" xMax="150.0" yMax="203.8">
          <word xMin="120.0" yMin="200.0" xMax="150.0" yMax="203.8">tinyLabel</word>
        </line>
      </block>
      <block xMin="540.0" yMin="300.0" xMax="585.0" yMax="310.0">
        <line xMin="540.0" yMin="300.0" xMax="585.0" yMax="310.0">
          <word xMin="540.0" yMin="300.0" xMax="585.0" yMax="310.0">OverflowCell</word>
        </line>
      </block>
    </flow>
  </page>
</doc></body></html>"#;
        let report = audit_pdf_visual_geometry(
            xml,
            PdfVisualMode::ManuscriptPage {
                two_column: true,
                margin_left_pt: 65.0,
                margin_right_pt: 65.0,
                is_acl_review: false,
            },
        );
        assert_eq!(report["passed"], false, "{report}");
        assert!(
            report["total_text_overlaps"].as_u64().unwrap_or(0) >= 1,
            "must detect colliding SpecFold/64K boxes: {report}"
        );
        assert!(
            report["margin_overflows"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "must detect OverflowCell in right margin: {report}"
        );
        assert!(
            report["tiny_font_words"]
                .as_array()
                .is_some_and(|a| !a.is_empty()),
            "must detect tiny 3.8pt rendered word: {report}"
        );
        let blocking: Vec<&str> = report["blocking_errors"]
            .as_array()
            .expect("blocking_errors array")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            blocking.iter().any(|e| e.starts_with("[text_overlap]")),
            "expected [text_overlap] in blocking_errors: {blocking:?}"
        );
        assert!(
            blocking.iter().any(|e| e.starts_with("[margin_overflow]")),
            "expected [margin_overflow] in blocking_errors: {blocking:?}"
        );
        assert!(
            blocking.iter().any(|e| e.starts_with("[tiny_font]")),
            "expected [tiny_font] in blocking_errors: {blocking:?}"
        );
    }

    #[test]
    fn audit_pdf_visual_geometry_blocking_errors_match_passed_predicate() {
        let mode = PdfVisualMode::ManuscriptPage {
            two_column: false,
            margin_left_pt: 50.0,
            margin_right_pt: 50.0,
            is_acl_review: false,
        };

        // Clean single page passes with empty blocking_errors.
        let clean = r#"<doc><page width="612" height="792">
          <line><word xMin="60" yMin="100" xMax="120" yMax="110">Clean</word></line>
        </page></doc>"#;
        let clean_report = audit_pdf_visual_geometry(clean, mode);
        assert_eq!(clean_report["passed"], true, "{clean_report}");
        assert_eq!(clean_report["blocking_errors"], json!([]));

        // Single-cause text overlap.
        let overlap = r#"<doc><page width="612" height="792">
          <line><word xMin="100" yMin="100" xMax="140" yMax="110">Alpha</word></line>
          <line><word xMin="110" yMin="102" xMax="150" yMax="112">Beta</word></line>
        </page></doc>"#;
        let overlap_report = audit_pdf_visual_geometry(overlap, mode);
        assert_eq!(overlap_report["passed"], false);
        assert_eq!(
            overlap_report["blocking_errors"].as_array().unwrap().len(),
            1
        );
        assert!(overlap_report["blocking_errors"][0]
            .as_str()
            .unwrap()
            .starts_with("[text_overlap]"));

        // Single-cause margin overflow.
        let margin = r#"<doc><page width="612" height="792">
          <line><word xMin="540" yMin="100" xMax="590" yMax="110">WideToken</word></line>
        </page></doc>"#;
        let margin_report = audit_pdf_visual_geometry(margin, mode);
        assert_eq!(margin_report["passed"], false);
        assert_eq!(
            margin_report["blocking_errors"].as_array().unwrap().len(),
            1
        );
        assert!(margin_report["blocking_errors"][0]
            .as_str()
            .unwrap()
            .starts_with("[margin_overflow]"));

        // Single-cause tiny font.
        let tiny = r#"<doc><page width="612" height="792">
          <line><word xMin="100" yMin="100" xMax="140" yMax="103.5">MicroText</word></line>
        </page></doc>"#;
        let tiny_report = audit_pdf_visual_geometry(tiny, mode);
        assert_eq!(tiny_report["passed"], false);
        assert_eq!(tiny_report["blocking_errors"].as_array().unwrap().len(), 1);
        assert!(tiny_report["blocking_errors"][0]
            .as_str()
            .unwrap()
            .starts_with("[tiny_font]"));

        // Layout finding with severity == "error" (deferred_body_figures) with zero overlaps/margins/tiny words.
        let mut deferred_xml = String::from("<doc>\n<page width=\"612\" height=\"792\">\n");
        for i in 0..45 {
            let y = 70.0 + (i as f64) * 14.0;
            deferred_xml.push_str(&format!(
                "<line>\n<word xMin=\"60\" yMin=\"{y}\" xMax=\"120\" yMax=\"{y2}\">Normal</word>\n</line>\n",
                y2 = y + 9.0
            ));
        }
        deferred_xml.push_str(
            "<line>\n<word xMin=\"60\" yMin=\"710\" xMax=\"130\" yMax=\"720\">References</word>\n</line>\n</page>\n",
        );
        deferred_xml.push_str("<page width=\"612\" height=\"792\">\n");
        deferred_xml.push_str(
            "<line>\n<word xMin=\"60\" yMin=\"700\" xMax=\"95\" yMax=\"710\">Figure</word>\n<word xMin=\"100\" yMin=\"700\" xMax=\"110\" yMax=\"710\">1.</word>\n<word xMin=\"115\" yMin=\"700\" xMax=\"300\" yMax=\"710\">Deferred</word>\n</line>\n</page>\n</doc>",
        );
        let deferred_report = audit_pdf_visual_geometry(&deferred_xml, mode);
        assert_eq!(deferred_report["passed"], false, "{deferred_report}");
        assert_eq!(deferred_report["total_text_overlaps"], 0);
        assert_eq!(deferred_report["margin_overflows"], json!([]));
        assert_eq!(deferred_report["tiny_font_words"], json!([]));
        let deferred_blocking: Vec<&str> = deferred_report["blocking_errors"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .collect();
        assert!(
            deferred_blocking
                .iter()
                .any(|e| e.starts_with("[deferred_body_figures]")),
            "expected [deferred_body_figures] in blocking_errors: {deferred_blocking:?}"
        );
    }

    #[test]
    fn review_source_matches_labels_to_the_enclosing_table_only() {
        let tab = r"\begin{tabular}{lr}\toprule A&B\\\bottomrule\end{tabular}";
        let tables =
            ["one.tex", "two.tex", "three.tex", "four.tex"].map(|s| (s.to_owned(), tab.to_owned()));
        let main = r"\begin{table*}\input{./tables/one}\caption{A.}\label{tab:a}\end{table*}
            \begin{table}\input{tables/two.tex}% \label{tab:invisible}
            \end{table}
            \begin{figure}\input{tables/three}\label{fig:f}\end{figure}
            \begin{table}\input{tables/four.tex}\label{tab:b}\end{table}
            \begin{table}\input{tables/four}\end{table}";
        let audit = booktabs_table_quality_audit_in_project(&tables, [main]);
        let findings = audit["warnings"].to_string();
        assert!(!findings.contains("one.tex"), "{findings}");
        for name in ["two.tex", "three.tex", "four.tex"] {
            assert!(findings.contains(name), "{findings}");
        }
    }

    #[test]
    fn booktabs_table_and_figure_audits_flag_vertical_rules_inside_legends_and_dup_legend_names() {
        let bad_tab = r"\begin{table}[t]
\begin{tabular}{|l|c|c|c|c|c|}
\hline
A & B & C & D & E & F \\
\hline
\end{tabular}
\caption{Missing period}
\end{table}";
        let tab_audit = booktabs_table_quality_audit(&[("tab_bad.tex".into(), bad_tab.into())]);
        assert_eq!(tab_audit["passed"], false, "{tab_audit}");
        let tab_all = format!("{tab_audit}");
        assert!(
            tab_all.contains("vertical")
                && tab_all.contains("booktabs")
                && tab_all.contains("adjustbox"),
            "{tab_audit}"
        );

        let fig_a = "\\begin{tikzpicture}\n\\begin{axis}[xlabel={X}, ylabel={Y}, axis x line*=bottom, legend pos=north east, legend to name=sharedLeg]\n\\addplot[tofuPrimary] coordinates {(0,1)};\n\\end{axis}\n\\end{tikzpicture}";
        let fig_b = "\\begin{tikzpicture}\n\\begin{axis}[xlabel={X}, ylabel={Y}, axis x line*=bottom, legend to name=sharedLeg]\n\\addplot[tofuPrimary] coordinates {(0,1)};\n\\end{axis}\n\\end{tikzpicture}";
        let fig_audit = pgfplots_figure_quality_audit(&[
            ("fig_a.tex".into(), fig_a.into()),
            ("fig_b.tex".into(), fig_b.into()),
        ]);
        let fig_str = format!("{fig_audit}");
        assert!(
            fig_str.contains("legend pos") || fig_str.contains("occlud"),
            "{fig_audit}"
        );
        assert!(
            fig_str.contains("duplicate") && fig_str.contains("sharedLeg"),
            "{fig_audit}"
        );
    }
}
