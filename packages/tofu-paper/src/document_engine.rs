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
            let active = line.split('%').next().unwrap_or("");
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
        let active = raw_line.split('%').next().unwrap_or("").trim();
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

/// A point in PDF/SVG page coordinates (72 pt = 1 in).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfPoint {
    pub x: f64,
    pub y: f64,
}

/// Whether a glyph is fully painted, cut by a clip region/page edge, or completely clipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfClipState {
    Visible,
    PartiallyClipped,
    FullyClipped,
}

/// SVG/PDF fill rule governing how nested contours form holes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PdfFillRule {
    #[default]
    NonZero,
    EvenOdd,
}

/// One painted text glyph extracted from `mutool draw -F svg` (`<use data-text=...>`).
#[derive(Debug, Clone, PartialEq)]
pub struct PdfGlyphBox {
    pub page: usize,
    /// Paint order index shared with graphics on the same page.
    pub order: usize,
    pub run_id: usize,
    pub text: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    /// Flattened glyph ink contours transformed into page coordinates.
    pub contours: Vec<Vec<PdfPoint>>,
    /// Fill rule for the glyph outline (holes are excluded from ink).
    pub fill_rule: PdfFillRule,
    /// True when the glyph is painted inside a soft `<mask>` (alpha not measurable).
    pub masked: bool,
    pub clip_state: PdfClipState,
    /// Active clipPath indices for this glyph.
    pub clip_idxs: Vec<usize>,
}

/// One contiguous painted text run (word) grouping glyphs from the SVG paint stream.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfTextRun {
    pub run_id: usize,
    pub page: usize,
    pub order: usize,
    pub text: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
}

/// Graphic bounding box parsed from `mutool draw -F svg` output (PDF points, 72 pt = 1 in).
#[derive(Debug, Clone, PartialEq)]
pub struct PdfGraphicBox {
    pub page: usize,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    /// Source SVG element kind (`image`, `path`, `rect`).
    pub kind: String,
    /// Paint order index shared with glyphs on the same page.
    pub order: usize,
    /// True when the element paints a filled area (or is a raster image) with non-zero alpha.
    pub fill_painted: bool,
    /// False when the fill paint (pattern/gradient/partial alpha) cannot be bounded as a solid shape.
    pub fill_measurable: bool,
    /// True when painted inside a soft `<mask>` (alpha not measurable from SVG geometry alone).
    pub masked: bool,
    /// True when the fill/image is fully opaque (alpha >= 1); needed for visible-ink paint order.
    pub fill_opaque: bool,
    /// Filled shape geometry in page coordinates (flattened contours), used for exact occlusion tests.
    pub fill_contours: Vec<Vec<PdfPoint>>,
    /// Fill rule for `fill_contours` (holes are excluded from painted ink).
    pub fill_rule: PdfFillRule,
    /// Active clipPath indices for this painted element.
    pub clip_idxs: Vec<usize>,
}

/// A visible horizontal or vertical stroked line segment (stroke width and clip applied).
#[derive(Debug, Clone, PartialEq)]
pub struct PdfStrokeBox {
    pub page: usize,
    pub order: usize,
    /// "horizontal" or "vertical" in page coordinates.
    pub orientation: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    /// Effective visible stroke thickness in page points.
    pub thickness: f64,
    /// Visible stroke ink quads (already clipped to active clip regions and page bounds).
    pub quads: Vec<Vec<PdfPoint>>,
    /// Visible stroke centerline segment.
    pub centerline: [PdfPoint; 2],
    pub masked: bool,
}

/// Geometry whose stroke coverage cannot be reconstructed (slanted/curved or
/// non-solid paint). Kept on the page so audit can fail closed only when it
/// actually intersects text bounds.
#[derive(Debug, Clone, PartialEq)]
struct PdfUnmeasuredStroke {
    x_min: f64,
    y_min: f64,
    x_max: f64,
    y_max: f64,
    reason: String,
}

impl PdfGraphicBox {
    pub fn width(&self) -> f64 {
        (self.x_max - self.x_min).max(0.0)
    }
    pub fn height(&self) -> f64 {
        (self.y_max - self.y_min).max(0.0)
    }
    pub fn area(&self) -> f64 {
        self.width() * self.height()
    }
}

/// Per-page graphic geometry extracted from `mutool draw -F svg`.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfPageGraphics {
    pub page: usize,
    pub width_pt: f64,
    pub height_pt: f64,
    pub graphics: Vec<PdfGraphicBox>,
    pub glyphs: Vec<PdfGlyphBox>,
    pub text_runs: Vec<PdfTextRun>,
    pub strokes: Vec<PdfStrokeBox>,
    unmeasured_strokes: Vec<PdfUnmeasuredStroke>,
    /// If this SVG page could not be parsed, the page is retained with this reason
    /// so sibling pages are never lost.
    pub unverified_reason: Option<String>,
    clip_defs: Vec<ClipDef>,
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
        }
        if line.contains("<line ") || line.contains("<line>") {
            line_id += 1;
        }
        // Compact XML can place a word on the same line as either page tag.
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
        if line.contains("</page>") {
            if let Some(prev) = current.take() {
                pages.push(prev);
            }
        }
    }
    if let Some(prev) = current.take() {
        pages.push(prev);
    }
    pages
}

fn parse_svg_number_str(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = s.strip_prefix("-.") {
        format!("-0.{rest}")
    } else if let Some(rest) = s.strip_prefix("+.") {
        format!("+0.{rest}")
    } else if let Some(rest) = s.strip_prefix('.') {
        format!("0.{rest}")
    } else {
        s.to_string()
    };
    normalized.parse::<f64>().ok()
}

fn parse_svg_len_pt(raw: &str) -> Option<f64> {
    let t = raw.trim();
    let t = t.strip_suffix("pt").unwrap_or(t);
    let t = t.strip_suffix("px").unwrap_or(t);
    t.trim().parse::<f64>().ok()
}

fn apply_matrix(m: [f64; 6], x: f64, y: f64) -> (f64, f64) {
    let (a, b, c, d, e, f) = (m[0], m[1], m[2], m[3], m[4], m[5]);
    (a * x + c * y + e, b * x + d * y + f)
}

#[derive(Debug, Clone, Copy)]
struct SvgPoint {
    x: f64,
    y: f64,
}

/// Build a fail-closed visual-geometry audit report for unavailable/failed SVG graphic extraction.
pub fn unverified_graphic_geometry_audit(reason: &str) -> Value {
    let blocker = format!("[pdf_graphic_geometry_unverified] {reason}");
    json!({
        "passed": false,
        "unverified": true,
        "error": reason,
        "graphic_pages_checked": 0,
        "total_graphic_overlaps": 0,
        "graphic_text_overlaps": [],
        "graphic_graphic_overlaps": [],
        "text_text_overlaps": [],
        "clipped_texts": [],
        "blocking_errors": [blocker],
    })
}

/// Fail-closed visual-geometry audit report for unavailable/unparseable `pdftotext` boxes.
pub fn unverified_visual_geometry_audit(reason: &str) -> Value {
    let blocker = format!("[pdf_visual_geometry_unverified] {reason}");
    json!({
        "passed": false,
        "unverified": true,
        "error": reason,
        "total_text_overlaps": 0,
        "text_overlaps": [],
        "margin_overflows": [],
        "tiny_font_words": [],
        "blocking_errors": [blocker],
    })
}

fn rect_intersection_area(
    ax0: f64,
    ay0: f64,
    ax1: f64,
    ay1: f64,
    bx0: f64,
    by0: f64,
    bx1: f64,
    by1: f64,
) -> f64 {
    let ix = (ax1.min(bx1) - ax0.max(bx0)).max(0.0);
    let iy = (ay1.min(by1) - ay0.max(by0)).max(0.0);
    ix * iy
}

// ── Paint-order aware graphic/text geometry (mutool draw -F svg) ──────────────

#[derive(Debug, Clone, PartialEq)]
struct ClipShape {
    contours: Vec<Vec<PdfPoint>>,
    evenodd: bool,
}

#[derive(Debug, Clone, PartialEq)]
struct ClipDef {
    shapes: Vec<ClipShape>,
    bbox: (f64, f64, f64, f64),
    axis_rect: bool,
}

impl ClipDef {
    fn contains(&self, p: PdfPoint) -> bool {
        self.shapes.iter().any(|s| shape_contains(s, p))
    }
}

fn cross2(a: PdfPoint, b: PdfPoint, c: PdfPoint) -> f64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn shape_contains(shape: &ClipShape, p: PdfPoint) -> bool {
    let rule = if shape.evenodd {
        PdfFillRule::EvenOdd
    } else {
        PdfFillRule::NonZero
    };
    point_in_contours_with_rule(&shape.contours, rule, p)
}

fn point_in_contours_with_rule(contours: &[Vec<PdfPoint>], rule: PdfFillRule, p: PdfPoint) -> bool {
    let mut winding = 0i32;
    let mut crossings = 0i32;
    for contour in contours {
        if contour.len() < 3 {
            continue;
        }
        for i in 0..contour.len() {
            let a = contour[i];
            let b = contour[(i + 1) % contour.len()];
            if a.y <= p.y {
                if b.y > p.y && cross2(a, b, p) > 0.0 {
                    winding += 1;
                }
            } else if b.y <= p.y && cross2(a, b, p) < 0.0 {
                winding -= 1;
            }
            if (a.y > p.y) != (b.y > p.y) {
                let x_at = a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y);
                if x_at > p.x {
                    crossings += 1;
                }
            }
        }
    }
    if rule == PdfFillRule::EvenOdd {
        crossings % 2 != 0
    } else {
        winding != 0
    }
}

fn contours_bbox(contours: &[Vec<PdfPoint>]) -> Option<(f64, f64, f64, f64)> {
    let mut bx: Option<(f64, f64, f64, f64)> = None;
    for contour in contours {
        for p in contour {
            if !p.x.is_finite() || !p.y.is_finite() {
                continue;
            }
            bx = Some(match bx {
                None => (p.x, p.y, p.x, p.y),
                Some((x0, y0, x1, y1)) => (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y)),
            });
        }
    }
    bx
}

fn is_axis_aligned_rect_contour(contour: &[PdfPoint]) -> Option<(f64, f64, f64, f64)> {
    let mut pts: Vec<PdfPoint> = contour.to_vec();
    if pts.len() > 1 {
        let first = pts[0];
        let last = *pts.last().unwrap();
        if (first.x - last.x).abs() < 1e-9 && (first.y - last.y).abs() < 1e-9 {
            pts.pop();
        }
    }
    if pts.len() != 4 {
        return None;
    }
    let (x0, y0, x1, y1) = contours_bbox(&[pts.clone()])?;
    if (x1 - x0) <= 0.0 || (y1 - y0) <= 0.0 {
        return None;
    }
    for p in &pts {
        if !((p.x - x0).abs() < 1e-6 || (p.x - x1).abs() < 1e-6)
            || !((p.y - y0).abs() < 1e-6 || (p.y - y1).abs() < 1e-6)
        {
            return None;
        }
    }
    Some((x0, y0, x1, y1))
}

fn point_in_any_contour(contours: &[Vec<PdfPoint>], rule: PdfFillRule, p: PdfPoint) -> bool {
    point_in_contours_with_rule(contours, rule, p)
}

fn parse_fill_rule_attrs(attrs: &str, ctx: &str) -> Result<Option<PdfFillRule>, String> {
    let Some(raw) = svg_attr(attrs, "fill-rule") else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "nonzero" => Ok(Some(PdfFillRule::NonZero)),
        "evenodd" => Ok(Some(PdfFillRule::EvenOdd)),
        _ => Err(format!("{ctx} has unsupported fill-rule {raw:?}")),
    }
}

fn on_segment(a: PdfPoint, b: PdfPoint, p: PdfPoint) -> bool {
    p.x >= a.x.min(b.x) - 1e-7
        && p.x <= a.x.max(b.x) + 1e-7
        && p.y >= a.y.min(b.y) - 1e-7
        && p.y <= a.y.max(b.y) + 1e-7
}

fn segments_intersect(a: PdfPoint, b: PdfPoint, c: PdfPoint, d: PdfPoint) -> bool {
    let o1 = cross2(a, b, c);
    let o2 = cross2(a, b, d);
    let o3 = cross2(c, d, a);
    let o4 = cross2(c, d, b);
    let eps = 1e-7;
    if ((o1 > eps && o2 < -eps) || (o1 < -eps && o2 > eps))
        && ((o3 > eps && o4 < -eps) || (o3 < -eps && o4 > eps))
    {
        return true;
    }
    (o1.abs() <= eps && on_segment(a, b, c))
        || (o2.abs() <= eps && on_segment(a, b, d))
        || (o3.abs() <= eps && on_segment(c, d, a))
        || (o4.abs() <= eps && on_segment(c, d, b))
}

fn contours_edges_cross(a: &[Vec<PdfPoint>], b: &[Vec<PdfPoint>]) -> bool {
    for ca in a {
        if ca.len() < 2 {
            continue;
        }
        for i in 0..ca.len() {
            let p0 = ca[i];
            let p1 = ca[(i + 1) % ca.len()];
            for cb in b {
                if cb.len() < 2 {
                    continue;
                }
                for j in 0..cb.len() {
                    let q0 = cb[j];
                    let q1 = cb[(j + 1) % cb.len()];
                    if segments_intersect(p0, p1, q0, q1) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn clip_state_against_def(
    contours: &[Vec<PdfPoint>],
    fill_rule: PdfFillRule,
    clip: &ClipDef,
) -> PdfClipState {
    let Some((gx0, gy0, gx1, gy1)) = contours_bbox(contours) else {
        return PdfClipState::Visible;
    };
    let (cx0, cy0, cx1, cy1) = clip.bbox;
    if gx1 <= cx0 || gx0 >= cx1 || gy1 <= cy0 || gy0 >= cy1 {
        return PdfClipState::FullyClipped;
    }
    if clip.axis_rect {
        if gx0 >= cx0 && gx1 <= cx1 && gy0 >= cy0 && gy1 <= cy1 {
            return PdfClipState::Visible;
        }
        return PdfClipState::PartiallyClipped;
    }
    let mut any_in = false;
    let mut any_out = false;
    for contour in contours {
        for p in contour {
            if clip.contains(*p) {
                any_in = true;
            } else {
                any_out = true;
            }
        }
    }
    let mut clip_contours: Vec<Vec<PdfPoint>> = Vec::new();
    for shape in &clip.shapes {
        clip_contours.extend(shape.contours.iter().cloned());
    }
    if contours_edges_cross(contours, &clip_contours) {
        return PdfClipState::PartiallyClipped;
    }
    let mut boundary_inside_glyph = false;
    for contour in &clip_contours {
        for p in contour {
            if point_in_any_contour(contours, fill_rule, *p) {
                boundary_inside_glyph = true;
                break;
            }
        }
        if boundary_inside_glyph {
            break;
        }
    }
    if boundary_inside_glyph {
        return PdfClipState::PartiallyClipped;
    }
    if any_in && !any_out {
        PdfClipState::Visible
    } else if any_in {
        PdfClipState::PartiallyClipped
    } else {
        PdfClipState::FullyClipped
    }
}

fn clip_state_for_glyph(
    contours: &[Vec<PdfPoint>],
    fill_rule: PdfFillRule,
    clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> PdfClipState {
    let mut state = PdfClipState::Visible;
    let page_clip = ClipDef {
        shapes: Vec::new(),
        bbox: (0.0, 0.0, page_w, page_h),
        axis_rect: true,
    };
    for clip in clips.iter().copied().chain(std::iter::once(&page_clip)) {
        match clip_state_against_def(contours, fill_rule, clip) {
            PdfClipState::FullyClipped => return PdfClipState::FullyClipped,
            PdfClipState::PartiallyClipped => state = PdfClipState::PartiallyClipped,
            PdfClipState::Visible => {}
        }
    }
    state
}

fn push_distinct_point(out: &mut Vec<SvgPoint>, p: SvgPoint) {
    if let Some(last) = out.last() {
        if (last.x - p.x).abs() <= 1e-9 && (last.y - p.y).abs() <= 1e-9 {
            return;
        }
    }
    out.push(p);
}

fn sample_cubic(p0: SvgPoint, p1: SvgPoint, p2: SvgPoint, p3: SvgPoint, out: &mut Vec<SvgPoint>) {
    const SEGMENTS: usize = 12;
    for i in 1..=SEGMENTS {
        let t = i as f64 / SEGMENTS as f64;
        let mt = 1.0 - t;
        let x = mt * mt * mt * p0.x
            + 3.0 * mt * mt * t * p1.x
            + 3.0 * mt * t * t * p2.x
            + t * t * t * p3.x;
        let y = mt * mt * mt * p0.y
            + 3.0 * mt * mt * t * p1.y
            + 3.0 * mt * t * t * p2.y
            + t * t * t * p3.y;
        push_distinct_point(out, SvgPoint { x, y });
    }
}

fn sample_quad(p0: SvgPoint, p1: SvgPoint, p2: SvgPoint, out: &mut Vec<SvgPoint>) {
    const SEGMENTS: usize = 12;
    for i in 1..=SEGMENTS {
        let t = i as f64 / SEGMENTS as f64;
        let mt = 1.0 - t;
        let x = mt * mt * p0.x + 2.0 * mt * t * p1.x + t * t * p2.x;
        let y = mt * mt * p0.y + 2.0 * mt * t * p1.y + t * t * p2.y;
        push_distinct_point(out, SvgPoint { x, y });
    }
}

fn read_number_pub(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<f64> {
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || c == ',' {
            chars.next();
        } else {
            break;
        }
    }
    let mut s = String::new();
    let mut seen = false;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && !seen) {
            s.push(c);
            chars.next();
            seen = true;
        } else if (c == 'e' || c == 'E') && seen {
            let last = s.chars().last().unwrap_or('\0');
            if last == 'e' || last == 'E' || last == '-' || last == '+' {
                break;
            }
            s.push(c);
            chars.next();
        } else if (c == '-' || c == '+') && seen {
            let last = s.chars().last().unwrap_or('\0');
            if last != 'e' && last != 'E' {
                break;
            }
            s.push(c);
            chars.next();
        } else {
            break;
        }
    }
    if s.is_empty() || s == "-" || s == "+" || s == "." {
        None
    } else {
        parse_svg_number_str(&s)
    }
}

fn flatten_svg_path(d: &str) -> Option<Vec<Vec<SvgPoint>>> {
    let mut chars = d.chars().peekable();
    let mut cmd = 'M';
    let mut cur = SvgPoint { x: 0.0, y: 0.0 };
    let mut start = cur;
    let mut prev_ctrl: Option<SvgPoint> = None;
    let mut finished: Vec<Vec<SvgPoint>> = Vec::new();
    let mut current: Vec<SvgPoint> = Vec::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || c == ',' {
            chars.next();
            continue;
        }
        if c.is_ascii_alphabetic() {
            cmd = c;
            chars.next();
        }
        let finish = |finished: &mut Vec<Vec<SvgPoint>>, current: &mut Vec<SvgPoint>| {
            if current.len() >= 2 {
                finished.push(std::mem::take(current));
            } else {
                current.clear();
            }
        };
        match cmd {
            'M' | 'm' => {
                let x = read_number_pub(&mut chars)?;
                let y = read_number_pub(&mut chars)?;
                finish(&mut finished, &mut current);
                let p = if cmd == 'M' {
                    SvgPoint { x, y }
                } else {
                    SvgPoint {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                };
                cur = p;
                start = p;
                current.push(p);
                prev_ctrl = None;
                cmd = if cmd == 'M' { 'L' } else { 'l' };
            }
            'L' | 'l' => {
                let x = read_number_pub(&mut chars)?;
                let y = read_number_pub(&mut chars)?;
                let p = if cmd == 'L' {
                    SvgPoint { x, y }
                } else {
                    SvgPoint {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                };
                if current.is_empty() {
                    current.push(cur);
                }
                push_distinct_point(&mut current, p);
                cur = p;
                prev_ctrl = None;
            }
            'H' | 'h' => {
                let x = read_number_pub(&mut chars)?;
                let p = SvgPoint {
                    x: if cmd == 'H' { x } else { cur.x + x },
                    y: cur.y,
                };
                if current.is_empty() {
                    current.push(cur);
                }
                push_distinct_point(&mut current, p);
                cur = p;
                prev_ctrl = None;
            }
            'V' | 'v' => {
                let y = read_number_pub(&mut chars)?;
                let p = SvgPoint {
                    x: cur.x,
                    y: if cmd == 'V' { y } else { cur.y + y },
                };
                if current.is_empty() {
                    current.push(cur);
                }
                push_distinct_point(&mut current, p);
                cur = p;
                prev_ctrl = None;
            }
            'C' | 'c' => {
                let (x1, y1) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x2, y2) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (p1, p2, p3) = if cmd == 'C' {
                    (
                        SvgPoint { x: x1, y: y1 },
                        SvgPoint { x: x2, y: y2 },
                        SvgPoint { x, y },
                    )
                } else {
                    (
                        SvgPoint {
                            x: cur.x + x1,
                            y: cur.y + y1,
                        },
                        SvgPoint {
                            x: cur.x + x2,
                            y: cur.y + y2,
                        },
                        SvgPoint {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                };
                if current.is_empty() {
                    current.push(cur);
                }
                sample_cubic(cur, p1, p2, p3, &mut current);
                cur = p3;
                prev_ctrl = Some(p2);
            }
            'S' | 's' => {
                let (x2, y2) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (p2, p3) = if cmd == 'S' {
                    (SvgPoint { x: x2, y: y2 }, SvgPoint { x, y })
                } else {
                    (
                        SvgPoint {
                            x: cur.x + x2,
                            y: cur.y + y2,
                        },
                        SvgPoint {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                };
                let p1 = prev_ctrl
                    .map(|pc| SvgPoint {
                        x: 2.0 * cur.x - pc.x,
                        y: 2.0 * cur.y - pc.y,
                    })
                    .unwrap_or(cur);
                if current.is_empty() {
                    current.push(cur);
                }
                sample_cubic(cur, p1, p2, p3, &mut current);
                cur = p3;
                prev_ctrl = Some(p2);
            }
            'Q' | 'q' => {
                let (x1, y1) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (p1, p2) = if cmd == 'Q' {
                    (SvgPoint { x: x1, y: y1 }, SvgPoint { x, y })
                } else {
                    (
                        SvgPoint {
                            x: cur.x + x1,
                            y: cur.y + y1,
                        },
                        SvgPoint {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                };
                if current.is_empty() {
                    current.push(cur);
                }
                sample_quad(cur, p1, p2, &mut current);
                cur = p2;
                prev_ctrl = Some(p1);
            }
            'T' | 't' => {
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let p2 = if cmd == 'T' {
                    SvgPoint { x, y }
                } else {
                    SvgPoint {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                };
                let p1 = prev_ctrl
                    .map(|pc| SvgPoint {
                        x: 2.0 * cur.x - pc.x,
                        y: 2.0 * cur.y - pc.y,
                    })
                    .unwrap_or(cur);
                if current.is_empty() {
                    current.push(cur);
                }
                sample_quad(cur, p1, p2, &mut current);
                cur = p2;
                prev_ctrl = Some(p1);
            }
            'Z' | 'z' => {
                if !current.is_empty() {
                    push_distinct_point(&mut current, start);
                    finish(&mut finished, &mut current);
                }
                cur = start;
                prev_ctrl = None;
            }
            'A' | 'a' => return None,
            _ => return None,
        }
    }
    if current.len() >= 2 {
        finished.push(current);
    }
    Some(finished)
}

fn transform_contours(contours: &[Vec<SvgPoint>], matrix: [f64; 6]) -> Vec<Vec<PdfPoint>> {
    contours
        .iter()
        .map(|contour| {
            contour
                .iter()
                .map(|p| {
                    let (x, y) = apply_matrix(matrix, p.x, p.y);
                    PdfPoint { x, y }
                })
                .collect()
        })
        .collect()
}

fn signed_polygon_area(poly: &[PdfPoint]) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        sum += a.x * b.y - b.x * a.y;
    }
    sum / 2.0
}

/// A triangle with a signed winding contribution from its source contour.
///
/// `sign` is `+1` for filled polygons and `-1` for holes; `0` contributions are omitted.
/// Multiplying signs across two shapes reproduces the fill-rule indicator so nested holes
/// never double-count or masquerade as ink.
#[derive(Debug, Clone, Copy)]
struct SignedTri {
    pts: [PdfPoint; 3],
    sign: f64,
}

fn clean_contour(contour: &[PdfPoint]) -> Vec<PdfPoint> {
    let mut poly: Vec<PdfPoint> = Vec::new();
    for p in contour {
        if let Some(last) = poly.last() {
            if (last.x - p.x).abs() <= 1e-9 && (last.y - p.y).abs() <= 1e-9 {
                continue;
            }
        }
        poly.push(*p);
    }
    if poly.len() >= 2 {
        let first = poly[0];
        let last = *poly.last().unwrap();
        if (first.x - last.x).abs() <= 1e-9 && (first.y - last.y).abs() <= 1e-9 {
            poly.pop();
        }
    }
    poly
}

fn triangulate_ccw_polygon(poly: &[PdfPoint]) -> Vec<[PdfPoint; 3]> {
    let mut poly = poly.to_vec();
    if signed_polygon_area(&poly) < 0.0 {
        poly.reverse();
    }
    let mut tris = Vec::new();
    let mut guard = 0usize;
    while poly.len() > 3 && guard < poly.len() * poly.len() + 8 {
        guard += 1;
        let n = poly.len();
        let mut found = false;
        for i in 0..n {
            let a = poly[(i + n - 1) % n];
            let b = poly[i];
            let c = poly[(i + 1) % n];
            if cross2(a, b, c) <= 1e-10 {
                continue;
            }
            let mut contains_other = false;
            for (j, p) in poly.iter().enumerate() {
                if j == (i + n - 1) % n || j == i || j == (i + 1) % n {
                    continue;
                }
                if ((p.x - a.x).abs() < 1e-9 && (p.y - a.y).abs() < 1e-9)
                    || ((p.x - b.x).abs() < 1e-9 && (p.y - b.y).abs() < 1e-9)
                    || ((p.x - c.x).abs() < 1e-9 && (p.y - c.y).abs() < 1e-9)
                {
                    continue;
                }
                if cross2(a, b, *p) >= -1e-9
                    && cross2(b, c, *p) >= -1e-9
                    && cross2(c, a, *p) >= -1e-9
                {
                    contains_other = true;
                    break;
                }
            }
            if contains_other {
                continue;
            }
            tris.push([a, b, c]);
            poly.remove(i);
            found = true;
            break;
        }
        if !found {
            break;
        }
    }
    if poly.len() == 3 {
        tris.push([poly[0], poly[1], poly[2]]);
    } else if poly.len() > 3 {
        for i in 1..poly.len() - 1 {
            tris.push([poly[0], poly[i], poly[i + 1]]);
        }
    }
    tris
}

fn triangulate_contours(contours: &[Vec<PdfPoint>], fill_rule: PdfFillRule) -> Vec<SignedTri> {
    let cleaned: Vec<Vec<PdfPoint>> = contours
        .iter()
        .map(|c| clean_contour(c))
        .filter(|c| c.len() >= 3 && signed_polygon_area(c).abs() > 1e-12)
        .collect();
    let n = cleaned.len();
    let mut tris = Vec::new();
    for i in 0..n {
        let mut sign = match fill_rule {
            PdfFillRule::EvenOdd => 1.0,
            PdfFillRule::NonZero => 0.0,
        };
        if fill_rule == PdfFillRule::EvenOdd {
            let mut depth = 0usize;
            for j in 0..n {
                if i == j {
                    continue;
                }
                if point_in_contours_with_rule(
                    std::slice::from_ref(&cleaned[j]),
                    PdfFillRule::NonZero,
                    cleaned[i][0],
                ) {
                    depth += 1;
                }
            }
            if depth % 2 == 1 {
                sign = -1.0;
            }
        } else {
            let mut ancestor_winding = 0i32;
            for j in 0..n {
                if i == j {
                    continue;
                }
                if point_in_contours_with_rule(
                    std::slice::from_ref(&cleaned[j]),
                    PdfFillRule::NonZero,
                    cleaned[i][0],
                ) {
                    ancestor_winding += if signed_polygon_area(&cleaned[j]) >= 0.0 {
                        1
                    } else {
                        -1
                    };
                }
            }
            let own_sign = if signed_polygon_area(&cleaned[i]) >= 0.0 {
                1
            } else {
                -1
            };
            let before = ancestor_winding != 0;
            let after = ancestor_winding + own_sign != 0;
            sign = (after as i32 - before as i32) as f64;
        }
        if sign == 0.0 {
            continue;
        }
        for pts in triangulate_ccw_polygon(&cleaned[i]) {
            tris.push(SignedTri { pts, sign });
        }
    }
    tris
}

fn clip_polygon_halfplane(poly: &[PdfPoint], a: PdfPoint, b: PdfPoint) -> Vec<PdfPoint> {
    let mut out = Vec::new();
    if poly.is_empty() {
        return out;
    }
    for i in 0..poly.len() {
        let p = poly[i];
        let q = poly[(i + 1) % poly.len()];
        let sp = cross2(a, b, p);
        let sq = cross2(a, b, q);
        if sp >= 0.0 {
            out.push(p);
        }
        if (sp > 0.0 && sq < 0.0) || (sp < 0.0 && sq > 0.0) {
            let t = sp / (sp - sq);
            out.push(PdfPoint {
                x: p.x + (q.x - p.x) * t,
                y: p.y + (q.y - p.y) * t,
            });
        }
    }
    out
}

fn triangle_intersection_polygon(subject: [PdfPoint; 3], clip_tri: [PdfPoint; 3]) -> Vec<PdfPoint> {
    let mut tri = clip_tri;
    if signed_polygon_area(&tri) < 0.0 {
        tri.swap(1, 2);
    }
    let mut poly = subject.to_vec();
    for i in 0..3 {
        poly = clip_polygon_halfplane(&poly, tri[i], tri[(i + 1) % 3]);
        if poly.len() < 3 {
            return Vec::new();
        }
    }
    poly
}

fn clip_polygon_rect(poly: &[PdfPoint], x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<PdfPoint> {
    if poly.is_empty() || x1 <= x0 || y1 <= y0 {
        return Vec::new();
    }
    let ix = |a: PdfPoint, b: PdfPoint, x: f64| -> PdfPoint {
        let t = if (b.x - a.x).abs() < 1e-12 {
            0.0
        } else {
            (x - a.x) / (b.x - a.x)
        };
        PdfPoint {
            x,
            y: a.y + t * (b.y - a.y),
        }
    };
    let iy = |a: PdfPoint, b: PdfPoint, y: f64| -> PdfPoint {
        let t = if (b.y - a.y).abs() < 1e-12 {
            0.0
        } else {
            (y - a.y) / (b.y - a.y)
        };
        PdfPoint {
            x: a.x + t * (b.x - a.x),
            y,
        }
    };
    let clip_half = |input: &[PdfPoint],
                     inside: &dyn Fn(PdfPoint) -> bool,
                     inter: &dyn Fn(PdfPoint, PdfPoint) -> PdfPoint|
     -> Vec<PdfPoint> {
        let mut out = Vec::new();
        if input.is_empty() {
            return out;
        }
        for i in 0..input.len() {
            let a = input[i];
            let b = input[(i + 1) % input.len()];
            let (ia, ib) = (inside(a), inside(b));
            if ia {
                out.push(a);
            }
            if ia != ib {
                out.push(inter(a, b));
            }
        }
        out
    };
    let mut out = poly.to_vec();
    out = clip_half(&out, &|p| p.x >= x0, &|a, b| ix(a, b, x0));
    out = clip_half(&out, &|p| p.x <= x1, &|a, b| ix(a, b, x1));
    out = clip_half(&out, &|p| p.y >= y0, &|a, b| iy(a, b, y0));
    out = clip_half(&out, &|p| p.y <= y1, &|a, b| iy(a, b, y1));
    out
}

fn clip_poly_to_clips(mut poly: Vec<PdfPoint>, clips: &[&ClipDef]) -> Vec<PdfPoint> {
    for clip in clips {
        if clip.axis_rect {
            let (x0, y0, x1, y1) = clip.bbox;
            poly = clip_polygon_rect(&poly, x0, y0, x1, y1);
            if poly.len() < 3 {
                return Vec::new();
            }
        }
    }
    poly
}

fn clipped_shape_intersection_area(
    a_tris: &[SignedTri],
    b_tris: &[SignedTri],
    clip_defs: &[ClipDef],
    a_clip_idxs: &[usize],
    b_clip_idxs: &[usize],
) -> f64 {
    let active_clips: Vec<&ClipDef> = a_clip_idxs
        .iter()
        .chain(b_clip_idxs.iter())
        .map(|idx| &clip_defs[*idx])
        .collect();
    let mut total = 0.0;
    for ta in a_tris {
        for tb in b_tris {
            let mut poly = triangle_intersection_polygon(ta.pts, tb.pts);
            if poly.len() < 3 {
                continue;
            }
            if !active_clips.is_empty() {
                poly = clip_poly_to_clips(poly, &active_clips);
                if poly.len() < 3 {
                    continue;
                }
                // Non-rectangular clips: require the overlap centroid to be inside every clip.
                let (mut cx, mut cy) = (0.0, 0.0);
                for p in &poly {
                    cx += p.x;
                    cy += p.y;
                }
                let centroid = PdfPoint {
                    x: cx / poly.len() as f64,
                    y: cy / poly.len() as f64,
                };
                if !active_clips.iter().all(|clip| clip.contains(centroid)) {
                    continue;
                }
            }
            let area = signed_polygon_area(&poly).abs();
            if area > 0.0 {
                total += ta.sign * tb.sign * area;
            }
        }
    }
    // Signed hole subtraction can leave floating-point cancellation dust on shapes that
    // do not actually intersect (area ~1e-10 pt^2). Keep zero-area contact clean without
    // introducing a perceptible area threshold (real tiny ink overlaps are >=1e-2 pt^2).
    if total > 1e-6 {
        total
    } else {
        0.0
    }
}

fn line_edge_intersection_t(p0: PdfPoint, p1: PdfPoint, c0: PdfPoint, c1: PdfPoint) -> Option<f64> {
    let dx = p1.x - p0.x;
    let dy = p1.y - p0.y;
    let ex = c1.x - c0.x;
    let ey = c1.y - c0.y;
    let denom = dx * ey - dy * ex;
    if denom.abs() <= 1e-12 {
        return None;
    }
    let wx = c0.x - p0.x;
    let wy = c0.y - p0.y;
    let t = (wx * ey - wy * ex) / denom;
    let u = (wx * dy - wy * dx) / denom;
    if (-1e-9..=1.0 + 1e-9).contains(&u) && (0.0..=1.0).contains(&t) {
        Some(t)
    } else {
        None
    }
}

fn clip_param_intervals(
    p0: PdfPoint,
    p1: PdfPoint,
    lo: f64,
    hi: f64,
    clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    let mut cuts: Vec<f64> = vec![lo, hi];
    let add_t = |cuts: &mut Vec<f64>, t: f64| {
        if t > lo + 1e-10 && t < hi - 1e-10 {
            cuts.push(t);
        }
    };
    for clip in clips {
        for shape in &clip.shapes {
            for contour in &shape.contours {
                if contour.len() < 2 {
                    continue;
                }
                for i in 0..contour.len() {
                    if let Some(t) = line_edge_intersection_t(
                        p0,
                        p1,
                        contour[i],
                        contour[(i + 1) % contour.len()],
                    ) {
                        add_t(&mut cuts, t);
                    }
                }
            }
        }
    }
    let dx = p1.x - p0.x;
    let dy = p1.y - p0.y;
    if dx.abs() > 1e-12 {
        for x in [0.0, page_w] {
            let t = (x - p0.x) / dx;
            add_t(&mut cuts, t);
        }
    }
    if dy.abs() > 1e-12 {
        for y in [0.0, page_h] {
            let t = (y - p0.y) / dy;
            add_t(&mut cuts, t);
        }
    }
    cuts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    cuts.dedup_by(|a, b| (*a - *b).abs() <= 1e-12);
    let mut out = Vec::new();
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b - a <= 1e-12 {
            continue;
        }
        let mid = 0.5 * (a + b);
        let pt = PdfPoint {
            x: p0.x + dx * mid,
            y: p0.y + dy * mid,
        };
        let inside_page = pt.x >= 0.0 && pt.x <= page_w && pt.y >= 0.0 && pt.y <= page_h;
        if inside_page && clips.iter().all(|clip| clip.contains(pt)) {
            out.push((a, b));
        }
    }
    out
}

fn dash_on_intervals(pattern: &[f64], offset: f64, start: f64, end: f64) -> Vec<(f64, f64)> {
    if pattern.is_empty() || pattern.iter().any(|v| *v < 0.0) {
        return Vec::new();
    }
    let pat: Vec<f64> = if pattern.len() % 2 == 1 {
        pattern.iter().chain(pattern.iter()).copied().collect()
    } else {
        pattern.to_vec()
    };
    let period: f64 = pat.iter().sum();
    if period <= 1e-12 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = -offset % period;
    if cursor > 0.0 {
        cursor -= period;
    }
    let mut guard = 0usize;
    while cursor < end && guard < 1_000_000 {
        guard += 1;
        for (i, &seg) in pat.iter().enumerate() {
            let seg_start = cursor;
            let seg_end = cursor + seg;
            if i % 2 == 0 && seg > 0.0 {
                let a = seg_start.max(start);
                let b = seg_end.min(end);
                if b > a {
                    out.push((a, b));
                }
            }
            cursor = seg_end;
            if cursor >= end {
                break;
            }
        }
        if cursor < end {
            // loop continues with cursor at period boundary
        }
    }
    out
}

fn parse_stroke_dasharray(attrs: &str) -> Result<Option<Vec<f64>>, String> {
    let Some(raw) = svg_attr(attrs, "stroke-dasharray") else {
        return Ok(None);
    };
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let mut out = Vec::new();
    for tok in t.split(|c: char| c == ',' || c.is_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        let v = parse_svg_number_str(tok)
            .ok_or_else(|| format!("invalid SVG stroke-dasharray value {raw:?}"))?;
        if v < 0.0 || !v.is_finite() {
            return Err(format!("invalid SVG stroke-dasharray value {raw:?}"));
        }
        out.push(v);
    }
    if out.is_empty() {
        return Err(format!("empty SVG stroke-dasharray value {raw:?}"));
    }
    Ok(Some(out))
}

fn extract_visible_axis_strokes(
    local_contours: &[Vec<SvgPoint>],
    matrix: [f64; 6],
    stroke_width: f64,
    dasharray: Option<&[f64]>,
    dash_offset: f64,
    active_clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> (
    Vec<(String, f64, f64, f64, f64, f64, Vec<PdfPoint>)>,
    Vec<PdfUnmeasuredStroke>,
) {
    let mut out = Vec::new();
    let mut unmeasured: Vec<PdfUnmeasuredStroke> = Vec::new();
    let half = stroke_width.max(0.0) * 0.5;
    for contour in local_contours {
        let mut arc = 0.0f64;
        let mut previous_unmeasured = false;
        for pair in contour.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let lx = b.x - a.x;
            let ly = b.y - a.y;
            let llen = (lx * lx + ly * ly).sqrt();
            if llen <= 1e-12 {
                continue;
            }
            let geom_ranges: Vec<(f64, f64)> = match dasharray {
                Some(pat) => {
                    let arcs = dash_on_intervals(pat, dash_offset, arc, arc + llen);
                    arcs.into_iter()
                        .map(|(s, e)| ((s - arc) / llen, (e - arc) / llen))
                        .filter(|(s, e)| *e > *s)
                        .collect()
                }
                None => vec![(0.0, 1.0)],
            };
            arc += llen;
            if geom_ranges.is_empty() {
                continue;
            }
            let nx = -ly / llen * half;
            let ny = lx / llen * half;
            let (pa_x, pa_y) = apply_matrix(matrix, a.x, a.y);
            let (pb_x, pb_y) = apply_matrix(matrix, b.x, b.y);
            let dx = pb_x - pa_x;
            let dy = pb_y - pa_y;
            let dlen = (dx * dx + dy * dy).sqrt();
            if dlen <= 1e-9 {
                continue;
            }
            // Near-axis strokes can carry tiny coordinate rounding from mutool's matrix.
            // Treat only materially slanted/curved segments as unmeasurable.
            let tol = (0.02 * dlen).max(1e-6);
            let (orientation, vertical) = if dx.abs() <= tol && dy.abs() > tol {
                ("vertical".to_string(), true)
            } else if dy.abs() <= tol && dx.abs() > tol {
                ("horizontal".to_string(), false)
            } else {
                let pad = (stroke_width.max(1.0) * matrix[0].abs().max(matrix[3].abs())).max(0.5);
                let (sx0, sx1) = (pa_x.min(pb_x) - pad, pa_x.max(pb_x) + pad);
                let (sy0, sy1) = (pa_y.min(pb_y) - pad, pa_y.max(pb_y) + pad);
                if previous_unmeasured {
                    if let Some(note) = unmeasured.last_mut() {
                        note.x_min = note.x_min.min(sx0);
                        note.y_min = note.y_min.min(sy0);
                        note.x_max = note.x_max.max(sx1);
                        note.y_max = note.y_max.max(sy1);
                    }
                } else {
                    unmeasured.push(PdfUnmeasuredStroke {
                            x_min: sx0,
                            y_min: sy0,
                            x_max: sx1,
                            y_max: sy1,
                            reason: format!(
                                "stroked path contains non-axis-aligned or curved segment ({:.4},{:.4})-({:.4},{:.4}); stroke ink is not measurable",
                                pa_x, pa_y, pb_x, pb_y
                            ),
                        });
                }
                previous_unmeasured = true;
                continue;
            };
            previous_unmeasured = false;
            let _ = vertical;
            let plus0 = apply_matrix(matrix, a.x + nx, a.y + ny);
            let plus1 = apply_matrix(matrix, b.x + nx, b.y + ny);
            let minus0 = apply_matrix(matrix, a.x - nx, a.y - ny);
            let minus1 = apply_matrix(matrix, b.x - nx, b.y - ny);
            let plus0 = PdfPoint {
                x: plus0.0,
                y: plus0.1,
            };
            let plus1 = PdfPoint {
                x: plus1.0,
                y: plus1.1,
            };
            let minus0 = PdfPoint {
                x: minus0.0,
                y: minus0.1,
            };
            let minus1 = PdfPoint {
                x: minus1.0,
                y: minus1.1,
            };
            let thickness = {
                let t0 = ((plus0.x - minus0.x).powi(2) + (plus0.y - minus0.y).powi(2)).sqrt();
                let t1 = ((plus1.x - minus1.x).powi(2) + (plus1.y - minus1.y).powi(2)).sqrt();
                if vertical {
                    t0
                } else {
                    t1
                }
            };
            let pa = PdfPoint { x: pa_x, y: pa_y };
            let pb = PdfPoint { x: pb_x, y: pb_y };
            let lerp_pt = |p: PdfPoint, q: PdfPoint, t: f64| PdfPoint {
                x: p.x + (q.x - p.x) * t,
                y: p.y + (q.y - p.y) * t,
            };
            for (t0, t1) in geom_ranges {
                let t0 = t0.clamp(0.0, 1.0);
                let t1 = t1.clamp(0.0, 1.0);
                if t1 - t0 <= 1e-12 {
                    continue;
                }
                let visible = clip_param_intervals(pa, pb, t0, t1, active_clips, page_w, page_h);
                for (c0, c1) in visible {
                    let mut quad = vec![
                        lerp_pt(plus0, plus1, c0),
                        lerp_pt(plus0, plus1, c1),
                        lerp_pt(minus0, minus1, c1),
                        lerp_pt(minus0, minus1, c0),
                    ];
                    quad = clip_polygon_rect(&quad, 0.0, 0.0, page_w, page_h);
                    for clip in active_clips {
                        if clip.axis_rect {
                            let (x0, y0, x1, y1) = clip.bbox;
                            quad = clip_polygon_rect(&quad, x0, y0, x1, y1);
                        }
                    }
                    if quad.len() < 3 {
                        continue;
                    }
                    let Some((x0, y0, x1, y1)) = contours_bbox(std::slice::from_ref(&quad)) else {
                        continue;
                    };
                    if (x1 - x0) <= 0.0 || (y1 - y0) <= 0.0 {
                        continue;
                    }
                    if signed_polygon_area(&quad).abs() <= 0.0 {
                        continue;
                    }
                    out.push((orientation.clone(), thickness, x0, y0, x1, y1, quad));
                }
            }
        }
    }
    (out, unmeasured)
}

fn rect_contours(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<Vec<PdfPoint>> {
    vec![vec![
        PdfPoint { x: x0, y: y0 },
        PdfPoint { x: x1, y: y0 },
        PdfPoint { x: x1, y: y1 },
        PdfPoint { x: x0, y: y1 },
    ]]
}

fn mul_matrix(parent: [f64; 6], child: [f64; 6]) -> [f64; 6] {
    [
        parent[0] * child[0] + parent[2] * child[1],
        parent[1] * child[0] + parent[3] * child[1],
        parent[0] * child[2] + parent[2] * child[3],
        parent[1] * child[2] + parent[3] * child[3],
        parent[0] * child[4] + parent[2] * child[5] + parent[4],
        parent[1] * child[4] + parent[3] * child[5] + parent[5],
    ]
}

fn svg_attr(attrs: &str, name: &str) -> Option<String> {
    let hay = attrs.as_bytes();
    let needle = name.as_bytes();
    let mut i = 0usize;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            let before_ok = i == 0 || hay[i - 1].is_ascii_whitespace();
            let after_idx = i + needle.len();
            let after_ok = after_idx < hay.len()
                && (hay[after_idx].is_ascii_whitespace() || hay[after_idx] == b'=');
            if before_ok && after_ok {
                let mut j = after_idx;
                while j < hay.len() && hay[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < hay.len() && hay[j] == b'=' {
                    j += 1;
                    while j < hay.len() && hay[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < hay.len() && (hay[j] == b'"' || hay[j] == b'\'') {
                        let quote = hay[j];
                        j += 1;
                        let start = j;
                        while j < hay.len() && hay[j] != quote {
                            j += 1;
                        }
                        if j <= hay.len() {
                            return Some(attrs[start..j].to_string());
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn checked_svg_matrix(attrs: &str) -> Result<Option<[f64; 6]>, String> {
    let Some(raw) = svg_attr(attrs, "transform") else {
        return Ok(None);
    };
    let t = raw.trim();
    let inner = t
        .strip_prefix("matrix(")
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| {
            format!("unsupported SVG transform {raw:?} (only matrix() is measurable)")
        })?;
    let nums: Vec<f64> = inner
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("malformed SVG matrix transform {raw:?}"))?;
    if nums.len() != 6 || nums.iter().any(|v| !v.is_finite()) {
        return Err(format!("malformed SVG matrix transform {raw:?}"));
    }
    Ok(Some([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]))
}

fn unescape_xml_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < raw.len() {
        if bytes[i] == b'&' {
            if let Some(rel_end) = raw[i..].find(';') {
                let end = i + rel_end;
                let entity = &raw[i + 1..end];
                let decoded = match entity {
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "amp" => Some('&'),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = end + 1;
                    continue;
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
#[derive(Debug, Clone)]
struct SvgGroupState {
    matrix: [f64; 6],
    clips: Vec<usize>,
    masked: bool,
    opacity: f64,
    fill_rule: PdfFillRule,
}

fn active_clip_bounds(
    clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> Option<(f64, f64, f64, f64)> {
    let mut b = (0.0f64, 0.0f64, page_w, page_h);
    for clip in clips {
        b.0 = b.0.max(clip.bbox.0);
        b.1 = b.1.max(clip.bbox.1);
        b.2 = b.2.min(clip.bbox.2);
        b.3 = b.3.min(clip.bbox.3);
    }
    if b.2 <= b.0 || b.3 <= b.1 {
        None
    } else {
        Some(b)
    }
}

fn parse_clip_defs(
    svg: &str,
) -> Result<(Vec<ClipDef>, std::collections::HashMap<String, usize>), String> {
    static CLIP_DEF_RE: OnceLock<Regex> = OnceLock::new();
    let re = CLIP_DEF_RE.get_or_init(|| {
        Regex::new(r#"(?is)<clipPath\b([^>]*)>(.*?)</clipPath>"#)
            .expect("static clipPath def regex")
    });
    let token_re =
        Regex::new(r#"(?s)<([a-zA-Z][a-zA-Z0-9:_-]*)\b([^>]*?)/?>"#).map_err(|e| e.to_string())?;
    let mut defs = Vec::new();
    let mut ids = std::collections::HashMap::new();
    for cap in re.captures_iter(svg) {
        let attrs = &cap[1];
        let inner = &cap[2];
        let id = svg_attr(attrs, "id")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "svg clipPath missing id".to_string())?;
        if let Some(units) = svg_attr(attrs, "clipPathUnits") {
            if units.trim() != "userSpaceOnUse" {
                return Err(format!(
                    "svg clipPath {id:?} uses unsupported clipPathUnits={units:?}"
                ));
            }
        }
        let clip_matrix = checked_svg_matrix(attrs)?.unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let mut shapes = Vec::new();
        for tcap in token_re.captures_iter(inner) {
            let tag = &tcap[1];
            let tattrs = &tcap[2];
            match tag {
                "path" => {
                    let d = svg_attr(tattrs, "d")
                        .ok_or_else(|| format!("svg clipPath {id:?} path missing d"))?;
                    let local = flatten_svg_path(&d).ok_or_else(|| {
                        format!("svg clipPath {id:?} contains unsupported path geometry")
                    })?;
                    let tm = checked_svg_matrix(tattrs)?
                        .map(|m| mul_matrix(clip_matrix, m))
                        .unwrap_or(clip_matrix);
                    let contours = transform_contours(&local, tm);
                    if contours_bbox(&contours).is_none() {
                        return Err(format!("svg clipPath {id:?} path has empty geometry"));
                    }
                    let evenodd = svg_attr(tattrs, "clip-rule")
                        .or_else(|| svg_attr(tattrs, "fill-rule"))
                        .is_some_and(|v| v.eq_ignore_ascii_case("evenodd"));
                    shapes.push(ClipShape { contours, evenodd });
                }
                "rect" => {
                    let parse_attr = |name: &str, default: f64| -> Result<f64, String> {
                        match svg_attr(tattrs, name) {
                            Some(v) => v.trim().parse::<f64>().map_err(|_| {
                                format!("svg clipPath {id:?} rect has invalid {name}")
                            }),
                            None => Ok(default),
                        }
                    };
                    let x = parse_attr("x", 0.0)?;
                    let y = parse_attr("y", 0.0)?;
                    let w = parse_attr("width", 0.0)?;
                    let h = parse_attr("height", 0.0)?;
                    if w <= 0.0 || h <= 0.0 {
                        return Err(format!("svg clipPath {id:?} rect has non-positive size"));
                    }
                    let tm = checked_svg_matrix(tattrs)?
                        .map(|m| mul_matrix(clip_matrix, m))
                        .unwrap_or(clip_matrix);
                    let local = rect_contours(x, y, x + w, y + h);
                    let contours: Vec<Vec<PdfPoint>> = local
                        .iter()
                        .map(|c| {
                            c.iter()
                                .map(|p| {
                                    let (tx, ty) = apply_matrix(tm, p.x, p.y);
                                    PdfPoint { x: tx, y: ty }
                                })
                                .collect()
                        })
                        .collect();
                    let evenodd = svg_attr(tattrs, "clip-rule")
                        .or_else(|| svg_attr(tattrs, "fill-rule"))
                        .is_some_and(|v| v.eq_ignore_ascii_case("evenodd"));
                    shapes.push(ClipShape { contours, evenodd });
                }
                other => {
                    return Err(format!(
                        "svg clipPath {id:?} contains unsupported child <{other}>"
                    ));
                }
            }
        }
        if shapes.is_empty() {
            return Err(format!("svg clipPath {id:?} contains no measurable shapes"));
        }
        let mut bbox: Option<(f64, f64, f64, f64)> = None;
        for shape in &shapes {
            let Some((x0, y0, x1, y1)) = contours_bbox(&shape.contours) else {
                continue;
            };
            bbox = Some(match bbox {
                None => (x0, y0, x1, y1),
                Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
            });
        }
        let bbox = bbox.ok_or_else(|| format!("svg clipPath {id:?} has no finite bbox"))?;
        let axis_rect = shapes.len() == 1
            && shapes[0].contours.len() == 1
            && is_axis_aligned_rect_contour(&shapes[0].contours[0]).is_some();
        let idx = defs.len();
        defs.push(ClipDef {
            shapes,
            bbox,
            axis_rect,
        });
        ids.insert(id, idx);
    }
    Ok((defs, ids))
}

#[derive(Debug, Clone)]
struct FontGlyphDef {
    contours: Vec<Vec<SvgPoint>>,
    fill_rule: PdfFillRule,
}

fn parse_font_glyph_paths(
    svg: &str,
) -> Result<std::collections::HashMap<String, FontGlyphDef>, String> {
    static DEFS_RE: OnceLock<Regex> = OnceLock::new();
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    static GROUP_RE: OnceLock<Regex> = OnceLock::new();
    let defs_re = DEFS_RE
        .get_or_init(|| Regex::new(r"(?is)<defs\b[^>]*>(.*?)</defs>").expect("static defs regex"));
    let path_re = PATH_RE
        .get_or_init(|| Regex::new(r"(?s)<path\b([^>]*?)/?>").expect("static defs path regex"));
    let group_re = GROUP_RE.get_or_init(|| {
        Regex::new(r"(?is)<g\b([^>]*)>(.*?)</g>").expect("static defs glyph group regex")
    });
    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut out = std::collections::HashMap::new();
    for dcap in defs_re.captures_iter(svg) {
        let defs = &dcap[1];
        for pcap in path_re.captures_iter(defs) {
            let attrs = &pcap[1];
            let Some(id) = svg_attr(attrs, "id") else {
                continue;
            };
            if !id.starts_with("font_") || out.contains_key(&id) {
                continue;
            }
            let Some(d) = svg_attr(attrs, "d") else {
                continue;
            };
            let local = flatten_svg_path(&d)
                .ok_or_else(|| format!("svg font glyph {id:?} has unsupported path geometry"))?;
            let tm = checked_svg_matrix(attrs)?.unwrap_or(identity);
            let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg font glyph {id:?}"))?
                .unwrap_or(PdfFillRule::NonZero);
            let contours: Vec<Vec<SvgPoint>> = local
                .iter()
                .map(|c| {
                    c.iter()
                        .map(|p| {
                            let (x, y) = apply_matrix(tm, p.x, p.y);
                            SvgPoint { x, y }
                        })
                        .collect()
                })
                .collect();
            out.insert(
                id,
                FontGlyphDef {
                    contours,
                    fill_rule,
                },
            );
        }
        // Mutool emits Type3/embedded glyphs as `<g id="font_N_M"><path transform=... d=.../></g>`
        // rather than a direct `<path id="font_N_M">`; resolve both definition forms.
        for gcap in group_re.captures_iter(defs) {
            let gattrs = &gcap[1];
            let inner = &gcap[2];
            let Some(id) = svg_attr(gattrs, "id") else {
                continue;
            };
            if !id.starts_with("font_") || out.contains_key(&id) {
                continue;
            }
            let outer_tm = checked_svg_matrix(gattrs)?.unwrap_or(identity);
            let group_rule = parse_fill_rule_attrs(gattrs, &format!("svg font glyph {id:?}"))?;
            let mut contours_all: Vec<Vec<SvgPoint>> = Vec::new();
            let mut fill_rule = group_rule.unwrap_or(PdfFillRule::NonZero);
            for pcap in path_re.captures_iter(inner) {
                let pattrs = &pcap[1];
                let Some(d) = svg_attr(pattrs, "d") else {
                    continue;
                };
                if let Some(rule) =
                    parse_fill_rule_attrs(pattrs, &format!("svg font glyph {id:?} path"))?
                {
                    fill_rule = rule;
                }
                let local = flatten_svg_path(&d).ok_or_else(|| {
                    format!("svg font glyph {id:?} has unsupported path geometry")
                })?;
                let tm = checked_svg_matrix(pattrs)?
                    .map(|m| mul_matrix(outer_tm, m))
                    .unwrap_or(outer_tm);
                for c in local {
                    let contour: Vec<SvgPoint> = c
                        .iter()
                        .map(|p| {
                            let (x, y) = apply_matrix(tm, p.x, p.y);
                            SvgPoint { x, y }
                        })
                        .collect();
                    contours_all.push(contour);
                }
            }
            if !contours_all.is_empty() {
                out.insert(
                    id,
                    FontGlyphDef {
                        contours: contours_all,
                        fill_rule,
                    },
                );
            }
        }
    }
    Ok(out)
}

fn parse_svg_len_f64(raw: &str) -> Result<f64, String> {
    parse_svg_len_pt(raw).ok_or_else(|| format!("invalid SVG length {raw:?}"))
}

fn svg_attr_f64(attrs: &str, name: &str, default: f64, ctx: &str) -> Result<f64, String> {
    match svg_attr(attrs, name) {
        Some(v) => v
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("{ctx} has invalid {name} {v:?}")),
        None => Ok(default),
    }
}

fn parse_strokes_for_path(
    page: usize,
    order: usize,
    masked: bool,
    local: &[Vec<SvgPoint>],
    matrix: [f64; 6],
    attrs: &str,
    active_clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> Result<(Vec<PdfStrokeBox>, Vec<PdfUnmeasuredStroke>), String> {
    let ctx = format!("svg page {page} stroked path");
    let Some(raw_stroke) = svg_attr(attrs, "stroke") else {
        return Ok((Vec::new(), Vec::new()));
    };
    let paint = raw_stroke.trim();
    if paint.eq_ignore_ascii_case("none") {
        return Ok((Vec::new(), Vec::new()));
    }
    let stroke_width = svg_attr_f64(attrs, "stroke-width", 1.0, &ctx)?;
    if !stroke_width.is_finite() || stroke_width <= 0.0 {
        return Ok((Vec::new(), Vec::new()));
    }
    if paint.to_ascii_lowercase().starts_with("url(") {
        let mut bbox: Option<(f64, f64, f64, f64)> = None;
        for contour in local {
            for p in contour {
                let (x, y) = apply_matrix(matrix, p.x, p.y);
                bbox = Some(match bbox {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
        let pad = (stroke_width * matrix[0].abs().max(matrix[3].abs())).max(0.5);
        let (x_min, y_min, x_max, y_max) = bbox.unwrap_or((0.0, 0.0, 0.0, 0.0));
        return Ok((
            Vec::new(),
            vec![PdfUnmeasuredStroke {
                x_min: x_min - pad,
                y_min: y_min - pad,
                x_max: x_max + pad,
                y_max: y_max + pad,
                reason: format!(
                    "stroked path uses non-solid stroke paint {raw_stroke:?} (gradient/pattern not measurable)"
                ),
            }],
        ));
    }
    let dash = parse_stroke_dasharray(attrs)?;
    let dash_offset = svg_attr_f64(attrs, "stroke-dashoffset", 0.0, &ctx)?;
    let (quads, unmeasured) = extract_visible_axis_strokes(
        local,
        matrix,
        stroke_width,
        dash.as_deref(),
        dash_offset,
        active_clips,
        page_w,
        page_h,
    );
    let mut out = Vec::new();
    for (orientation, thickness, x_min, y_min, x_max, y_max, quad) in quads {
        let centerline = if orientation == "vertical" {
            let x = 0.5 * (x_min + x_max);
            [PdfPoint { x, y: y_min }, PdfPoint { x, y: y_max }]
        } else {
            let y = 0.5 * (y_min + y_max);
            [PdfPoint { x: x_min, y }, PdfPoint { x: x_max, y }]
        };
        out.push(PdfStrokeBox {
            page,
            order,
            orientation,
            x_min,
            y_min,
            x_max,
            y_max,
            thickness,
            quads: vec![quad],
            centerline,
            masked,
        });
    }
    Ok((out, unmeasured.into_iter().collect()))
}

fn parse_svg_page_geometry(
    body: &str,
    page: usize,
    page_w: f64,
    page_h: f64,
) -> Result<PdfPageGraphics, String> {
    static DEFS_RE: OnceLock<Regex> = OnceLock::new();
    static CLIP_RE: OnceLock<Regex> = OnceLock::new();
    static MASK_RE: OnceLock<Regex> = OnceLock::new();
    static PATTERN_RE: OnceLock<Regex> = OnceLock::new();
    static SYMBOL_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let defs_re = DEFS_RE.get_or_init(|| {
        Regex::new(r"(?is)<defs\b[^>]*>.*?</defs>").expect("static svg defs regex")
    });
    let clip_re = CLIP_RE.get_or_init(|| {
        Regex::new(r"(?is)<clipPath\b[^>]*>.*?</clipPath>").expect("static svg clipPath regex")
    });
    let mask_re = MASK_RE.get_or_init(|| {
        Regex::new(r"(?is)<mask\b[^>]*>.*?</mask>").expect("static svg mask regex")
    });
    let pattern_re = PATTERN_RE.get_or_init(|| {
        Regex::new(r"(?is)<pattern\b[^>]*>.*?</pattern>").expect("static svg pattern regex")
    });
    let symbol_re = SYMBOL_RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:symbol|marker)\b[^>]*>.*?</(?:symbol|marker)>")
            .expect("static svg symbol regex")
    });
    let token_re = TOKEN_RE.get_or_init(|| {
        Regex::new(r"(?s)<(/?)([a-zA-Z][a-zA-Z0-9:_-]*)\b([^>]*?)(/?)>")
            .expect("static svg token regex")
    });

    let (clip_defs, clip_ids) = parse_clip_defs(body)?;
    let font_paths = parse_font_glyph_paths(body)?;
    let without_defs = defs_re.replace_all(body, " ");
    let without_clips = clip_re.replace_all(&without_defs, " ");
    let without_masks = mask_re.replace_all(&without_clips, " ");
    let without_patterns = pattern_re.replace_all(&without_masks, " ");
    let visible = symbol_re.replace_all(&without_patterns, " ");

    let mut graphics: Vec<PdfGraphicBox> = Vec::new();
    let mut glyphs: Vec<PdfGlyphBox> = Vec::new();
    let mut runs: Vec<PdfTextRun> = Vec::new();
    let mut strokes: Vec<PdfStrokeBox> = Vec::new();
    let mut unmeasured_strokes: Vec<PdfUnmeasuredStroke> = Vec::new();
    let mut run_meta: Option<(usize, PdfPoint, PdfPoint, f64)> = None;
    let mut order = 0usize;
    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut stack = vec![SvgGroupState {
        matrix: identity,
        clips: Vec::new(),
        masked: false,
        opacity: 1.0,
        fill_rule: PdfFillRule::NonZero,
    }];

    for cap in token_re.captures_iter(&visible) {
        let closing = !cap[1].is_empty();
        let tag = &cap[2];
        let attrs = &cap[3];
        let self_closing = !cap[4].is_empty();
        if closing {
            match tag {
                "g" | "svg" => {
                    if stack.len() <= 1 {
                        return Err(format!("svg page {page} has unbalanced closing </{tag}>"));
                    }
                    stack.pop();
                }
                "path" | "rect" | "image" | "use" => {}
                other => {
                    return Err(format!(
                        "svg page {page} has unsupported closing </{other}>"
                    ));
                }
            }
            continue;
        }
        match tag {
            "defs" | "clipPath" | "mask" | "pattern" | "symbol" | "marker" => {
                if !self_closing {
                    // Definitions are stripped before tokenization; reaching here means unsupported nesting.
                    return Err(format!(
                        "svg page {page} has unsupported visible definition <{tag}>"
                    ));
                }
                continue;
            }
            "g" | "svg" => {
                let parent = stack.last().expect("root group");
                let own = checked_svg_matrix(attrs).map_err(|e| format!("page {page}: {e}"))?;
                let matrix = own
                    .map(|m| mul_matrix(parent.matrix, m))
                    .unwrap_or(parent.matrix);
                let mut clips = parent.clips.clone();
                if let Some(raw) = svg_attr(attrs, "clip-path") {
                    let t = raw.trim();
                    let id = t
                        .strip_prefix("url(#")
                        .and_then(|s| s.strip_suffix(')'))
                        .ok_or_else(|| {
                            format!("svg page {page} has unsupported clip-path {raw:?}")
                        })?;
                    let idx = *clip_ids.get(id).ok_or_else(|| {
                        format!("svg page {page} references undefined clipPath {id:?}")
                    })?;
                    clips.push(idx);
                }
                let masked = parent.masked || svg_attr(attrs, "mask").is_some();
                let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg page {page} group"))?
                    .unwrap_or(parent.fill_rule);
                let group_opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} group has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                if !self_closing {
                    stack.push(SvgGroupState {
                        matrix,
                        clips,
                        masked,
                        opacity: parent.opacity * group_opacity,
                        fill_rule,
                    });
                }
                continue;
            }
            "path" | "rect" | "image" | "use" => {}
            other => {
                return Err(format!(
                    "svg page {page} contains unsupported painted element <{other}>"
                ));
            }
        }
        let parent = stack.last().expect("root group");
        let own = checked_svg_matrix(attrs).map_err(|e| format!("page {page}: {e}"))?;
        let matrix = own
            .map(|m| mul_matrix(parent.matrix, m))
            .unwrap_or(parent.matrix);
        let mut active_clip_idxs = parent.clips.clone();
        if let Some(raw) = svg_attr(attrs, "clip-path") {
            let t = raw.trim();
            let id = t
                .strip_prefix("url(#")
                .and_then(|s| s.strip_suffix(')'))
                .ok_or_else(|| format!("svg page {page} has unsupported clip-path {raw:?}"))?;
            let idx = *clip_ids
                .get(id)
                .ok_or_else(|| format!("svg page {page} references undefined clipPath {id:?}"))?;
            active_clip_idxs.push(idx);
        }
        let active_clips: Vec<&ClipDef> = active_clip_idxs
            .iter()
            .map(|idx| &clip_defs[*idx])
            .collect();
        let is_masked = parent.masked || svg_attr(attrs, "mask").is_some();
        match tag {
            "path" => {
                let d = svg_attr(attrs, "d")
                    .ok_or_else(|| format!("svg page {page} path missing d attribute"))?;
                let fill_raw = svg_attr(attrs, "fill");
                let fill_lower = fill_raw.as_deref().map(|s| s.trim().to_ascii_lowercase());
                let has_stroke = svg_attr(attrs, "stroke")
                    .is_some_and(|s| !s.trim().eq_ignore_ascii_case("none"));
                let ctx = format!("svg page {page} path");
                let fill_rule = parse_fill_rule_attrs(attrs, &ctx)?.unwrap_or(parent.fill_rule);
                let opacity = svg_attr_f64(attrs, "opacity", 1.0, &ctx)?;
                let fill_opacity = svg_attr_f64(attrs, "fill-opacity", 1.0, &ctx)?;
                let stroke_opacity = svg_attr_f64(attrs, "stroke-opacity", 1.0, &ctx)?;
                let local = flatten_svg_path(&d).ok_or_else(|| {
                    format!("svg page {page} path has unsupported/empty geometry")
                })?;
                if has_stroke && parent.opacity * opacity * stroke_opacity > 0.0 {
                    let (path_strokes, path_unmeasured) = parse_strokes_for_path(
                        page,
                        order,
                        is_masked,
                        &local,
                        matrix,
                        attrs,
                        &active_clips,
                        page_w,
                        page_h,
                    )?;
                    strokes.extend(path_strokes);
                    unmeasured_strokes.extend(path_unmeasured);
                }
                if fill_lower.as_deref() == Some("none") {
                    order += 1;
                    continue;
                }
                let fill_alpha = parent.opacity * opacity * fill_opacity;
                if fill_alpha <= 0.0 {
                    order += 1;
                    continue;
                }
                let contours = transform_contours(&local, matrix);
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let Some((clip_x0, clip_y0, clip_x1, clip_y1)) =
                    active_clip_bounds(&active_clips, page_w, page_h)
                else {
                    order += 1;
                    continue;
                };
                let cx_min = x_min.max(clip_x0);
                let cy_min = y_min.max(clip_y0);
                let cx_max = x_max.min(clip_x1);
                let cy_max = y_max.min(clip_y1);
                if cx_max <= cx_min || cy_max <= cy_min {
                    order += 1;
                    continue;
                }
                let fill_measurable = !fill_lower.as_deref().is_some_and(|f| f.starts_with("url("));
                graphics.push(PdfGraphicBox {
                    page,
                    x_min: cx_min,
                    y_min: cy_min,
                    x_max: cx_max,
                    y_max: cy_max,
                    kind: "path".into(),
                    order,
                    fill_painted: true,
                    fill_measurable,
                    masked: is_masked,
                    fill_opaque: fill_alpha >= 1.0 - 1e-9,
                    fill_contours: contours,
                    fill_rule,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            "rect" => {
                let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg page {page} rect"))?
                    .unwrap_or(parent.fill_rule);
                let x = match svg_attr(attrs, "x") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let y = match svg_attr(attrs, "y") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let w = parse_svg_len_f64(
                    &svg_attr(attrs, "width")
                        .ok_or_else(|| format!("svg page {page} rect missing width"))?,
                )?;
                let h = parse_svg_len_f64(
                    &svg_attr(attrs, "height")
                        .ok_or_else(|| format!("svg page {page} rect missing height"))?,
                )?;
                let fill_lower = svg_attr(attrs, "fill").map(|s| s.trim().to_ascii_lowercase());
                if fill_lower.as_deref() == Some("none") {
                    order += 1;
                    continue;
                }
                let opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} rect has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                let fill_opacity = match svg_attr(attrs, "fill-opacity") {
                    Some(v) => v.trim().parse::<f64>().map_err(|_| {
                        format!("svg page {page} rect has invalid fill-opacity {v:?}")
                    })?,
                    None => 1.0,
                };
                let fill_alpha = parent.opacity * opacity * fill_opacity;
                if fill_alpha <= 0.0 || w <= 0.0 || h <= 0.0 {
                    order += 1;
                    continue;
                }
                let local = rect_contours(x, y, x + w, y + h);
                let contours: Vec<Vec<PdfPoint>> = local
                    .iter()
                    .map(|c| {
                        c.iter()
                            .map(|p| {
                                let (tx, ty) = apply_matrix(matrix, p.x, p.y);
                                PdfPoint { x: tx, y: ty }
                            })
                            .collect()
                    })
                    .collect();
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let Some((clip_x0, clip_y0, clip_x1, clip_y1)) =
                    active_clip_bounds(&active_clips, page_w, page_h)
                else {
                    order += 1;
                    continue;
                };
                let cx_min = x_min.max(clip_x0);
                let cy_min = y_min.max(clip_y0);
                let cx_max = x_max.min(clip_x1);
                let cy_max = y_max.min(clip_y1);
                if cx_max <= cx_min || cy_max <= cy_min {
                    order += 1;
                    continue;
                }
                let fill_measurable = !fill_lower.as_deref().is_some_and(|f| f.starts_with("url("));
                graphics.push(PdfGraphicBox {
                    page,
                    x_min: cx_min,
                    y_min: cy_min,
                    x_max: cx_max,
                    y_max: cy_max,
                    kind: "rect".into(),
                    order,
                    fill_painted: true,
                    fill_measurable,
                    masked: is_masked,
                    fill_opaque: fill_alpha >= 1.0 - 1e-9,
                    fill_contours: contours,
                    fill_rule,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            "image" => {
                let x = match svg_attr(attrs, "x") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let y = match svg_attr(attrs, "y") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let w = parse_svg_len_f64(
                    &svg_attr(attrs, "width")
                        .ok_or_else(|| format!("svg page {page} image missing numeric width"))?,
                )?;
                let h = parse_svg_len_f64(
                    &svg_attr(attrs, "height")
                        .ok_or_else(|| format!("svg page {page} image missing numeric height"))?,
                )?;
                let opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} image has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                let image_alpha = parent.opacity * opacity;
                if image_alpha <= 0.0 || w <= 0.0 || h <= 0.0 {
                    order += 1;
                    continue;
                }
                let local = rect_contours(x, y, x + w, y + h);
                let contours: Vec<Vec<PdfPoint>> = local
                    .iter()
                    .map(|c| {
                        c.iter()
                            .map(|p| {
                                let (tx, ty) = apply_matrix(matrix, p.x, p.y);
                                PdfPoint { x: tx, y: ty }
                            })
                            .collect()
                    })
                    .collect();
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let Some((clip_x0, clip_y0, clip_x1, clip_y1)) =
                    active_clip_bounds(&active_clips, page_w, page_h)
                else {
                    order += 1;
                    continue;
                };
                let cx_min = x_min.max(clip_x0);
                let cy_min = y_min.max(clip_y0);
                let cx_max = x_max.min(clip_x1);
                let cy_max = y_max.min(clip_y1);
                if cx_max <= cx_min || cy_max <= cy_min {
                    order += 1;
                    continue;
                }
                graphics.push(PdfGraphicBox {
                    page,
                    x_min: cx_min,
                    y_min: cy_min,
                    x_max: cx_max,
                    y_max: cy_max,
                    kind: "image".into(),
                    order,
                    fill_painted: true,
                    fill_measurable: true,
                    masked: is_masked,
                    fill_opaque: image_alpha >= 1.0 - 1e-9,
                    fill_contours: contours,
                    fill_rule: PdfFillRule::NonZero,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            "use" => {
                let raw_text = svg_attr(attrs, "data-text").ok_or_else(|| {
                    format!("svg page {page} <use> without data-text (vector symbol unsupported)")
                })?;
                let text = unescape_xml_text(&raw_text);
                if text.is_empty() || text.chars().all(|c| c.is_whitespace()) {
                    run_meta = None;
                    order += 1;
                    continue;
                }
                if svg_attr(attrs, "fill").is_some_and(|f| f.trim().eq_ignore_ascii_case("none")) {
                    run_meta = None;
                    order += 1;
                    continue;
                }
                let text_opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} text has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                let text_fill_opacity = match svg_attr(attrs, "fill-opacity") {
                    Some(v) => v.trim().parse::<f64>().map_err(|_| {
                        format!("svg page {page} text has invalid fill-opacity {v:?}")
                    })?,
                    None => 1.0,
                };
                if parent.opacity * text_opacity * text_fill_opacity <= 0.0 {
                    run_meta = None;
                    order += 1;
                    continue;
                }
                let href = svg_attr(attrs, "xlink:href")
                    .or_else(|| svg_attr(attrs, "href"))
                    .ok_or_else(|| format!("svg page {page} text use missing xlink:href"))?;
                let id = href
                    .strip_prefix('#')
                    .ok_or_else(|| format!("svg page {page} unsupported use href {href:?}"))?;
                let glyph_def = font_paths.get(id).ok_or_else(|| {
                    format!("svg page {page} text glyph {id:?} missing from <defs>")
                })?;
                let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg page {page} text"))?
                    .unwrap_or(glyph_def.fill_rule);
                let glyph_masked = is_masked || parent.masked;
                let mut use_matrix = own.unwrap_or(identity);
                if own.is_none() {
                    let ux = match svg_attr(attrs, "x") {
                        Some(v) => parse_svg_len_f64(&v)?,
                        None => 0.0,
                    };
                    let uy = match svg_attr(attrs, "y") {
                        Some(v) => parse_svg_len_f64(&v)?,
                        None => 0.0,
                    };
                    use_matrix = [1.0, 0.0, 0.0, 1.0, ux, uy];
                }
                let matrix = mul_matrix(parent.matrix, use_matrix);
                let contours = transform_contours(&glyph_def.contours, matrix);
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let clip_state =
                    clip_state_for_glyph(&contours, fill_rule, &active_clips, page_w, page_h);
                let origin = {
                    let (ox, oy) = apply_matrix(matrix, 0.0, 0.0);
                    PdfPoint { x: ox, y: oy }
                };
                let dir_len = (matrix[0] * matrix[0] + matrix[1] * matrix[1]).sqrt();
                let dir = if dir_len > 1e-9 {
                    PdfPoint {
                        x: matrix[0] / dir_len,
                        y: matrix[1] / dir_len,
                    }
                } else {
                    PdfPoint { x: 1.0, y: 0.0 }
                };
                let cont = if let Some((rid, prev_o, prev_d, prev_s)) = run_meta {
                    let dx = origin.x - prev_o.x;
                    let dy = origin.y - prev_o.y;
                    let along = dx * prev_d.x + dy * prev_d.y;
                    let perp = (dx * prev_d.y - dy * prev_d.x).abs();
                    let dot = dir.x * prev_d.x + dir.y * prev_d.y;
                    let size_ok = (dir_len - prev_s).abs() <= 0.02 * prev_s.max(1e-6);
                    dot > 0.9995
                        && perp <= 0.35 * prev_s
                        && along >= -0.05 * prev_s
                        && along <= 1.05 * prev_s
                        && size_ok
                        && runs.get(rid).is_some()
                } else {
                    false
                };
                let run_id = if cont {
                    run_meta.unwrap().0
                } else {
                    let rid = runs.len();
                    runs.push(PdfTextRun {
                        run_id: rid,
                        page,
                        order,
                        text: String::new(),
                        x_min,
                        y_min,
                        x_max,
                        y_max,
                    });
                    rid
                };
                if let Some(run) = runs.get_mut(run_id) {
                    run.text.push_str(&text);
                    run.x_min = run.x_min.min(x_min);
                    run.y_min = run.y_min.min(y_min);
                    run.x_max = run.x_max.max(x_max);
                    run.y_max = run.y_max.max(y_max);
                }
                run_meta = Some((run_id, origin, dir, dir_len));
                glyphs.push(PdfGlyphBox {
                    page,
                    order,
                    run_id,
                    text,
                    x_min,
                    y_min,
                    x_max,
                    y_max,
                    contours,
                    fill_rule,
                    masked: glyph_masked,
                    clip_state,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            _ => {}
        }
    }
    if stack.len() != 1 {
        return Err(format!("svg page {page} has unclosed <g> groups"));
    }
    Ok(PdfPageGraphics {
        page,
        width_pt: page_w,
        height_pt: page_h,
        graphics,
        glyphs,
        text_runs: runs,
        strokes,
        unmeasured_strokes,
        unverified_reason: None,
        clip_defs,
    })
}
fn subtract_axis_rect(
    sx0: f64,
    sy0: f64,
    sx1: f64,
    sy1: f64,
    cx0: f64,
    cy0: f64,
    cx1: f64,
    cy1: f64,
) -> Vec<(f64, f64, f64, f64)> {
    let ix0 = sx0.max(cx0);
    let iy0 = sy0.max(cy0);
    let ix1 = sx1.min(cx1);
    let iy1 = sy1.min(cy1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return vec![(sx0, sy0, sx1, sy1)];
    }
    let mut out = Vec::new();
    if ix0 > sx0 {
        out.push((sx0, sy0, ix0, sy1));
    }
    if ix1 < sx1 {
        out.push((ix1, sy0, sx1, sy1));
    }
    if iy0 > sy0 {
        out.push((ix0, sy0, ix1, iy0));
    }
    if iy1 < sy1 {
        out.push((ix0, iy1, ix1, sy1));
    }
    out
}

fn stroke_visible_quads(stroke: &PdfStrokeBox, graphics: &[PdfGraphicBox]) -> Vec<Vec<PdfPoint>> {
    let mut quads = stroke.quads.clone();
    for g in graphics {
        if quads.is_empty() {
            break;
        }
        if g.order <= stroke.order
            || !g.fill_painted
            || !g.fill_measurable
            || g.masked
            || !g.fill_opaque
        {
            continue;
        }
        if !(g.x_min < stroke.x_max
            && stroke.x_min < g.x_max
            && g.y_min < stroke.y_max
            && stroke.y_min < g.y_max)
        {
            continue;
        }
        let occluder_rect = if g.fill_contours.len() == 1 {
            is_axis_aligned_rect_contour(&g.fill_contours[0])
        } else {
            None
        };
        let mut next = Vec::new();
        for quad in quads {
            if let Some((sx0, sy0, sx1, sy1)) = is_axis_aligned_rect_contour(&quad) {
                if let Some((cx0, cy0, cx1, cy1)) = occluder_rect {
                    for (a, b, c, d) in subtract_axis_rect(sx0, sy0, sx1, sy1, cx0, cy0, cx1, cy1) {
                        if c > a && d > b {
                            next.push(
                                rect_contours(a, b, c, d)
                                    .into_iter()
                                    .next()
                                    .unwrap_or_default(),
                            );
                        }
                    }
                    continue;
                }
            }
            let quad_contours = vec![quad.clone()];
            let inside = quad
                .iter()
                .all(|pt| point_in_any_contour(&g.fill_contours, g.fill_rule, *pt))
                && !contours_edges_cross(&quad_contours, &g.fill_contours);
            if !inside {
                next.push(quad);
            }
        }
        quads = next;
    }
    quads
}

/// Deterministic visible-ink, paint-order and clip aware audit over `mutool draw -F svg`
/// geometry (`<use data-text>` glyph outlines, filled shapes, axis-aligned stroked lines).
///
/// Detects with zero area threshold (any positive ink intersection counts):
/// - `graphic_text_overlaps`: fill/stroke painted after text covering glyph ink; text painted
///   after a non-containing fill; horizontal/vertical strokes crossing any label ink
/// - `text_text_overlaps`: distinct text runs whose glyph ink outlines intersect
/// - `graphic_graphic_overlaps`: later raster image over non-contained earlier art
/// - `graphic_text_clipped`: glyph ink cut by a clip-path or the page boundary
/// - `pdf_graphic_geometry_unverified`: unparseable page or geometry that cannot be measured
pub fn audit_pdf_graphic_overlaps(xml: &str, svg_pages: &[PdfPageGraphics]) -> Value {
    let pages = parse_pdftotext_bbox_xml(xml);
    let mut graphics_by_page: std::collections::HashMap<usize, &PdfPageGraphics> =
        std::collections::HashMap::new();
    for p in svg_pages {
        graphics_by_page.insert(p.page, p);
    }

    let mut graphic_text_overlaps: Vec<Value> = Vec::new();
    let mut graphic_graphic_overlaps: Vec<Value> = Vec::new();
    let mut text_text_overlaps: Vec<Value> = Vec::new();
    let mut clipped_texts: Vec<Value> = Vec::new();
    let mut blocking_errors: Vec<String> = Vec::new();
    let mut unverified = false;

    // Raster-over-graphic collisions: only a raster painted later can occlude earlier art.
    for gp in svg_pages {
        if gp.unverified_reason.is_some() {
            continue;
        }
        let n = gp.graphics.len();
        for i in 0..n {
            let a = &gp.graphics[i];
            if a.area() <= 0.0 {
                continue;
            }
            for j in (i + 1)..n {
                let b = &gp.graphics[j];
                if b.area() <= 0.0 {
                    continue;
                }
                if a.kind != "image" && b.kind != "image" {
                    continue;
                }
                if b.kind != "image" {
                    continue;
                }
                let inter = rect_intersection_area(
                    a.x_min, a.y_min, a.x_max, a.y_max, b.x_min, b.y_min, b.x_max, b.y_max,
                );
                if inter <= 0.0 {
                    continue;
                }
                if a.kind != "image"
                    && a.x_min <= b.x_min + 1e-9
                    && a.y_min <= b.y_min + 1e-9
                    && a.x_max + 1e-9 >= b.x_max
                    && a.y_max + 1e-9 >= b.y_max
                {
                    continue;
                }
                if a.masked || b.masked {
                    unverified = true;
                    blocking_errors.push(format!(
                        "[pdf_graphic_geometry_unverified] page {}: masked raster participates in a graphic overlap (area={:.2}pt^2); soft-mask alpha is not measurable from SVG geometry",
                        gp.page, inter
                    ));
                    continue;
                }
                let min_area = a.area().min(b.area()).max(1e-9);
                let ratio = inter / min_area;
                let item = json!({
                    "page": gp.page,
                    "graphic_a_kind": a.kind,
                    "graphic_b_kind": b.kind,
                    "overlap_area_pt2": (inter * 100.0).round() / 100.0,
                    "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                });
                blocking_errors.push(format!(
                    "[graphic_graphic_overlaps] page {}: later-painted {} overlaps {} (area={:.2}pt^2 ratio={:.3})",
                    gp.page, b.kind, a.kind, inter, ratio
                ));
                graphic_graphic_overlaps.push(item);
            }
        }
    }

    let xml_by_page: std::collections::HashMap<usize, &PdfPageBoxes> =
        pages.iter().map(|p| (p.page, p)).collect();
    for pg in &pages {
        if graphics_by_page.contains_key(&pg.page) {
            continue;
        }
        if pg.words.iter().any(|w| !w.text.trim().is_empty()) {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: text exists but mutool SVG graphics were not parsed",
                pg.page
            ));
        }
    }

    for gp in svg_pages {
        if let Some(reason) = &gp.unverified_reason {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: mutool SVG page could not be measured: {reason}",
                gp.page
            ));
            continue;
        }
        let pg_opt = xml_by_page.get(&gp.page).copied();
        if pg_opt.is_none()
            && (!gp.glyphs.is_empty() || !gp.graphics.is_empty() || !gp.strokes.is_empty())
        {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: mutool SVG content has no pdftotext bbox page to verify against",
                gp.page
            ));
        }
        let has_text = pg_opt
            .map(|pg| pg.words.iter().any(|w| !w.text.trim().is_empty()))
            .unwrap_or(false);
        if has_text && gp.glyphs.is_empty() {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: text exists but mutool SVG exposed no glyph geometry; cannot verify paint-order occlusion or clipping",
                gp.page
            ));
            continue;
        }
        for note in &gp.unmeasured_strokes {
            let overlaps_text = gp.glyphs.iter().any(|g| {
                g.clip_state != PdfClipState::FullyClipped
                    && note.x_min < g.x_max
                    && g.x_min < note.x_max
                    && note.y_min < g.y_max
                    && g.y_min < note.y_max
            });
            if overlaps_text {
                unverified = true;
                blocking_errors.push(format!(
                    "[pdf_graphic_geometry_unverified] page {}: {} (overlaps text bounds)",
                    gp.page, note.reason
                ));
            }
        }

        let run_glyph_total = |run_id: usize| -> usize {
            gp.glyphs
                .iter()
                .filter(|g| g.run_id == run_id && g.clip_state != PdfClipState::FullyClipped)
                .count()
                .max(1)
        };

        let mut glyph_tris_cache: Vec<Option<Vec<SignedTri>>> = vec![None; gp.glyphs.len()];
        let mut graphic_tris_cache: Vec<Option<Vec<SignedTri>>> = vec![None; gp.graphics.len()];
        let mut stroke_tris_cache: Vec<Option<Vec<SignedTri>>> = Vec::new();

        // Masked text has unmeasurable alpha: fail closed instead of treating it as visible ink.
        for (gi, glyph) in gp.glyphs.iter().enumerate() {
            if glyph.masked {
                unverified = true;
                blocking_errors.push(format!(
                    "[pdf_graphic_geometry_unverified] page {}: text {:?} is inside a soft mask (alpha not measurable; glyph {})",
                    gp.page, glyph.text, gi
                ));
            }
        }

        // Visible text-text ink collisions, including glyphs inside the same painted run
        // (overprinted/duplicate glyphs can be chained into one run). Zero area threshold.
        let mut text_pair_hits: std::collections::BTreeMap<(usize, usize), (f64, usize)> =
            std::collections::BTreeMap::new();
        for ga_i in 0..gp.glyphs.len() {
            let ga = &gp.glyphs[ga_i];
            if ga.masked || ga.clip_state == PdfClipState::FullyClipped {
                continue;
            }
            for gb_i in (ga_i + 1)..gp.glyphs.len() {
                let gb = &gp.glyphs[gb_i];
                if gb.masked || gb.clip_state == PdfClipState::FullyClipped {
                    continue;
                }
                if ga.x_min >= gb.x_max
                    || gb.x_min >= ga.x_max
                    || ga.y_min >= gb.y_max
                    || gb.y_min >= ga.y_max
                {
                    continue;
                }
                if glyph_tris_cache[ga_i].is_none() {
                    glyph_tris_cache[ga_i] = Some(triangulate_contours(&ga.contours, ga.fill_rule));
                }
                if glyph_tris_cache[gb_i].is_none() {
                    glyph_tris_cache[gb_i] = Some(triangulate_contours(&gb.contours, gb.fill_rule));
                }
                let ta = glyph_tris_cache[ga_i].as_ref().unwrap();
                let tb = glyph_tris_cache[gb_i].as_ref().unwrap();
                let inter = clipped_shape_intersection_area(
                    ta,
                    tb,
                    &gp.clip_defs,
                    &ga.clip_idxs,
                    &gb.clip_idxs,
                );
                if inter > 0.0 {
                    let key = if ga.run_id <= gb.run_id {
                        (ga.run_id, gb.run_id)
                    } else {
                        (gb.run_id, ga.run_id)
                    };
                    let entry = text_pair_hits.entry(key).or_insert((0.0, 0));
                    entry.0 += inter;
                    entry.1 += 1;
                }
            }
        }
        for ((ra, rb), (area, hit_glyph_pairs)) in text_pair_hits {
            let (Some(a), Some(b)) = (
                gp.text_runs.iter().find(|r| r.run_id == ra),
                gp.text_runs.iter().find(|r| r.run_id == rb),
            ) else {
                continue;
            };
            let box_area = ((a.x_max - a.x_min) * (a.y_max - a.y_min))
                .min((b.x_max - b.x_min) * (b.y_max - b.y_min))
                .max(1e-9);
            let ratio = area / box_area;
            let item = json!({
                "page": gp.page,
                "text_a": a.text,
                "text_b": b.text,
                "word_a": a.text,
                "word_b": b.text,
                "overlap_area_pt2": (area * 10000.0).round() / 10000.0,
                "overlap_ratio": (ratio * 10000.0).round() / 10000.0,
                "glyph_pairs": hit_glyph_pairs,
            });
            blocking_errors.push(format!(
                "[text_text_overlaps] page {}: text {:?} overlaps text {:?} (ink area={:.4}pt^2, glyph_pairs={})",
                gp.page, a.text, b.text, area, hit_glyph_pairs
            ));
            text_text_overlaps.push(item);
        }

        // Fill-based graphic/text interactions: later fill occludes text; an earlier fill
        // partially overlapping a label is a text-on-graphic collision unless the fill is the
        // label's own backdrop (the run's center lies inside it, e.g. a card/panel/swatch).
        let run_centers: std::collections::HashMap<usize, PdfPoint> = gp
            .text_runs
            .iter()
            .map(|r| {
                (
                    r.run_id,
                    PdfPoint {
                        x: 0.5 * (r.x_min + r.x_max),
                        y: 0.5 * (r.y_min + r.y_max),
                    },
                )
            })
            .collect();
        let mut fill_hits: std::collections::BTreeMap<
            (usize, bool),
            (f64, std::collections::BTreeSet<usize>, String),
        > = std::collections::BTreeMap::new();
        let mut flagged_fill_unverified: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        let mut backdrop_cache: std::collections::HashMap<(usize, usize), bool> =
            std::collections::HashMap::new();
        for (gi, glyph) in gp.glyphs.iter().enumerate() {
            if glyph.clip_state == PdfClipState::FullyClipped || glyph.masked {
                continue;
            }
            for (gj, g) in gp.graphics.iter().enumerate() {
                if !g.fill_painted || g.area() <= 0.0 {
                    continue;
                }
                let after_text = g.order > glyph.order;
                if !after_text && g.order == glyph.order {
                    continue;
                }
                if !(g.x_min < glyph.x_max
                    && glyph.x_min < g.x_max
                    && g.y_min < glyph.y_max
                    && glyph.y_min < g.y_max)
                {
                    continue;
                }
                if g.masked || !g.fill_measurable {
                    if flagged_fill_unverified.insert(gj) {
                        unverified = true;
                        let why = if g.masked {
                            "inside a soft mask (alpha not measurable)"
                        } else {
                            "painted with a pattern/gradient fill (solid alpha not measurable)"
                        };
                        blocking_errors.push(format!(
                            "[pdf_graphic_geometry_unverified] page {}: {} overlaps text bounds and is {}",
                            gp.page, g.kind, why
                        ));
                    }
                    continue;
                }
                if !after_text {
                    let run_id = glyph.run_id;
                    let backdrop = *backdrop_cache.entry((run_id, gj)).or_insert_with(|| {
                        run_centers.get(&run_id).is_some_and(|c| {
                            point_in_any_contour(&g.fill_contours, g.fill_rule, *c)
                        })
                    });
                    if backdrop {
                        continue;
                    }
                }
                if glyph_tris_cache[gi].is_none() {
                    glyph_tris_cache[gi] =
                        Some(triangulate_contours(&glyph.contours, glyph.fill_rule));
                }
                if graphic_tris_cache[gj].is_none() {
                    graphic_tris_cache[gj] =
                        Some(triangulate_contours(&g.fill_contours, g.fill_rule));
                }
                let gt = glyph_tris_cache[gi].as_ref().unwrap();
                let ft = graphic_tris_cache[gj].as_ref().unwrap();
                let inter = clipped_shape_intersection_area(
                    gt,
                    ft,
                    &gp.clip_defs,
                    &glyph.clip_idxs,
                    &g.clip_idxs,
                );
                if inter > 0.0 {
                    let entry = fill_hits
                        .entry((glyph.run_id, after_text))
                        .or_insert_with(|| {
                            (0.0, std::collections::BTreeSet::new(), g.kind.clone())
                        });
                    entry.0 += inter;
                    entry.1.insert(gi);
                }
            }
        }
        for ((run_id, painted_after_text), (area, covered_glyphs, kind)) in fill_hits {
            let word = gp
                .text_runs
                .iter()
                .find(|r| r.run_id == run_id)
                .map(|r| r.text.clone())
                .unwrap_or_else(|| format!("glyph-run-{run_id}"));
            let total_glyphs = run_glyph_total(run_id);
            let ratio = covered_glyphs.len() as f64 / total_glyphs as f64;
            let item = json!({
                "page": gp.page,
                "graphic_kind": kind,
                "word": word,
                "overlap_area_pt2": (area * 100.0).round() / 100.0,
                "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                "painted_after_text": painted_after_text,
            });
            if painted_after_text {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: {} painted after text covers word {:?} (glyphs={}/{}, area={:.3}pt^2 ratio={:.3})",
                    gp.page, kind, word, covered_glyphs.len(), total_glyphs, area, ratio
                ));
            } else {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: text painted after {} overlaps word {:?} (glyphs={}/{}, area={:.3}pt^2 ratio={:.3})",
                    gp.page, kind, word, covered_glyphs.len(), total_glyphs, area, ratio
                ));
            }
            graphic_text_overlaps.push(item);
        }

        // Axis-aligned stroke collisions against visible glyph ink (visible ink, stroke width,
        // clip and paint order all applied; any label text, numeric or not). Later opaque fills
        // (e.g. opaque white label backing boxes) hide the earlier stroke portions.
        let mut visible_strokes: Vec<PdfStrokeBox> = Vec::new();
        for stroke in &gp.strokes {
            for quad in stroke_visible_quads(stroke, &gp.graphics) {
                let Some((x0, y0, x1, y1)) = contours_bbox(std::slice::from_ref(&quad)) else {
                    continue;
                };
                let mut visible = stroke.clone();
                if visible.orientation == "vertical" {
                    let x = 0.5 * (x0 + x1);
                    visible.centerline = [PdfPoint { x, y: y0 }, PdfPoint { x, y: y1 }];
                } else {
                    let y = 0.5 * (y0 + y1);
                    visible.centerline = [PdfPoint { x: x0, y }, PdfPoint { x: x1, y }];
                }
                visible.quads = vec![quad];
                visible.x_min = x0;
                visible.y_min = y0;
                visible.x_max = x1;
                visible.y_max = y1;
                visible_strokes.push(visible);
            }
        }
        stroke_tris_cache.resize(visible_strokes.len(), None);
        let mut stroke_hits: std::collections::BTreeMap<
            (usize, String, bool),
            (f64, std::collections::BTreeSet<usize>),
        > = std::collections::BTreeMap::new();
        let mut flagged_stroke_unverified: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        for (gi, glyph) in gp.glyphs.iter().enumerate() {
            if glyph.clip_state == PdfClipState::FullyClipped || glyph.masked {
                continue;
            }
            for (si, stroke) in visible_strokes.iter().enumerate() {
                if !(stroke.x_min < glyph.x_max
                    && glyph.x_min < stroke.x_max
                    && stroke.y_min < glyph.y_max
                    && glyph.y_min < stroke.y_max)
                {
                    continue;
                }
                if glyph_tris_cache[gi].is_none() {
                    glyph_tris_cache[gi] =
                        Some(triangulate_contours(&glyph.contours, glyph.fill_rule));
                }
                if stroke_tris_cache[si].is_none() {
                    let quads: Vec<Vec<PdfPoint>> = stroke.quads.clone();
                    stroke_tris_cache[si] =
                        Some(triangulate_contours(&quads, PdfFillRule::EvenOdd));
                }
                let gt = glyph_tris_cache[gi].as_ref().unwrap();
                let st = stroke_tris_cache[si].as_ref().unwrap();
                let inter =
                    clipped_shape_intersection_area(gt, st, &gp.clip_defs, &glyph.clip_idxs, &[]);
                if inter > 0.0 {
                    if stroke.masked {
                        if flagged_stroke_unverified.insert(si) {
                            unverified = true;
                            blocking_errors.push(format!(
                                "[pdf_graphic_geometry_unverified] page {}: {} stroke crossing text is inside a soft mask (alpha not measurable)",
                                gp.page, stroke.orientation
                            ));
                        }
                        continue;
                    }
                    let after_text = stroke.order > glyph.order;
                    let entry = stroke_hits
                        .entry((glyph.run_id, stroke.orientation.clone(), after_text))
                        .or_insert_with(|| (0.0, std::collections::BTreeSet::new()));
                    entry.0 += inter;
                    entry.1.insert(gi);
                }
            }
        }
        for ((run_id, orientation, painted_after_text), (area, hit_glyphs)) in stroke_hits {
            let word = gp
                .text_runs
                .iter()
                .find(|r| r.run_id == run_id)
                .map(|r| r.text.clone())
                .unwrap_or_else(|| format!("glyph-run-{run_id}"));
            let total_glyphs = run_glyph_total(run_id);
            let ratio = hit_glyphs.len() as f64 / total_glyphs as f64;
            let graphic_kind = format!("{orientation}_stroke");
            let item = json!({
                "page": gp.page,
                "graphic_kind": graphic_kind,
                "word": word,
                "overlap_area_pt2": (area * 1000.0).round() / 1000.0,
                "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                "painted_after_text": painted_after_text,
            });
            if painted_after_text {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: {} stroke painted after text crosses word {:?} (glyphs={}/{}, ink area={:.4}pt^2 ratio={:.3})",
                    gp.page, orientation, word, hit_glyphs.len(), total_glyphs, area, ratio
                ));
            } else {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: {} stroke crosses word {:?} (glyphs={}/{}, ink area={:.4}pt^2 ratio={:.3})",
                    gp.page, orientation, word, hit_glyphs.len(), total_glyphs, area, ratio
                ));
            }
            graphic_text_overlaps.push(item);
        }

        // Clipping: glyph ink cut by a clip-path or page edge.
        for run in &gp.text_runs {
            let run_glyphs: Vec<&PdfGlyphBox> = gp
                .glyphs
                .iter()
                .filter(|g| g.run_id == run.run_id)
                .collect();
            if run_glyphs.is_empty() {
                continue;
            }
            let partial = run_glyphs
                .iter()
                .filter(|g| g.clip_state == PdfClipState::PartiallyClipped)
                .count();
            let hidden = run_glyphs
                .iter()
                .filter(|g| g.clip_state == PdfClipState::FullyClipped)
                .count();
            let clipped = partial + hidden;
            if clipped == 0 {
                continue;
            }
            let fully = hidden == run_glyphs.len();
            let item = json!({
                "page": gp.page,
                "word": run.text,
                "glyph_count": run_glyphs.len(),
                "clipped_glyphs": clipped,
                "fully_clipped": fully,
            });
            blocking_errors.push(format!(
                "[graphic_text_clipped] page {}: text {:?} is {} ({} of {} glyphs outside clip/page bounds)",
                gp.page,
                run.text,
                if fully { "completely clipped" } else { "clipped" },
                clipped,
                run_glyphs.len()
            ));
            clipped_texts.push(item);
        }
    }

    let passed = blocking_errors.is_empty();
    let total_graphic_overlaps = graphic_text_overlaps.len()
        + graphic_graphic_overlaps.len()
        + text_text_overlaps.len()
        + clipped_texts.len();
    json!({
        "passed": passed,
        "unverified": unverified,
        "graphic_pages_checked": svg_pages.len(),
        "total_graphic_overlaps": total_graphic_overlaps,
        "graphic_text_overlaps": graphic_text_overlaps,
        "graphic_graphic_overlaps": graphic_graphic_overlaps,
        "text_text_overlaps": text_text_overlaps,
        "clipped_texts": clipped_texts,
        "blocking_errors": blocking_errors,
    })
}

/// Parse `mutool draw -F svg` output into per-page graphic bounding boxes.
///
/// Accepts either a single SVG document (one page) or concatenated SVG documents.
/// Returns an error for malformed/unparseable input so callers can fail closed
/// with `pdf_graphic_geometry_unverified`.
pub fn parse_mutool_svg_graphics(svg: &str) -> Result<Vec<PdfPageGraphics>, String> {
    static SVG_RE: OnceLock<Regex> = OnceLock::new();
    static WIDTH_RE: OnceLock<Regex> = OnceLock::new();
    static HEIGHT_RE: OnceLock<Regex> = OnceLock::new();
    let svg_re = SVG_RE.get_or_init(|| {
        Regex::new(r#"(?s)<svg\b([^>]*)>(.*?)</svg>"#).expect("static svg page regex")
    });
    let width_re =
        WIDTH_RE.get_or_init(|| Regex::new(r#"width="([^"]+)""#).expect("static width regex"));
    let height_re =
        HEIGHT_RE.get_or_init(|| Regex::new(r#"height="([^"]+)""#).expect("static height regex"));

    let trimmed = svg.trim();
    if trimmed.is_empty() {
        return Err("mutool draw -F svg returned empty output".to_string());
    }
    let mut pages = Vec::new();
    for (idx, cap) in svg_re.captures_iter(svg).enumerate() {
        let attrs = &cap[1];
        let body = &cap[2];
        let page = idx + 1;
        let width_pt = width_re
            .captures(attrs)
            .and_then(|c| parse_svg_len_pt(&c[1]));
        let height_pt = height_re
            .captures(attrs)
            .and_then(|c| parse_svg_len_pt(&c[1]));
        let header_err = match (width_pt, height_pt) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => None,
            _ => Some(format!(
                "svg page {page} has missing/invalid width or height"
            )),
        };
        let page_result = match header_err {
            Some(err) => Err(err),
            None => parse_svg_page_geometry(body, page, width_pt.unwrap(), height_pt.unwrap()),
        };
        let (width_pt, height_pt) = (width_pt.unwrap_or(0.0), height_pt.unwrap_or(0.0));
        match page_result {
            Ok(p) => {
                pages.push(p);
            }
            Err(err) => {
                pages.push(PdfPageGraphics {
                    page,
                    width_pt,
                    height_pt,
                    graphics: Vec::new(),
                    glyphs: Vec::new(),
                    text_runs: Vec::new(),
                    strokes: Vec::new(),
                    unmeasured_strokes: Vec::new(),
                    unverified_reason: Some(err),
                    clip_defs: Vec::new(),
                });
            }
        }
    }
    if pages.is_empty() {
        return Err("mutool draw -F svg output contained no <svg> page root".to_string());
    }
    Ok(pages)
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
                // Filter genuine inline math sub/superscripts, adjacent kerning on the same line,
                // and OpenType ascender/descender em-box leading between adjacent lines
                // (e.g. Inter/DejaVu hhea em-box height exceeds ink height by ~1.5x, causing
                // non-touching consecutive lines at normal line-height to touch by < 35%).
                let min_w = a.width().min(b.width());
                let min_h = a.height().min(b.height());
                if a.line_id == b.line_id {
                    if ix < 0.40 * min_w || iy < 0.40 * min_h {
                        continue;
                    }
                } else if iy < 0.35 * min_h {
                    continue;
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
