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
            if let Some(delim) = text.get(j..).and_then(|s| s.chars().next()) {
                if !delim.is_ascii_alphabetic() && !delim.is_whitespace() {
                    let body_start = j + delim.len_utf8();
                    if let Some(end_rel) = text[body_start..].find(delim) {
                        out.push(' ');
                        i = body_start + end_rel + delim.len_utf8();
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

/// Strip an unescaped `%` comment from a single LaTeX line while preserving
/// escaped `\%` (odd preceding backslashes) and splitting at `\\%` (even
/// preceding backslashes).
fn strip_line_unescaped_comment(line: &str) -> &str {
    let mut backslashes = 0usize;
    for (byte_idx, ch) in line.char_indices() {
        if ch == '\\' {
            backslashes += 1;
            continue;
        }
        if ch == '%' && backslashes % 2 == 0 {
            return &line[..byte_idx];
        }
        backslashes = 0;
    }
    line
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
        // Arrow-anchor accuracy gate: arrows inside pgfplots axes must anchor to named
        // coordinates/nodes with `shorten >=` rather than guessed raw coordinate offsets.
        let has_raw_arrow =
            (tex.contains("\\draw[->") || tex.contains("\\draw[<-") || tex.contains("Stealth"))
                && (tex.contains("\\begin{axis}") || tex.contains("\\begin{groupplot}"));
        if has_raw_arrow && !tex.contains("shorten >=") && !tex.contains("shorten <=") {
            warnings.push(format!(
                "figure {name:?}: [arrow_unanchored_in_pgfplots] arrow inside pgfplots axis lacks `shorten >=` standoff; bind arrows to named \\coordinate/(node.anchor) with `shorten >=3pt` so arrowheads never stab into or miss targets"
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

/// A venue stamp in a method label (or a separate venue column) attributes
/// results to prior work. Years alone, dataset versions and metric headings
/// aren't enough evidence to demand a reference.
fn audit_table_row_citations(name: &str, tex: &str, errors: &mut Vec<String>) {
    static BODY: OnceLock<Regex> = OnceLock::new();
    static ROW_END: OnceLock<Regex> = OnceLock::new();
    static STAMP: OnceLock<Regex> = OnceLock::new();
    static NON_METHOD: OnceLock<Regex> = OnceLock::new();
    let body = BODY.get_or_init(|| {
        Regex::new(r"(?s)\\begin\{tabular[*x]?\}(.*?)\\end\{tabular[*x]?\}").expect("table body")
    });
    let row_end = ROW_END
        .get_or_init(|| Regex::new(r"\\\\|\\(?:tabularnewline|cr)\b").expect("table row end"));
    let stamp = STAMP.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)\b(?:ACL|NAACL|EACL|EMNLP|COLING|TACL|IJCNLP|NLPCC|",
            r"NeurIPS|NIPS|ICML|ICLR|AISTATS|UAI|AAAI|IJCAI|JMLR|TMLR|",
            r"CVPR|ICCV|ECCV|WACV|TPAMI|IJCV|ICPR|MICCAI|ICASSP|Interspeech|",
            r"KDD|WWW|SIGIR|WSDM|CIKM|RecSys|SIGMOD|VLDB|ICDE|SIGGRAPH|",
            r"SOSP|OSDI|NSDI|ICSE|FSE|ISSTA|CCS|NDSS|arXiv)",
            r"[\s~,:–-]*(?:(?:19|20)[0-9]{2}|['’`]?[0-9]{2})\b",
        ))
        .expect("venue-year stamp")
    });
    let non_method = NON_METHOD.get_or_init(|| {
        Regex::new(concat!(
            r"(?i)\b(?:ours|our (?:work|method|model)|this (?:work|paper)|proposed|",
            r"dataset|benchmark|tofuTintBlue)\b|",
            r"\b(?:methods?|models?|systems?|venue|year)\b[}\s]*$",
        ))
        .expect("table heading or own method")
    });
    // Strip even comments immediately following scores. A caption, footnote
    // outside the tabular, or another row's cite cannot satisfy this check.
    let active = tex
        .lines()
        .map(strip_line_unescaped_comment)
        .collect::<Vec<_>>()
        .join("\n");
    let active = strip_verb_spans(&active);
    for tab in body.captures_iter(&active) {
        for (index, row) in row_end.split(&tab[1]).enumerate() {
            let Some((method, rest)) = row.split_once('&') else {
                continue;
            };
            if method.contains(r"\multicolumn") || non_method.is_match(method) {
                continue;
            }
            let second = rest.split('&').next().unwrap_or_default();
            // Multiple venue headings describe columns, not one prior method.
            if stamp.is_match(second) && rest.split('&').skip(1).any(|cell| stamp.is_match(cell)) {
                continue;
            }
            let Some(venue) = stamp.find(method).or_else(|| stamp.find(second)) else {
                continue;
            };
            if !crate::bib_citations::has_printed_citation(row) {
                errors.push(format!(
                    "table {name:?}: [table_missing_row_citation] row {} ({}) names previous work without a row-local citation. Add \\cite{{key}} in that row or set the paper_table row's citation field to a BibTeX key.",
                    index + 1, venue.as_str()
                ));
            }
        }
    }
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
        audit_table_row_citations(name, tex, &mut errors);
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

        // Empirical 22-paper Best/Oral table craft gates (anti-spreadsheet cramming):
        static RE_ARST: OnceLock<Regex> = OnceLock::new();
        static RE_MS: OnceLock<Regex> = OnceLock::new();
        static RE_CS: OnceLock<Regex> = OnceLock::new();
        static RE_MID_HDR: OnceLock<Regex> = OnceLock::new();
        let re_arst = RE_ARST.get_or_init(|| {
            Regex::new(r"\\renewcommand\{\\arraystretch\}\{([0-9]+(?:\.[0-9]+)?)\}").expect("arst")
        });
        let re_ms = RE_MS.get_or_init(|| {
            Regex::new(r"[A-Za-z0-9\}]\s*(?:/|\$\\to\$|\\to\b)\s*[A-Za-z\\]").expect("ms")
        });
        let re_cs = RE_CS.get_or_init(|| {
            Regex::new(r"[\d.]\s*(?:/|\$\\to\$|\\to\b|\|\s*)\s*[\d.]|\\;\|\\;").expect("cs")
        });
        let re_mid = RE_MID_HDR.get_or_init(|| {
            Regex::new(r"(?s)\\midrule\s*\\multicolumn\{[0-9]+\}\{[^}]*\}\{\\textbf\{[^}]+\}\}\s*&")
                .expect("mid")
        });

        let has_tiny_stretch = re_arst
            .captures_iter(tex)
            .filter_map(|c| c[1].parse::<f64>().ok())
            .any(|v| v < 0.88);
        let has_micro_font = tex.contains("\\scriptsize") || tex.contains("\\tiny");
        if has_tiny_stretch || (has_micro_font && tex.contains("\\resizebox")) {
            errors.push(format!(
                "table {name:?}: [table_microscopic_cramming] shrinks table with \\scriptsize/\\tiny + \\resizebox or \\arraystretch < 0.88 (0/22 Best/Oral papers cram tables this tightly); prune columns or move full breakdown to the appendix"
            ));
        }
        if re_mid.is_match(tex) {
            errors.push(format!(
                "table {name:?}: [table_mid_schema_switch] stacks a second table with different column headers inside the same float; split into separate clean tables"
            ));
        }
        let mut slash_cells = 0usize;
        let mut total_cells = 0usize;
        let mut method_slash_rows = 0usize;
        for line in tex.lines() {
            let active = strip_line_unescaped_comment(line);
            if !active.contains('&') {
                continue;
            }
            let cells: Vec<&str> = active.split('&').collect();
            if cells.len() >= 2 {
                let first_grp = cells[0].contains("\\multirow")
                    || cells[0]
                        .trim()
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_digit() || c == '$');
                let mcol = if first_grp { cells[1] } else { cells[0] };
                if !mcol.contains("\\multicolumn") && re_ms.is_match(mcol) {
                    method_slash_rows += 1;
                }
            }
            for c in &cells {
                total_cells += 1;
                if re_cs.is_match(c) {
                    slash_cells += 1;
                }
            }
        }
        if total_cells > 0 && (slash_cells as f64) / (total_cells as f64) > 0.15 {
            errors.push(format!(
                "table {name:?}: [table_slash_cramming] {:.0}% of cells pack multiple values via `/` or `|` (22-paper Best/Oral max 14%); give each metric its own scalar column",
                (slash_cells as f64) * 100.0 / (total_cells as f64)
            ));
        }
        if method_slash_rows > 1 {
            errors.push(format!(
                "table {name:?}: [table_multi_method_rows] {method_slash_rows} rows cram two methods into one row via `/` or `\\to`; give every method its own row"
            ));
        }

        // Scope repeated units to a single column of a single wide comparison.
        static ESTIMATE_UNIT: OnceLock<Regex> = OnceLock::new();
        let unit = ESTIMATE_UNIT.get_or_init(|| {
            Regex::new(r"(?:\\pm|±)\s*\$?\s*[0-9.]+[\s$}]*(?:\\,)?\s*(?:\\(?:mathrm|text)\{)?(ms|s|sec|min|ns|us)[\s$}]*$")
                .expect("estimate unit regex")
        });
        let active = strip_unescaped_comments(tex);
        for spec in tab_re.captures_iter(&active) {
            let Some(tab) = spec.get(0) else {
                continue;
            };
            if count_tabular_columns(&spec[1]) < 5 {
                continue;
            }
            let Some((body, _)) = active[tab.end()..].split_once(r"\end{tabular") else {
                continue;
            };
            let mut seen = std::collections::HashSet::new();
            let mut reported = std::collections::HashSet::new();
            for row in body.split(r"\\") {
                for (column, cell) in row.split('&').enumerate().skip(1) {
                    if let Some(caps) = unit.captures(cell) {
                        let Some(suffix) = caps.get(1).map(|m| m.as_str()) else {
                            continue;
                        };
                        if !seen.insert((column, suffix)) && reported.insert(column) {
                            errors.push(format!("table {name:?}: [table_repeated_estimate_unit] column {} repeats {suffix} on uncertainty estimates. Put the common unit in the header, align decimals and define the interval once. Keep material tradeoffs; link secondary diagnostics in the appendix.", column + 1));
                        }
                    }
                }
            }
        }

        // Numeric precision & visual density hygiene gate:
        // Default to 2 decimal places (or 1 decimal for percentages) unless 3+ digits are
        // mathematically required to break a 2-decimal tie in the same column or represent tiny values (<0.01).
        let (prec_err, prec_warn) = audit_table_decimal_precision(name, tex);
        if let Some(err) = prec_err {
            errors.push(err);
        }
        if let Some(warn) = prec_warn {
            warnings.push(warn);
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

/// Deterministic, column-aware check for excessive decimal precision in LaTeX tables.
///
/// Extra precision (> 2 decimal places) is justified in a column ONLY when:
/// - at least one nonzero value in that column has `|v| < 0.01` (tiny error rates / drift / p-values), OR
/// - at least two distinct values in that column collide when rounded to 2 decimal places.
///
/// Otherwise, 4+ decimal digits (e.g. `.3786`, `.4119`) add visual dizziness without information gain.
fn audit_table_decimal_precision(name: &str, tex: &str) -> (Option<String>, Option<String>) {
    static RE_DEC: OnceLock<Regex> = OnceLock::new();
    static RE_SCI: OnceLock<Regex> = OnceLock::new();
    let re_dec = RE_DEC.get_or_init(|| {
        Regex::new(r"(?P<sign>-?)(?P<int>\d*)\.(?P<frac>\d+)").expect("valid static regex: dec")
    });
    let re_sci = RE_SCI.get_or_init(|| {
        Regex::new(r"(?i)(?:\\times\s*10\^|p\s*\{?=\}?|lr\s*\{?=\}?|e[+-]\d+)").expect("sci")
    });

    let mut in_body = false;
    let mut col_vals: std::collections::BTreeMap<usize, Vec<(f64, usize)>> =
        std::collections::BTreeMap::new();

    for raw_line in tex.lines() {
        let active = strip_line_unescaped_comment(raw_line).trim();
        if active.contains("\\midrule") {
            in_body = true;
            continue;
        }
        if active.contains("\\bottomrule") || active.contains("\\end{tabular") {
            in_body = false;
            continue;
        }
        if !in_body || !active.contains('&') || active.contains("\\multicolumn") {
            continue;
        }
        for (cidx, cell) in active.split('&').enumerate() {
            if re_sci.is_match(cell) {
                continue;
            }
            for cap in re_dec.captures_iter(cell) {
                let frac = &cap["frac"];
                let int_part = if cap["int"].is_empty() {
                    "0"
                } else {
                    &cap["int"]
                };
                let full = format!("{}{}.{}", &cap["sign"], int_part, frac);
                if let Ok(v) = full.parse::<f64>() {
                    if v.is_finite() {
                        col_vals.entry(cidx).or_default().push((v, frac.len()));
                    }
                }
            }
        }
    }

    let mut gratuitous_4plus = 0usize;
    let mut gratuitous_3 = 0usize;
    for vals in col_vals.values() {
        let has_tiny = vals.iter().any(|(v, _)| v.abs() > 0.0 && v.abs() < 0.01);
        if has_tiny {
            continue;
        }
        // Check whether two distinct numbers in this column collide at 2 decimal places.
        let mut distinct: Vec<f64> = vals.iter().map(|(v, _)| *v).collect();
        distinct.sort_by(|a, b| a.total_cmp(b));
        distinct.dedup_by(|a, b| (*a - *b).abs() < 1e-9);
        let mut needs_tiebreak = false;
        for pair in distinct.windows(2) {
            if (pair[0] * 100.0).round() == (pair[1] * 100.0).round() {
                needs_tiebreak = true;
                break;
            }
        }
        if needs_tiebreak {
            continue;
        }
        for &(_, d) in vals {
            if d >= 4 {
                gratuitous_4plus += 1;
            } else if d == 3 {
                gratuitous_3 += 1;
            }
        }
    }

    let err = if gratuitous_4plus >= 4 {
        Some(format!(
            "table {name:?}: [table_excessive_decimal_precision] {gratuitous_4plus} cells print 4+ decimal places where 2 decimal places already distinguish every value cleanly; round to 2 decimals (or 1 decimal for percentages) unless breaking a 2-decimal tie or reporting tiny values (<0.01 / p-values)"
        ))
    } else {
        None
    };
    let warn = if err.is_none() && gratuitous_3 >= 6 {
        Some(format!(
            "table {name:?}: [table_excessive_decimal_precision] {gratuitous_3} cells print 3 decimal places with zero 2-decimal ties in those columns; prefer 2 decimal places for visual clarity"
        ))
    } else {
        None
    };
    (err, warn)
}

// ── 3b. Quantitative PDF Visual & SVG Occlusion Geometry (re-exported) ───

pub use crate::svg_geometry::{
    audit_pdf_graphic_overlaps, audit_pdf_visual_geometry, parse_mutool_svg_graphics,
    parse_pdftotext_bbox_xml, unverified_graphic_geometry_audit, unverified_visual_geometry_audit,
    PdfClipState, PdfFillRule, PdfGlyphBox, PdfGraphicBox, PdfPageBoxes, PdfPageGraphics, PdfPoint,
    PdfStrokeBox, PdfTextRun, PdfVisualMode, PdfWordBox,
};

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
    let venue = latest_report
        .get("venue")
        .and_then(Value::as_str)
        .unwrap_or("ccfa");
    let bar = tofu_research::research::iteration::venue_acceptance_bar(venue);
    let raw_decision = latest_report
        .get("decision")
        .and_then(Value::as_str)
        .unwrap_or("");
    let decision = tofu_research::research::iteration::normalize_ccfa_decision(Some(raw_decision))
        .unwrap_or("")
        .to_string();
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
    if !tofu_research::research::iteration::is_positive_decision(&decision) {
        blocking_gaps.push(format!(
            "AC consensus decision is {decision:?} (need strong_accept / accept / weak_accept)"
        ));
    }
    if overall < bar.accept_overall_min {
        blocking_gaps.push(format!(
            "AC overall {overall:.1}/{:.1} < {:.1}",
            bar.scale_max, bar.accept_overall_min
        ));
    }
    if mean_overall < bar.reviewer_mean_min {
        blocking_gaps.push(format!(
            "PC reviewer mean {mean_overall:.2}/{:.1} < {:.1}",
            bar.scale_max, bar.reviewer_mean_min
        ));
    }
    // Scale-aware axis check: if scores are on 1-10 scale (typical PC rubric), check against 7.0/6.5.
    let axis_max = ["novelty", "soundness", "clarity", "evidence"]
        .iter()
        .map(|k| score(k))
        .fold(0.0_f64, f64::max);
    let (core_bar, support_bar, axis_scale) = if axis_max <= 5.0 && bar.scale_max <= 5.0 {
        (3.5, 3.5, 5.0)
    } else {
        (bar.core_axis_min_10, bar.support_axis_min_10, 10.0)
    };
    for (axis, min_v) in [
        ("novelty", core_bar),
        ("soundness", core_bar),
        ("clarity", core_bar),
        ("evidence", support_bar),
    ] {
        let v = score(axis);
        if v < min_v {
            blocking_gaps.push(format!("mean {axis} {v:.2}/{axis_scale:.0} < {min_v:.1}"));
        }
    }
    if !fatal_flaws.is_empty() {
        blocking_gaps.push(format!("{} fatal flaw(s) remain open", fatal_flaws.len()));
    }
    // Multi-model independence note when panel metadata is present.
    if latest_report
        .get("unbiased_multi_model")
        .and_then(Value::as_bool)
        == Some(false)
    {
        blocking_gaps.push(
            "single-model review cannot certify unbiased multi-model CCF-A acceptance".to_string(),
        );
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
    let rollback_stage = if accepted {
        "deliver"
    } else if !strictly_improved && (score("novelty") < core_bar - 1.0 || !fatal_flaws.is_empty()) {
        "restart_from_scratch"
    } else if action_buckets.contains_key("novelty_positioning") && score("novelty") < core_bar {
        "novelty"
    } else if action_buckets.contains_key("experiment_expansion")
        || action_buckets.contains_key("ablation_completion")
    {
        "evidence"
    } else if action_buckets.contains_key("figure_table_upgrade") {
        "visuals"
    } else {
        "draft"
    };
    let should_restart_from_scratch = rollback_stage == "restart_from_scratch";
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
        "rollback_stage": rollback_stage,
        "should_restart_from_scratch": should_restart_from_scratch,
        "blocking_gaps": blocking_gaps,
        "fatal_flaws": fatal_flaws,
        "action_buckets": action_buckets,
        "round": history.len() + 1,
    })
}

#[cfg(test)]
mod tests;
