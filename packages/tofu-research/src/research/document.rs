//! Pure gates for the native document (paper) pipeline: LaTeX syntax,
//! numeric provenance, citation keys, outline/dossier/evidence gates and
//! the lexicographic review-badness measure driving monotonic revision.
//! The resident executor owns model calls and file writes; every stage
//! boundary here is deterministic and unit-tested.

use regex::Regex;
use serde_json::{json, Value};
use std::cell::OnceCell;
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
            | "aligned"
            | "alignat"
            | "alignat*"
            | "alignedat"
            | "alignedat*"
            | "gather"
            | "gather*"
            | "gathered"
            | "multline"
            | "multline*"
            | "flalign"
            | "flalign*"
            | "eqnarray"
            | "eqnarray*"
            | "split"
            | "cases"
            | "dcases"
            | "dcases*"
            | "rcases"
            | "subarray"
            | "math"
            | "displaymath"
    )
}

fn is_citation_command(name: &str) -> bool {
    name.starts_with("cite")
        || name.starts_with("Cite")
        || matches!(
            name,
            "parencite" | "textcite" | "autocite" | "footcite" | "smartcite" | "supercite"
        )
}

fn is_underscore_safe_command(name: &str) -> bool {
    is_citation_command(name)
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
                let is_numeric_pct = !at_line_start && i > 0 && bytes[i - 1].is_ascii_digit();
                if is_numeric_pct {
                    if !in_math {
                        errors.push(
                            "bare % in prose (comments out the rest of the line) - escape as \\%"
                                .to_string(),
                        );
                    }
                    i += 1;
                } else {
                    // Genuine LaTeX comment (full-line, trailing `\end{minipage}%`, or inline `% note`): skip to newline.
                    while i < bytes.len() && bytes[i] != b'\n' {
                        i += 1;
                    }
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
    is_citation_command(name)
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
        .expect("valid static regex: latex_dim")
    });
    for m in re_dim.find_iter(&work) {
        blank(m.start(), m.end());
    }

    static RE_ARRAYSTRETCH: OnceLock<Regex> = OnceLock::new();
    let re_arr = RE_ARRAYSTRETCH.get_or_init(|| {
        Regex::new(
            r"\\(?:renewcommand\s*\{?\s*\\arraystretch\s*\}?|def\s*\\arraystretch)\s*\{[^{}]*\}",
        )
        .expect("valid static regex: latex_arraystretch")
    });
    for m in re_arr.find_iter(&work) {
        blank(m.start(), m.end());
    }

    static RE_LINEBREAK_OPT: OnceLock<Regex> = OnceLock::new();
    let re_lb = RE_LINEBREAK_OPT.get_or_init(|| {
        Regex::new(r"\\\\\*?\s*\[[^\]]*\]").expect("valid static regex: latex_linebreak_opt")
    });
    for m in re_lb.find_iter(&work) {
        blank(m.start(), m.end());
    }

    // 3. Blank non-content command arguments and optional [...] brackets.
    static RE_CMD: OnceLock<Regex> = OnceLock::new();
    let re_cmd = RE_CMD
        .get_or_init(|| Regex::new(r"\\([A-Za-z@]+)\*?").expect("valid static regex: latex_cmd"));
    let bytes = work.as_bytes();
    for caps in re_cmd.captures_iter(&work) {
        let Some(full) = caps.get(0) else {
            continue;
        };
        let Some(name_match) = caps.get(1) else {
            continue;
        };
        let name = name_match.as_str();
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

    // 4. Blank structural cross-references & inline contribution indices so
    // `Section 3`, `Theorem 1`, `Figure 2`, `Eq. (4)`, `Appendix A.1`, and `(1)~... (2)~...`
    // NEVER trigger false unsourced-number rejections while keeping ALL empirical metrics gated.
    static RE_STRUCT_REF: OnceLock<Regex> = OnceLock::new();
    let re_struct = RE_STRUCT_REF.get_or_init(|| {
        Regex::new(
            r"(?i)\b(?:Section|Sections|Sec\.|Secs\.|Figure|Figures|Fig\.|Figs\.|Table|Tables|Tab\.|Tabs\.|Equation|Equations|Eq\.|Eqs\.|Theorem|Thm\.|Proposition|Prop\.|Lemma|Corollary|Definition|Def\.|Algorithm|Alg\.|Appendix|App\.|Step|Steps|Stage|Stages|Phase|Part|Round|Branch|Finding|Claim|Contribution|RQ|Q)\s*~?\s*\(?\s*[A-Za-z]?\d+(?:\.\d+)*(?:\s*(?:--|–|-|and|,)\s*[A-Za-z]?\d+(?:\.\d+)*)*\s*\)?",
        )
        .expect("valid static regex: latex_struct_ref")
    });
    let out = re_struct.replace_all(&out, " ").into_owned();

    // Blank inline enumerated list markers `(1)`, `(2)`, `(3)`, `(4)`, `(5)` when followed by whitespace/`~` + letter.
    static RE_ENUM_ITEM: OnceLock<Regex> = OnceLock::new();
    let re_enum = RE_ENUM_ITEM.get_or_init(|| {
        Regex::new(r"\(\s*[1-5]\s*\)(?:~|\s+)").expect("valid static regex: latex_enum_item")
    });
    let out = re_enum.replace_all(&out, " ").into_owned();

    // 5. Inside math mode, blank pure algebraic/indexing small constants (`0`, `1`, `2`, `-1`, `1/2`,
    // `^{-1/2}`, `_{0}`, `_{i=1}`, `O(1)`, `O(n^2)`, `L_2`, `\ell_1`, `t+1`, `t-1`) while STILL
    // preserving empirical decimals/metrics inside math (e.g. `$82.1\%$`, `$2.9\times$`, `$14.2$`).
    blank_algebraic_math_constants(&out)
}

fn blank_algebraic_math_constants(text: &str) -> String {
    static RE_MATH_ALGEBRA: OnceLock<Regex> = OnceLock::new();
    let re_alg = RE_MATH_ALGEBRA.get_or_init(|| {
        Regex::new(
            r"[\^_]\{[^{}]*\}|[\^_][0-9]|\\(?:mathcal|mathrm|text|operatorname)\{[Oo]\}\s*\(\s*[0-9]+\s*\)|(?:\b[Ll]|\\ell)\s*_?\s*[12]\b|(?:^|[^0-9.])(?:0|1|2)(?:$|[^0-9.])",
        )
        .expect("valid static regex: math_algebra")
    });

    let mut out = String::with_capacity(text.len());
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    let mut i = 0usize;

    let clean_math = |span: &str| -> String {
        let mut s = span.to_string();
        // Repeat twice because adjacent single-char boundaries can overlap.
        for _ in 0..2 {
            s = re_alg
                .replace_all(&s, |caps: &regex::Captures<'_>| {
                    let m = caps.get(0).map_or("", |mat| mat.as_str());
                    // Preserve leading/trailing boundary non-digit chars in the last branch.
                    let mut rep = String::with_capacity(m.len());
                    for ch in m.chars() {
                        if ch.is_ascii_digit() {
                            rep.push(' ');
                        } else {
                            rep.push(ch);
                        }
                    }
                    rep
                })
                .into_owned();
        }
        s
    };

    while i < n {
        let (byte_i, ch) = chars[i];
        let escaped = i > 0 && chars[i - 1].1 == '\\';
        // Check for math environment `\begin{equation|align|...}`
        if ch == '\\' && text[byte_i..].starts_with("\\begin{") {
            if let Some(rel_close) = text[byte_i + 7..].find('}') {
                let env = &text[byte_i + 7..byte_i + 7 + rel_close];
                if is_math_env(env) {
                    let end_tag = format!("\\end{{{env}}}");
                    if let Some(rel_end) = text[byte_i..].find(&end_tag) {
                        let end_byte = byte_i + rel_end + end_tag.len();
                        let inner_start = byte_i + 7 + rel_close + 1;
                        let inner_end = byte_i + rel_end;
                        out.push_str(&text[byte_i..inner_start]);
                        out.push_str(&clean_math(&text[inner_start..inner_end]));
                        out.push_str(&end_tag);
                        while i < n && chars[i].0 < end_byte {
                            i += 1;
                        }
                        continue;
                    }
                }
            }
        }
        // Check for `\[ ... \]`
        if ch == '\\' && i + 1 < n && chars[i + 1].1 == '[' {
            if let Some(rel_end) = text[byte_i + 2..].find("\\]") {
                let inner_end = byte_i + 2 + rel_end;
                out.push_str("\\[");
                out.push_str(&clean_math(&text[byte_i + 2..inner_end]));
                out.push_str("\\]");
                let end_byte = inner_end + 2;
                while i < n && chars[i].0 < end_byte {
                    i += 1;
                }
                continue;
            }
        }
        // Check for `$ ... $` or `$$ ... $$`
        if ch == '$' && !escaped {
            let is_double = i + 1 < n && chars[i + 1].1 == '$';
            let delim_len = if is_double { 2 } else { 1 };
            let start_idx = i + delim_len;
            let mut j = start_idx;
            let mut found = None;
            while j < n {
                if !is_double && chars[j].1 == '\n' {
                    break;
                }
                if chars[j].1 == '\\' && j + 1 < n {
                    j += 2;
                    continue;
                }
                if chars[j].1 == '$' && (!is_double || (j + 1 < n && chars[j + 1].1 == '$')) {
                    found = Some(j);
                    break;
                }
                j += 1;
            }
            if let Some(end_j) = found {
                let inner_start = chars[start_idx].0;
                let inner_end = chars[end_j].0;
                out.push_str(if is_double { "$$" } else { "$" });
                out.push_str(&clean_math(&text[inner_start..inner_end]));
                out.push_str(if is_double { "$$" } else { "$" });
                i = end_j + delim_len;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn numbers_in(text: &str, expand_suffixes: bool) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let starts_number = c.is_ascii_digit()
            || (c == '.' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit());
        if starts_number {
            // Skip digits embedded in names (BF16, GPT-2, model_v3, Llama-3.1-8B).
            let prev = if i > 0 { Some(chars[i - 1]) } else { None };
            let embedded = prev.is_some_and(|p| p.is_alphanumeric() || p == '_');
            let start = i;
            while i < chars.len()
                && (chars[i].is_ascii_digit() || chars[i] == '.' || chars[i] == ',')
            {
                i += 1;
            }
            // Check optional magnitude suffix immediately following the numeral (e.g., 128K, 1.5M, 8B).
            let suffix = if i < chars.len()
                && matches!(chars[i], 'K' | 'k' | 'M' | 'B')
                && (i + 1 >= chars.len() || !chars[i + 1].is_ascii_alphabetic())
            {
                let s = chars[i];
                i += 1;
                Some(s)
            } else {
                None
            };
            if !embedded {
                let raw: String = chars[start..if suffix.is_some() { i - 1 } else { i }]
                    .iter()
                    .collect();
                let cleaned = raw.trim_end_matches(['.', ',']).replace(',', "");
                if !cleaned.is_empty() && cleaned != "." {
                    out.push(cleaned.clone());
                    if expand_suffixes {
                        if let Some(suf) = suffix {
                            if let Ok(v) = cleaned.parse::<f64>() {
                                let mult = match suf {
                                    'K' | 'k' => 1_000.0,
                                    'M' => 1_000_000.0,
                                    'B' => 1_000_000_000.0,
                                    _ => 1.0,
                                };
                                let scaled = v * mult;
                                if scaled.is_finite() {
                                    out.push(format!("{scaled:.0}"));
                                }
                                // Context lengths in ML papers (`8K`, `16K`, `32K`, `64K`, `128K`)
                                // also correspond to binary powers (`v * 1024`).
                                if matches!(suf, 'K' | 'k') {
                                    let bin_scaled = v * 1024.0;
                                    if bin_scaled.is_finite() {
                                        out.push(format!("{bin_scaled:.0}"));
                                    }
                                }
                            }
                        }
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    out
}

fn rounded_eq(val: f64, needle: f64, factor: f64) -> bool {
    val.is_finite() && ((val * factor).round() / factor - needle).abs() < 1e-9
}

fn number_matches(needle: &str, sources: &NumberSources<'_>) -> bool {
    // Exact, rounded-source at written precision (0.8734 -> 0.873),
    // fraction<->percent restatement (0.87 <-> 87%), magnitude scaling (128 <-> 128000 / 131072),
    // or structurally derived scientific statistic (column/row delta, ratio, % retention, complement, mean).
    let Ok(n) = needle.parse::<f64>() else {
        return false;
    };
    let decimals = needle.split('.').nth(1).map_or(0, |frac| frac.len());
    let factor = 10f64.powi(decimals as i32);

    let direct = sources
        .direct
        .get_or_init(|| {
            sources
                .texts
                .iter()
                .flat_map(|s| numbers_in(s, true))
                .filter_map(|n| n.parse::<f64>().ok())
                .collect()
        })
        .iter()
        .any(|&c| {
            if (c - n).abs() < 1e-9 {
                return true;
            }
            rounded_eq(c, n, factor)
                || rounded_eq(c * 100.0, n, factor)
                || rounded_eq(c / 100.0, n, factor)
                || rounded_eq(c / 1000.0, n, factor)
                || rounded_eq(c * 1000.0, n, factor)
                || rounded_eq(c / 1024.0, n, factor)
                || rounded_eq(c * 1024.0, n, factor)
        });
    if direct {
        return true;
    }
    sources
        .derived
        .get_or_init(|| extract_structured_derived_numbers(&sources.texts))
        .iter()
        .any(|&d| (d - n).abs() < 1e-9 || rounded_eq(d, n, factor))
}

/// Extract deterministic, structurally-valid scientific derivations from evidence sources:
/// - Unary complements (`1 - c`, `100 - c`, `1 - c/100`) and reciprocals (`1/c`, `100/c`)
/// - Same-metric (`Key=Val` / `Key: Val`) groups, markdown pipe-table columns/rows, and same-line groups:
///   pairwise differences `|a - b|`, ratios `a / b`, percentage retentions `100 * a / b`,
///   relative changes `100 * |a - b| / b`, and arithmetic means of comparable unitless scores
/// - Budget/context ratios (`100 * count / K_val` and `K_val / count`)
///
/// Preserves full hallucination detection: arbitrary fabricated metrics not derivable from
/// structured evidence groups are still rejected.
fn extract_structured_derived_numbers(sources: &[&str]) -> Vec<f64> {
    static RE_KV: OnceLock<Regex> = OnceLock::new();
    static RE_K_NUM: OnceLock<Regex> = OnceLock::new();
    static RE_FIRST_NUM: OnceLock<Regex> = OnceLock::new();
    let re_kv = RE_KV.get_or_init(|| {
        Regex::new(r"([A-Za-z0-9][A-Za-z0-9 _/\-]{0,24}?)\s*=\s*(-?\d+(?:\.\d+)?)(?:\s*(?:±|\+/-)\s*\d+(?:\.\d+)?)?(\s*(?:GB|MB|KB|ms/token|ms/tok|ms|s|%|x|×))?")
            .expect("valid static regex: structured_kv")
    });
    let re_k = RE_K_NUM
        .get_or_init(|| Regex::new(r"\b(\d+(?:\.\d+)?)[Kk]\b").expect("valid static regex: k_num"));
    let re_first_num = RE_FIRST_NUM
        .get_or_init(|| Regex::new(r"-?\d+(?:\.\d+)?").expect("valid static regex: first_num"));

    let mut derived: Vec<f64> = Vec::new();
    let mut push_val = |v: f64| {
        if v.is_finite() && (0.0..=1e12).contains(&v) {
            derived.push(v);
        }
    };

    let mut key_groups: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    let mut all_groups: Vec<Vec<f64>> = Vec::new();
    let mut group_means: Vec<f64> = Vec::new();
    let mut k_values: Vec<f64> = Vec::new();
    let mut scalar_counts: Vec<f64> = Vec::new();
    let mut all_score_vals: Vec<f64> = Vec::new();

    for src in sources {
        // 1. Unary transforms on raw corpus numbers
        for raw in numbers_in(src, true) {
            if let Ok(c) = raw.parse::<f64>() {
                if c > 0.0 && c < 1.0 {
                    push_val(1.0 - c);
                }
                if c > 0.0 && c < 100.0 {
                    push_val(100.0 - c);
                    push_val(1.0 - c / 100.0);
                    push_val(100.0 / c);
                }
                if c > 0.0 {
                    push_val(1.0 / c);
                }
                if (2.0..=1_000_000.0).contains(&c) && (c - c.round()).abs() < 1e-9 {
                    scalar_counts.push(c);
                }
            }
        }
        // Collect K-suffixed context/scale values (both decimal and binary K).
        for cap in re_k.captures_iter(src) {
            if let Ok(v) = cap[1].parse::<f64>() {
                k_values.push(v * 1000.0);
                k_values.push(v * 1024.0);
                k_values.push(v);
            }
        }

        // 2. Key=Val bullets & same-line comparable metric groups
        let mut table_rows: Vec<Vec<Option<f64>>> = Vec::new();
        for line in src.lines() {
            let trimmed = line.trim();
            // Markdown pipe table row
            if trimmed.starts_with('|') && trimmed.ends_with('|') {
                let cells: Vec<&str> = trimmed
                    .trim_matches('|')
                    .split('|')
                    .map(str::trim)
                    .collect();
                let is_sep = cells
                    .iter()
                    .all(|c| !c.is_empty() && c.chars().all(|ch| matches!(ch, '-' | ':' | ' ')));
                if !is_sep && cells.len() >= 2 {
                    let parsed_row: Vec<Option<f64>> = cells
                        .iter()
                        .map(|c| {
                            re_first_num
                                .find(c)
                                .and_then(|m| m.as_str().parse::<f64>().ok())
                        })
                        .collect();
                    let row_nums: Vec<f64> = parsed_row.iter().filter_map(|&v| v).collect();
                    if row_nums.len() >= 2 {
                        all_groups.push(row_nums);
                    }
                    table_rows.push(parsed_row);
                }
                continue;
            }

            // Flush any completed markdown table into column groups
            if !table_rows.is_empty() {
                let ncols = table_rows.iter().map(Vec::len).max().unwrap_or(0);
                for c in 0..ncols {
                    let col_vals: Vec<f64> = table_rows
                        .iter()
                        .filter_map(|r| r.get(c).copied().flatten())
                        .collect();
                    if col_vals.len() >= 2 {
                        all_groups.push(col_vals);
                    }
                }
                table_rows.clear();
            }

            // Parse `Key=Val` pairs on the line (e.g. `QA=84.8, Code=80.4, NIAH=99.8, RULER=85.4`)
            let mut line_unitless_vals = Vec::new();
            let mut line_all_kv_vals = Vec::new();
            for cap in re_kv.captures_iter(trimmed) {
                let raw_key = cap[1].trim();
                // Keep only the last token phrase after commas/colons/parens as metric key.
                let clean_key = raw_key
                    .rsplit([',', ':', ';', '('])
                    .next()
                    .unwrap_or(raw_key)
                    .trim()
                    .to_lowercase();
                if let Ok(v) = cap[2].parse::<f64>() {
                    if !clean_key.is_empty() {
                        key_groups.entry(clean_key).or_default().push(v);
                    }
                    line_all_kv_vals.push(v);
                    let has_unit = cap.get(3).is_some_and(|m| !m.as_str().trim().is_empty());
                    if !has_unit && (0.0..=100.0).contains(&v) {
                        line_unitless_vals.push(v);
                        all_score_vals.push(v);
                    }
                }
            }
            if line_unitless_vals.len() >= 2 {
                let mean =
                    line_unitless_vals.iter().sum::<f64>() / (line_unitless_vals.len() as f64);
                push_val(mean);
                group_means.push(mean);
                all_groups.push(line_unitless_vals);
            } else if line_all_kv_vals.len() >= 2 {
                all_groups.push(line_all_kv_vals);
            }
        }
        if !table_rows.is_empty() {
            let ncols = table_rows.iter().map(Vec::len).max().unwrap_or(0);
            for c in 0..ncols {
                let col_vals: Vec<f64> = table_rows
                    .iter()
                    .filter_map(|r| r.get(c).copied().flatten())
                    .collect();
                if col_vals.len() >= 2 {
                    all_groups.push(col_vals);
                }
            }
        }
    }

    for vals in key_groups.into_values() {
        if vals.len() >= 2 {
            all_groups.push(vals);
        }
    }

    // 3. Pairwise arithmetic (`|a - b|`, `a / b`, `100 * a / b`, `100 * |a - b| / b`) + mean per group
    for group in &all_groups {
        if group.len() >= 2 {
            let mean = group.iter().sum::<f64>() / (group.len() as f64);
            push_val(mean);
        }
        for i in 0..group.len() {
            for j in 0..group.len() {
                if i == j {
                    continue;
                }
                let a = group[i];
                let b = group[j];
                push_val((a - b).abs());
                if b.abs() > 1e-12 {
                    push_val(a / b);
                    push_val(100.0 * a / b);
                    push_val(100.0 * (a - b).abs() / b);
                }
            }
        }
    }

    // 4. Gaps between a derived row/oracle mean (e.g. oracle mean 87.6) and comparable [0,100] scores
    for &m in &group_means {
        for &s in &all_score_vals {
            push_val((m - s).abs());
        }
    }

    // 5. Budget/context ratios (`128K / 8K = 16`, `512 / 8192 * 100 = 6.25%`, `512 / 131072 * 100 = 0.39%`)
    for i in 0..k_values.len() {
        for j in 0..k_values.len() {
            if i != j && k_values[j] > 0.0 {
                push_val(k_values[i] / k_values[j]);
            }
        }
    }
    for &cnt in &scalar_counts {
        for &kv in &k_values {
            if kv > 0.0 {
                push_val(100.0 * cnt / kv);
                push_val(cnt / kv);
                push_val(kv / cnt);
            }
        }
    }

    derived
}

/// Deterministic, idempotent, zero-LLM-cost LaTeX sanitizer tailored for weak/fast models.
/// Repairs the most common mechanical TeX faults before syntax/provenance gates run:
/// - Strips accidental markdown fences, `\documentclass...\begin{document}` wrapper, and leading `\section{...}`
/// - Converts stray Markdown `**bold**` and inline `` `code` `` outside math/verbatim
/// - Maps raw Unicode math/typographic symbols (`×`, `±`, `≤`, `≥`, `≈`, `→`, `—`, `–`, curly quotes)
/// - Escapes bare `%`, bare `_` (outside math and identifier commands), and bare `&` (outside tabular/align/matrix)
/// - Fixes semicolons inside `\cite*{a; b}` and uniquely repairs case/underscore bib-key typos
pub fn sanitize_section_latex(raw: &str, allowed_bib_keys: &HashSet<String>) -> String {
    let mut s = raw.trim().to_string();

    // 1. Strip outer markdown fences if present.
    if s.starts_with("```") {
        if let Some(nl) = s.find('\n') {
            s = s[nl + 1..].to_string();
        }
        if let Some(stripped) = s.trim_end().strip_suffix("```") {
            s = stripped.trim().to_string();
        }
    }

    // 2. If a weak model wrapped the section in `\documentclass...\begin{document}...\end{document}`, unwrap it.
    if let Some(bd) = s.find("\\begin{document}") {
        s = s[bd + "\\begin{document}".len()..].trim().to_string();
    }
    if let Some(ed) = s.rfind("\\end{document}") {
        s = s[..ed].trim().to_string();
    }

    // 3. Strip leading `\section[*]{...}` and optional immediately following `\label{sec:...}`.
    static RE_LEAD_SEC: OnceLock<Regex> = OnceLock::new();
    let re_lead = RE_LEAD_SEC.get_or_init(|| {
        Regex::new(r"^\s*\\section\*?\{[^{}]*\}\s*(?:\\label\{sec:[^{}]*\}\s*)?")
            .expect("valid static regex: lead_section")
    });
    s = re_lead.replace(&s, "").trim().to_string();

    // 4. Normalize `\cite*{a; b}` semicolons and repair unique case/underscore bib-key mismatches.
    s = sanitize_citations(&s, allowed_bib_keys);

    // 5. Convert stray Markdown `**bold**` and `` `code` `` outside math & comments.
    s = sanitize_markdown_outside_math(&s);

    // 6. Character/token-level pass: Unicode mapping, bare `%`, bare `_`, bare `&`.
    sanitize_latex_tokens(&s)
}

fn sanitize_citations(text: &str, allowed_bib_keys: &HashSet<String>) -> String {
    static RE_CITE_FULL: OnceLock<Regex> = OnceLock::new();
    let re = RE_CITE_FULL.get_or_init(|| {
        Regex::new(r"(\\cite[a-zA-Z*]*)\{([^{}]+)\}").expect("valid static regex: cite_full")
    });
    let norm = |k: &str| -> String {
        k.chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let mut norm_index: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for k in allowed_bib_keys {
        norm_index.entry(norm(k)).or_default().push(k.clone());
    }
    re.replace_all(text, |caps: &regex::Captures<'_>| {
        let cmd = &caps[1];
        let body = &caps[2];
        let keys: Vec<String> = body
            .split([',', ';'])
            .map(str::trim)
            .filter(|k| !k.is_empty())
            .map(|k| {
                if allowed_bib_keys.is_empty() || allowed_bib_keys.contains(k) {
                    k.to_string()
                } else if let Some(matches) = norm_index.get(&norm(k)) {
                    if matches.len() == 1 {
                        matches[0].clone()
                    } else {
                        k.to_string()
                    }
                } else {
                    k.to_string()
                }
            })
            .collect();
        format!("{cmd}{{{}}}", keys.join(", "))
    })
    .into_owned()
}

/// Convert single-backtick Markdown inline code (`foo_bar`) to `\texttt{foo_bar}` while
/// strictly preserving LaTeX double quotes (```` ``...'' ````) and single-quote pairs
/// (`` `alpha' and `beta' ``).
fn replace_markdown_inline_code(seg: &str) -> String {
    let bytes = seg.as_bytes();
    let mut out = String::with_capacity(seg.len() + 16);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            out.push_str(&seg[i..i + 2]);
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            let mut run_end = i;
            while run_end < bytes.len() && bytes[run_end] == b'`' {
                run_end += 1;
            }
            // Runs of 2+ backticks (e.g. LaTeX ``...'' opening quotes) are never Markdown inline code.
            if run_end - i >= 2 {
                out.push_str(&seg[i..run_end]);
                i = run_end;
                continue;
            }
            // Find the next standalone single backtick (not escaped, not part of ``).
            let mut close: Option<usize> = None;
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'`' {
                    let prev_bt = j > i + 1 && bytes[j - 1] == b'`';
                    let next_bt = j + 1 < bytes.len() && bytes[j + 1] == b'`';
                    if !prev_bt && !next_bt {
                        close = Some(j);
                        break;
                    }
                    while j < bytes.len() && bytes[j] == b'`' {
                        j += 1;
                    }
                    continue;
                }
                j += 1;
            }
            if let Some(c) = close {
                let inner = &seg[i + 1..c];
                let after_ok = seg[c + 1..]
                    .chars()
                    .next()
                    .is_none_or(|ch| !ch.is_ascii_alphanumeric());
                let valid_md_code = !inner.is_empty()
                    && inner.chars().count() <= 80
                    && !inner.starts_with(char::is_whitespace)
                    && !inner.ends_with(char::is_whitespace)
                    && !inner.contains("''")
                    && after_ok;
                if valid_md_code {
                    out.push_str(r"\texttt{");
                    out.push_str(inner);
                    out.push('}');
                    i = c + 1;
                    continue;
                }
            }
            out.push('`');
            i += 1;
            continue;
        }
        let Some(ch) = seg[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn sanitize_markdown_outside_math(text: &str) -> String {
    static RE_MD_BOLD: OnceLock<Regex> = OnceLock::new();
    let re_bold = RE_MD_BOLD.get_or_init(|| {
        Regex::new(r"\*\*([^\*\n]{1,120}?)\*\*").expect("valid static regex: md_bold")
    });

    // Process line by line, preserving full-line and inline LaTeX comments verbatim
    // and only transforming Markdown outside `$...$`.
    let mut lines_out = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('%') {
            lines_out.push(line.to_string());
            continue;
        }
        let mut rebuilt = String::with_capacity(line.len());
        let mut in_math = false;
        let mut chunk_start = 0usize;
        let mut comment_start: Option<usize> = None;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'%' {
                let is_numeric_pct = i > 0 && bytes[i - 1].is_ascii_digit();
                if !is_numeric_pct {
                    comment_start = Some(i);
                    break;
                }
            }
            if bytes[i] == b'$' {
                let seg = &line[chunk_start..i];
                if !in_math {
                    let s1 = re_bold.replace_all(seg, r"\textbf{$1}");
                    rebuilt.push_str(&replace_markdown_inline_code(&s1));
                } else {
                    rebuilt.push_str(seg);
                }
                rebuilt.push('$');
                in_math = !in_math;
                chunk_start = i + 1;
            }
            i += 1;
        }
        let code_end = comment_start.unwrap_or(line.len());
        let tail = &line[chunk_start..code_end];
        if !in_math {
            let s1 = re_bold.replace_all(tail, r"\textbf{$1}");
            rebuilt.push_str(&replace_markdown_inline_code(&s1));
        } else {
            rebuilt.push_str(tail);
        }
        if let Some(c_start) = comment_start {
            rebuilt.push_str(&line[c_start..]);
        }
        lines_out.push(rebuilt);
    }
    lines_out.join("\n")
}

fn is_ampersand_env(env: &str) -> bool {
    matches!(
        env,
        "tabular"
            | "tabular*"
            | "tabularx"
            | "array"
            | "align"
            | "align*"
            | "aligned"
            | "alignat"
            | "alignat*"
            | "alignedat"
            | "alignedat*"
            | "flalign"
            | "flalign*"
            | "gathered"
            | "eqnarray"
            | "eqnarray*"
            | "split"
            | "cases"
            | "dcases"
            | "dcases*"
            | "rcases"
            | "subarray"
            | "matrix"
            | "pmatrix"
            | "bmatrix"
            | "vmatrix"
            | "Bmatrix"
            | "Vmatrix"
            | "smallmatrix"
            | "tikzpicture"
    )
}

fn sanitize_latex_tokens(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 32);
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let bytes = text.as_bytes();
    let n = chars.len();
    let mut i = 0usize;
    let mut in_inline_math = false;
    let mut in_bracket_math = false;
    let mut math_env_depth = 0usize;
    let mut amp_env_depth = 0usize;
    let mut at_line_start = true;

    while i < n {
        let (byte_i, ch) = chars[i];
        let in_math = in_inline_math || in_bracket_math || math_env_depth > 0;
        let allow_amp = amp_env_depth > 0 || in_math;

        match ch {
            '\n' => {
                at_line_start = true;
                out.push('\n');
                i += 1;
            }
            ' ' | '\t' | '\r' => {
                out.push(ch);
                i += 1;
            }
            '%' => {
                let is_numeric_pct = !at_line_start && i > 0 && chars[i - 1].1.is_ascii_digit();
                if is_numeric_pct {
                    // Bare numeric percentage (e.g., `82.1% accuracy`): escape to `\%`.
                    out.push_str("\\%");
                    i += 1;
                } else {
                    // Genuine LaTeX comment (full-line, trailing `\end{minipage}%`, or inline `% note`): copy verbatim to newline.
                    while i < n && chars[i].1 != '\n' {
                        out.push(chars[i].1);
                        i += 1;
                    }
                }
            }
            '$' => {
                at_line_start = false;
                if i + 1 < n && chars[i + 1].1 == '$' {
                    in_inline_math = !in_inline_math;
                    out.push_str("$$");
                    i += 2;
                } else {
                    in_inline_math = !in_inline_math;
                    out.push('$');
                    i += 1;
                }
            }
            '\\' => {
                at_line_start = false;
                if i + 1 < n {
                    let next = chars[i + 1].1;
                    if matches!(next, '[' | '(') {
                        in_bracket_math = true;
                        out.push('\\');
                        out.push(next);
                        i += 2;
                        continue;
                    }
                    if matches!(next, ']' | ')') {
                        in_bracket_math = false;
                        out.push('\\');
                        out.push(next);
                        i += 2;
                        continue;
                    }
                    if !next.is_ascii_alphabetic() && next != '@' {
                        // Escaped punctuation (`\%`, `\_`, `\&`, `\\`, `\$`, `\{`, `\}`): preserve verbatim.
                        out.push('\\');
                        out.push(next);
                        i += 2;
                        continue;
                    }
                }
                let cmd_start = byte_i + 1;
                let mut j = cmd_start;
                while j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'@') {
                    j += 1;
                }
                let name = &text[cmd_start..j];
                if name == "begin" || name == "end" {
                    let mut k = j;
                    while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                        k += 1;
                    }
                    if k < bytes.len() && bytes[k] == b'{' {
                        if let Some(end_b) = skip_balanced_group(bytes, k, b'{', b'}') {
                            let env = &text[k + 1..end_b - 1];
                            if name == "begin" {
                                if is_math_env(env) {
                                    math_env_depth += 1;
                                }
                                if is_ampersand_env(env) {
                                    amp_env_depth += 1;
                                }
                            } else {
                                if is_math_env(env) {
                                    math_env_depth = math_env_depth.saturating_sub(1);
                                }
                                if is_ampersand_env(env) {
                                    amp_env_depth = amp_env_depth.saturating_sub(1);
                                }
                            }
                            out.push_str(&text[byte_i..end_b]);
                            while i < n && chars[i].0 < end_b {
                                i += 1;
                            }
                            continue;
                        }
                    }
                } else if is_underscore_safe_command(name) {
                    // Copy command + optional [...] and identifier {...} args verbatim so `_` inside
                    // `\label`, `\ref`, `\cite`, `\texttt`, `\url`, `\includegraphics` is untouched!
                    let mut k = j;
                    if k < bytes.len() && bytes[k] == b'*' {
                        k += 1;
                    }
                    loop {
                        while k < bytes.len() && (bytes[k] == b' ' || bytes[k] == b'\t') {
                            k += 1;
                        }
                        if k < bytes.len() && bytes[k] == b'[' {
                            if let Some(end_b) = skip_balanced_group(bytes, k, b'[', b']') {
                                k = end_b;
                                continue;
                            }
                            break;
                        }
                        if k < bytes.len() && bytes[k] == b'{' {
                            if let Some(end_b) = skip_balanced_group(bytes, k, b'{', b'}') {
                                k = end_b;
                                if matches!(name, "href" | "textcolor" | "colorbox") {
                                    break;
                                }
                                continue;
                            }
                            break;
                        }
                        break;
                    }
                    out.push_str(&text[byte_i..k]);
                    while i < n && chars[i].0 < k {
                        i += 1;
                    }
                    continue;
                }
                out.push_str(&text[byte_i..j]);
                while i < n && chars[i].0 < j {
                    i += 1;
                }
            }
            '_' => {
                at_line_start = false;
                if in_math {
                    out.push('_');
                } else {
                    out.push_str("\\_");
                }
                i += 1;
            }
            '&' => {
                at_line_start = false;
                if allow_amp {
                    out.push('&');
                } else {
                    out.push_str("\\&");
                }
                i += 1;
            }
            // Unicode scientific & typographic normalization
            '×' => {
                at_line_start = false;
                out.push_str(if in_math { "\\times " } else { "$\\times$" });
                i += 1;
            }
            '±' => {
                at_line_start = false;
                out.push_str(if in_math { "\\pm " } else { "$\\pm$" });
                i += 1;
            }
            '≤' => {
                at_line_start = false;
                out.push_str(if in_math { "\\le " } else { "$\\le$" });
                i += 1;
            }
            '≥' => {
                at_line_start = false;
                out.push_str(if in_math { "\\ge " } else { "$\\ge$" });
                i += 1;
            }
            '≈' => {
                at_line_start = false;
                out.push_str(if in_math { "\\approx " } else { "$\\approx$" });
                i += 1;
            }
            '≠' => {
                at_line_start = false;
                out.push_str(if in_math { "\\neq " } else { "$\\neq$" });
                i += 1;
            }
            '→' => {
                at_line_start = false;
                out.push_str(if in_math { "\\to " } else { "$\\to$" });
                i += 1;
            }
            '←' => {
                at_line_start = false;
                out.push_str(if in_math {
                    "\\leftarrow "
                } else {
                    "$\\leftarrow$"
                });
                i += 1;
            }
            '↑' => {
                at_line_start = false;
                out.push_str(if in_math { "\\uparrow " } else { "$\\uparrow$" });
                i += 1;
            }
            '↓' => {
                at_line_start = false;
                out.push_str(if in_math {
                    "\\downarrow "
                } else {
                    "$\\downarrow$"
                });
                i += 1;
            }
            '−' => {
                at_line_start = false;
                out.push_str(if in_math { "-" } else { "$-$" });
                i += 1;
            }
            '\u{2014}' => {
                at_line_start = false;
                out.push_str("---");
                i += 1;
            }
            '\u{2013}' => {
                at_line_start = false;
                out.push_str("--");
                i += 1;
            }
            '\u{201c}' => {
                at_line_start = false;
                out.push_str("``");
                i += 1;
            }
            '\u{201d}' => {
                at_line_start = false;
                out.push_str("''");
                i += 1;
            }
            '\u{2018}' => {
                at_line_start = false;
                out.push('`');
                i += 1;
            }
            '\u{2019}' => {
                at_line_start = false;
                out.push('\'');
                i += 1;
            }
            '\u{2026}' => {
                at_line_start = false;
                out.push_str(if in_math { "\\dots " } else { "\\ldots{}" });
                i += 1;
            }
            _ => {
                at_line_start = false;
                out.push(ch);
                i += 1;
            }
        }
    }
    out
}

/// Extract a live cross-section Symbol & Label Registry from already-drafted sections
/// (labels grouped by prefix, key math macros, and per-section word counts) so later
/// sections (Introduction, Abstract, Experiments) reference exact equation/theorem/figure
/// labels and keep 100% consistent notation.
pub fn extract_symbol_and_label_registry(sections: &[Value]) -> Value {
    static RE_LABEL: OnceLock<Regex> = OnceLock::new();
    static RE_SYM: OnceLock<Regex> = OnceLock::new();
    let re_lbl = RE_LABEL.get_or_init(|| {
        Regex::new(r"\\label\{([^{}]+)\}").expect("valid static regex: latex_label")
    });
    let re_sym = RE_SYM.get_or_init(|| {
        Regex::new(r"\\(?:mathbf|mathcal|mathbb|widehat|tilde|bar)\{[A-Za-z0-9\\]+\}(?:_\{?[A-Za-z0-9,\-]+\}?)?")
            .expect("valid static regex: latex_sym")
    });

    let mut labels: Vec<String> = Vec::new();
    let mut seen_lbl: HashSet<String> = HashSet::new();
    let mut symbols: Vec<String> = Vec::new();
    let mut seen_sym: HashSet<String> = HashSet::new();
    let mut section_words = serde_json::Map::new();

    for sec in sections {
        let sid = sec["id"].as_str().unwrap_or("");
        let latex = sec["latex"].as_str().unwrap_or("");
        section_words.insert(
            sid.to_string(),
            json!(crate::research::writing_craft::count_prose_words(latex)),
        );
        for cap in re_lbl.captures_iter(latex) {
            let lbl = cap[1].trim().to_string();
            if !lbl.is_empty() && seen_lbl.insert(lbl.clone()) {
                labels.push(lbl);
            }
        }
        for m in re_sym.find_iter(latex) {
            let sym = m.as_str().to_string();
            if seen_sym.insert(sym.clone()) {
                symbols.push(sym);
            }
        }
    }
    json!({
        "defined_labels": labels,
        "math_symbols": symbols.into_iter().take(40).collect::<Vec<_>>(),
        "section_words": section_words,
    })
}

/// Extract ONLY cited publication years (`year = {YYYY}`) from a BibTeX string so
/// prose references to publication years ("in 2024") are sourced without allowing
/// citation metadata (`volume = {37}`, `pages = {120--145}`, `number = {4}`) to
/// falsely pass off fabricated empirical results as sourced (`docs/DOCUMENT_PIPELINE.md`).
pub fn extract_bib_years_corpus(bib_text: &str) -> String {
    static RE_BIB_YEAR: OnceLock<Regex> = OnceLock::new();
    let re = RE_BIB_YEAR.get_or_init(|| {
        Regex::new(r#"(?i)\byear\s*=\s*[\{"']?\s*((?:19|20)\d{2})\b"#)
            .expect("valid static regex: bib_year")
    });
    let mut years: Vec<String> = re
        .captures_iter(bib_text)
        .map(|c| c[1].to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    years.sort();
    years.join(" ")
}

/// Every scientific number written in `text` (after stripping LaTeX layout
/// dimensions, comments, `\label`/`\ref`/`\cite`/`\cmidrule` metadata,
/// `\multicolumn` counts, structural cross-references like `Section 3`/`Theorem 1`,
/// and pure algebraic math exponents/constants `0`/`1`/`2`) must trace to `sources`.
/// Returns unsourced empirical numerals.
pub fn unsourced_numbers(text: &str, sources: &[String]) -> Vec<String> {
    NumberSources::new(sources.iter().map(String::as_str).collect())
        .unsourced(text, &HashSet::new())
}

/// Parsed once per stage and scope. Direct matches never materialize the
/// pairwise table of possible derived statistics.
#[derive(Default)]
struct NumberSources<'a> {
    texts: Vec<&'a str>,
    direct: OnceCell<Vec<f64>>,
    derived: OnceCell<Vec<f64>>,
}

impl<'a> NumberSources<'a> {
    fn new(texts: Vec<&'a str>) -> Self {
        Self {
            texts,
            ..Self::default()
        }
    }

    fn unsourced(&self, text: &str, years: &HashSet<String>) -> Vec<String> {
        numbers_in(&latex_content_view(text), false)
            .into_iter()
            .filter(|n| !years.contains(n) && !number_matches(n, self))
            .collect()
    }
}

/// The author, reviser and final verifier use the same evidence selection.
/// Exact bibliography years can be cited but cannot seed derived statistics.
pub struct ManuscriptEvidence<'a> {
    headline: SectionEvidence<'a>,
    literature: SectionEvidence<'a>,
    empirical: SectionEvidence<'a>,
}

pub struct SectionEvidence<'a> {
    pub facts: Vec<&'a str>,
    results: NumberSources<'a>,
    years: HashSet<String>,
    linked_tokens: Option<HashSet<&'a str>>,
}

impl SectionEvidence<'_> {
    pub fn unsourced(&self, latex: &str) -> Vec<String> {
        if let Some(tokens) = &self.linked_tokens {
            let text = latex_content_view(latex).replace("\\%", "%");
            return claim_numerals(&text)
                .filter(|n| !tokens.contains(n) && !self.years.contains(*n))
                .map(str::to_owned)
                .collect();
        }
        self.results.unsourced(latex, &self.years)
    }
}

fn linked_results(claims: &Value) -> Vec<&str> {
    claims
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|row| nonblank(row, "evidence"))
        .collect()
}

impl<'a> ManuscriptEvidence<'a> {
    pub fn new(facts: &'a Value, claims: &'a Value, results: &'a str, bib: &str) -> Self {
        let years: HashSet<_> = extract_bib_years_corpus(bib)
            .split_whitespace()
            .map(str::to_owned)
            .collect();
        let mut measured = Vec::new();
        let mut prior = Vec::new();
        for fact in facts.as_array().into_iter().flatten() {
            if let Some(text) = nonblank(fact, "text") {
                match fact["source"].as_str() {
                    Some("results") => measured.push(text),
                    Some("survey") => prior.push(text),
                    _ => {}
                }
            }
        }
        let linked = linked_results(claims);
        let tokens = linked.iter().flat_map(|s| claim_numerals(s)).collect();
        Self {
            headline: SectionEvidence {
                facts: linked,
                results: NumberSources::default(),
                years: years.clone(),
                linked_tokens: Some(tokens),
            },
            literature: SectionEvidence {
                results: NumberSources::new(prior.clone()),
                facts: prior,
                years: years.clone(),
                linked_tokens: None,
            },
            empirical: SectionEvidence {
                facts: measured,
                results: NumberSources::new(vec![results]),
                years,
                linked_tokens: None,
            },
        }
    }

    pub fn section(&self, id: &str) -> &SectionEvidence<'a> {
        match id {
            "abstract" | "conclusion" => &self.headline,
            "related_work" => &self.literature,
            _ => &self.empirical,
        }
    }
}

/// Literal citation keys in source order, including citations inside natbib notes.
pub fn cited_keys(text: &str) -> Vec<String> {
    static COMMAND: OnceLock<Regex> = OnceLock::new();
    let commands = COMMAND.get_or_init(|| Regex::new(r"\\\\|\\([A-Za-z@]+)").expect("TeX command"));
    let text = super::writing_craft::strip_tex_comments_only(text);
    let bytes = text.as_bytes();
    let mut groups = BTreeMap::new();
    for command in commands.captures_iter(&text) {
        let Some(name) = command.get(1).filter(|m| is_citation_command(m.as_str())) else {
            continue;
        };
        let mut args = text[name.end()..].trim_start();
        if let Some(rest) = args.strip_prefix('*') {
            args = rest.trim_start();
        }
        let mut pos = text.len() - args.len();
        while let Some(end) = skip_balanced_group(bytes, pos, b'[', b']') {
            pos = text.len() - text[end..].trim_start().len();
        }
        if let Some(end) = skip_balanced_group(bytes, pos, b'{', b'}') {
            groups.insert(pos, &text[pos + 1..end - 1]);
        }
    }
    let mut seen = HashSet::new();
    groups
        .into_values()
        .flat_map(|group| group.split(','))
        .map(str::trim)
        .filter(|key| !key.is_empty() && seen.insert(*key))
        .map(str::to_owned)
        .collect()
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

pub struct OpeningFigure {
    pub tex: String,
    pub caption: String,
    pub wide: bool,
}

/// Resolve the same visual at outline and render time. In particular, a
/// malformed diagram must never leave a dangling label in the draft prompt.
pub fn opening_figure(outline: &Value, brief: &Value) -> Result<Option<OpeningFigure>, String> {
    build_opening_figure(outline, |spec, caption| {
        // Presentation facts (layout/font/prose metrics for the style gate) are
        // measurements, not empirical claims plotted in the figure.
        let mut claim_spec = spec.clone();
        if let Some(obj) = claim_spec.as_object_mut() {
            obj.remove("presentation");
        }
        // Put array elements on separate lines so a comma separating two
        // coordinates cannot be read as a thousands separator.
        NumberSources::new(vec![brief["sources_text"].as_str().unwrap_or_default()])
            .unsourced(&format!("{claim_spec:#}\n{caption}"), &HashSet::new())
    })
}

fn build_opening_figure(
    outline: &Value,
    unsourced: impl FnOnce(&Value, &str) -> Vec<String>,
) -> Result<Option<OpeningFigure>, String> {
    use super::figures;
    let spec = &outline["figure1_spec"];
    if spec.is_null() {
        return nonblank(outline, "opening_rationale")
            .map(|_| None)
            .ok_or_else(|| {
                "Supply an opening visual or explain the text-first opening".to_string()
            });
    }
    let caption = figures::figure_caption(
        nonblank(outline, "figure1_caption").ok_or("The opening visual needs a caption")?,
    );
    let missing = unsourced(spec, caption);
    if !missing.is_empty() {
        return Err(format!(
            "Unsourced numbers in opening visual or caption: {missing:?}"
        ));
    }
    let (tex, wide) = match spec["kind"].as_str() {
        Some("concept_hero" | "worked_example" | "hero_example") => {
            let parsed: figures::WorkedExampleSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("Opening concept hero: {e}"))?;
            (figures::render_worked_example_tex(&parsed)?, false)
        }
        Some("paradigm_contrast" | "contrast") => {
            let parsed = serde_json::from_value(spec.clone())
                .map_err(|e| format!("Opening contrast: {e}"))?;
            (figures::render_opening_contrast(&parsed)?, false)
        }
        Some("bar") => {
            let chart: figures::BarChartSpec = serde_json::from_value(spec.clone())
                .map_err(|e| format!("Opening bar chart: {e}"))?;
            if chart.ylabel.trim().is_empty()
                || chart.categories.is_empty()
                || chart.series.is_empty()
                || chart.categories.iter().any(|s| s.trim().is_empty())
                || chart
                    .series
                    .iter()
                    .any(|s| s.name.trim().is_empty() || s.values.len() != chart.categories.len())
            {
                return Err(
                    "Opening bar chart needs named categories, axis and complete series".into(),
                );
            }
            (figures::render_bar_chart_tex(&chart), true)
        }
        _ => {
            return Err(
                "Use concept_hero, paradigm_contrast, bar or an explicit text-first opening".into(),
            )
        }
    };
    Ok(Some(OpeningFigure {
        tex,
        caption: figures::tex_escape_math_aware(caption),
        wide,
    }))
}

fn unlinked_numbers(text: &str, tokens: &HashSet<&str>) -> Vec<String> {
    claim_numerals(&text.replace("\\%", "%"))
        .filter(|n| !tokens.contains(n))
        .map(str::to_owned)
        .collect()
}

fn unlinked_visual_numbers(spec: &Value, caption: &str, tokens: &HashSet<&str>) -> Vec<String> {
    // A numeric JSON coordinate represents a signed measurement. Percent
    // labels belong on the axis, while prose must retain the literal unit.
    let coordinates: HashSet<_> = tokens
        .iter()
        .filter_map(|token| {
            token
                .trim_end_matches(['%', '％'])
                .replace('−', "-")
                .replace(',', "")
                .parse::<f64>()
                .ok()
                .filter(|n| n.is_finite())
                .map(f64::to_bits)
        })
        .collect();
    let mut missing = unlinked_numbers(caption, tokens);
    let mut pending = vec![spec];
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(values) => pending.extend(values),
            Value::Object(fields) => pending.extend(fields.values()),
            Value::String(text) => missing.extend(unlinked_numbers(text, tokens)),
            Value::Number(n)
                if n.as_f64()
                    .is_none_or(|x| !coordinates.contains(&x.to_bits())) =>
            {
                missing.push(n.to_string());
            }
            _ => {}
        }
    }
    missing
}

fn title_options_errors(options: &Value, linked: Option<&HashSet<&str>>) -> Vec<String> {
    let Some(options) = options.as_array().filter(|opts| !opts.is_empty()) else {
        return vec!["title_options must be a nonempty array of proposed titles".into()];
    };
    let mut errors = Vec::new();
    for (index, option) in options.iter().enumerate() {
        for field in ["title", "support", "boundary", "difference"] {
            let Some(text) = nonblank(option, field) else {
                errors.push(format!("title_options[{index}].{field} must be nonempty"));
                continue;
            };
            if let Some(tokens) = linked {
                for n in unlinked_numbers(text, tokens) {
                    errors.push(format!(
                        "title_options[{index}].{field} number {n} absent from linked results"
                    ));
                }
            }
        }
    }
    errors
}

/// Drafting and delivery share the accepted result excerpts. Older outlines
/// can lack suggestions, but an existing suggestion always needs evidence.
pub fn linked_opening_errors(outline: &Value, claims: &Value) -> Vec<String> {
    let linked = linked_results(claims);
    let tokens = linked.iter().flat_map(|s| claim_numerals(s)).collect();
    let mut errors = Vec::new();
    if let Some(options) = outline
        .get("title_options")
        .filter(|v| v.as_array().is_none_or(|rows| !rows.is_empty()))
    {
        errors.extend(title_options_errors(options, Some(&tokens)));
    }
    if !outline["figure1_spec"].is_null() {
        if let Err(problem) = build_opening_figure(outline, |spec, caption| {
            unlinked_visual_numbers(spec, caption, &tokens)
        }) {
            errors.push(problem);
        }
    }
    errors
}

/// A fresh outline needs title alternatives and distinct ordered takeaways.
pub fn outline_errors(outline: &Value) -> Vec<String> {
    let mut errors = title_options_errors(&outline["title_options"], None);
    if outline["figure1_spec"].is_null() {
        if let Err(problem) = opening_figure(outline, &Value::Null) {
            errors.push(problem);
        }
    }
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
    let mut seen_ids = HashSet::new();
    for (index, section) in sections.iter().enumerate() {
        if ids[index].trim().is_empty() || !seen_ids.insert(&ids[index]) {
            errors.push(format!("section {index} needs a unique identifier"));
        }
        let takeaway = section["takeaway"].as_str().unwrap_or("").trim();
        if takeaway.is_empty() {
            errors.push(format!("section {} has no reader takeaway", ids[index]));
        } else if !takeaways.insert(takeaway.to_lowercase()) {
            errors.push(format!("section {} repeats a takeaway", ids[index]));
        }
    }
    errors
}

/// Evidence and claims are plain text. Match numeral tokens including signs,
/// scales and percent units exactly. LaTeX layout exemptions, rounding and
/// inferred statistics belong only to the subsequent typesetting gate.
fn claim_numeral_pattern() -> &'static Regex {
    static NUMERAL: OnceLock<Regex> = OnceLock::new();
    NUMERAL.get_or_init(|| {
        Regex::new(
        r"[+−-]?(?:[0-9]+(?:,[0-9]{3})*(?:\.[0-9]+)?|\.[0-9]+)(?:[eE][+−-]?[0-9]+)?(?:[kKMB]|%|％)?"
    ).expect("static scientific numeral pattern")
    })
}

fn claim_numerals(text: &str) -> impl Iterator<Item = &str> {
    claim_numeral_pattern().find_iter(text).map(|m| m.as_str())
}

fn numeral_spans(source: &str) -> Vec<std::ops::Range<usize>> {
    claim_numeral_pattern()
        .find_iter(source)
        .map(|m| m.range())
        .collect()
}

/// A number elsewhere in the same source cannot legitimize slicing off a
/// sign, decimal, exponent or unit here. Check every possible occurrence,
/// including overlapping ones, against the original UTF-8 byte offsets.
fn complete_quote(
    source: &str,
    text: &str,
    numbers: &[std::ops::Range<usize>],
    accepts: impl Fn(usize) -> bool,
) -> bool {
    let boundary = |pos| {
        numbers
            .get(numbers.partition_point(|n| n.end <= pos))
            .is_none_or(|n| n.start >= pos)
    };
    let mut offset = 0;
    while let Some(found) = source[offset..].find(text) {
        let start = offset + found;
        if boundary(start) && boundary(start + text.len()) && accepts(start) {
            return true;
        }
        offset = start + text.chars().next().expect("nonempty quote").len_utf8();
    }
    false
}

fn nonblank<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row[key].as_str().map(str::trim).filter(|s| !s.is_empty())
}

/// Reconstruct identities from the retrieval snapshot, never the model.
/// A title-only hit can stay unknown. A survey quote must identify its work.
pub fn ground_positions(neighbors: &[Value], survey: &str, reply: &Value) -> Value {
    let mut errors = Vec::new();
    let mut positions = BTreeMap::new();
    let survey_numbers = OnceCell::new();
    let index = |value: &Value| value.as_u64().and_then(|i| usize::try_from(i).ok());
    for row in reply["positions"].as_array().into_iter().flatten() {
        let Some(i) = index(&row["neighbor"]).filter(|&i| i < neighbors.len()) else {
            errors.push("position needs a valid zero-based neighbor index".into());
            continue;
        };
        let paper = &neighbors[i];
        if positions.contains_key(&i) {
            errors.push(format!("duplicate neighbor {i}"));
            continue;
        }
        let mut position = json!({"neighbor":i, "title":paper["title"],
            "arxiv_id":paper["arxiv_id"],"bib_key":paper["bib_key"],"delta_clear":false});
        let quote = nonblank(row, "quote");
        if let Some(quote) = quote {
            let mut content = quote.to_owned();
            for key in ["title", "arxiv_id", "bib_key"] {
                if let Some(id) = nonblank(paper, key) {
                    content = content.replace(id, "");
                }
            }
            if !content.contains(char::is_alphanumeric) {
                errors.push(format!("neighbor {i} needs evidence beyond its identity"));
                continue;
            }
            let source = if nonblank(paper, "summary")
                .is_some_and(|s| complete_quote(s, quote, &numeral_spans(s), |_| true))
            {
                "summary"
            } else if complete_quote(
                survey,
                quote,
                survey_numbers.get_or_init(|| numeral_spans(survey)),
                |start| {
                    ["arxiv_id", "bib_key", "title"]
                        .iter()
                        .filter_map(|k| nonblank(paper, k))
                        .any(|id| {
                            quote.match_indices(id).any(|(offset, _)| {
                                let pos = start + offset;
                                let boundary = |c: char| c.is_alphanumeric() || c == '_';
                                !survey[..pos].ends_with(boundary)
                                    && !survey[pos + id.len()..].starts_with(boundary)
                            })
                        })
                },
            ) {
                "survey"
            } else {
                errors.push(format!("neighbor {i} needs a literal summary quote or a survey span identifying that work"));
                continue;
            };
            position["source"] = json!(source);
            position["quote"] = json!(quote);
            for field in ["they_do", "shared_assumption", "we_add"] {
                position[field] = json!(nonblank(row, field));
            }
        }
        match row["delta_clear"].as_bool() {
            Some(true)
                if quote.is_some()
                    && ["they_do", "shared_assumption", "we_add"]
                        .iter()
                        .all(|key| nonblank(row, key).is_some())
                    && position["they_do"] != position["we_add"] =>
            {
                position["delta_clear"] = json!(true);
            }
            Some(false) => (),
            _ => errors.push(format!(
                "neighbor {i} needs an evidenced comparison or delta_clear=false"
            )),
        }
        positions.insert(i, position);
    }
    for i in 0..neighbors.len() {
        if !positions.contains_key(&i) {
            errors.push(format!("missing neighbor {i}"));
        }
    }
    let closest = index(&reply["closest"]);
    if !closest
        .and_then(|i| positions.get(&i))
        .is_some_and(|p| p["delta_clear"] == true)
    {
        errors.push("no grounded mechanism difference for the closest neighbor".into());
    }
    json!({"positions":positions.into_values().collect::<Vec<_>>(),"closest":closest,"errors":errors})
}

/// Only literal source spans enter the dossier. A bibliography is metadata.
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
    let mut ids = HashSet::new();
    let numerals: BTreeMap<_, Vec<_>> = sources
        .iter()
        .map(|(name, text)| (name.as_str(), numeral_spans(text)))
        .collect();
    for (index, fact) in rows.iter().enumerate() {
        if !nonblank(fact, "id").is_some_and(|id| ids.insert(id)) {
            errors.push(format!("fact {index} needs a unique nonempty id"));
        }
        let Some(text) = nonblank(fact, "text") else {
            errors.push(format!("fact {index} has no text"));
            continue;
        };
        let source = fact["source"].as_str().unwrap_or("");
        if !matches!(source, "results" | "survey")
            || !sources.get(source).is_some_and(|s| s.contains(text))
        {
            errors.push(format!("fact {index} must quote a contiguous span of results or survey from its named source"));
        } else if !complete_quote(&sources[source], text, &numerals[source], |_| true) {
            errors.push(format!(
                "fact {index} has a partial number or unit in {source}"
            ));
        }
    }
    errors
}

/// Bind only to previously checked dossier results. Keep proposed experiments
/// distinct so that future work never becomes input to the findings table.
pub fn ground_claims(facts: &Value, claims: &Value) -> Value {
    review_claims(facts, claims).audit
}

/// Replay the same verdict over the persisted table before publishing it.
/// Even an otherwise valid result must not conceal an incomplete experiment.
pub fn evidence_matches(facts: &Value, evidence: &Value) -> bool {
    let Some(requests) = evidence["experiment_requests"].as_array() else {
        return false;
    };
    let Some(mut rows) = evidence["claims"].as_array().cloned() else {
        return false;
    };
    rows.extend(requests.iter().map(|r| {
        json!({
            "claim":r["claim"], "strength":"none", "experiment":r
        })
    }));
    let replay = ground_claims(facts, &Value::Array(rows));
    replay["errors"] == json!([]) && &replay == evidence
}

/// Only failed link or experiment fields can be replaced. Ratings, prose
/// and row identities remain frozen even if the writer returns a new table.
pub struct ClaimReview<'a> {
    facts: &'a Value,
    original: &'a Value,
    pub audit: Value,
    repairs: BTreeMap<usize, &'static str>,
}

impl ClaimReview<'_> {
    pub fn repair_requests(&self) -> Vec<Value> {
        self.repairs
            .iter()
            .map(|(&index, field)| {
                json!({
                    "row":index, "field":field, "claim":self.original[index]["claim"]
                })
            })
            .collect()
    }

    pub fn apply_repairs(&self, patches: &Value) -> Value {
        let mut updated = self.original.clone();
        let mut seen = HashSet::new();
        for patch in patches.as_array().into_iter().flatten() {
            let Some(index) = patch["row"].as_u64().and_then(|i| usize::try_from(i).ok()) else {
                return self.audit.clone();
            };
            let Some(&field) = self.repairs.get(&index) else {
                return self.audit.clone();
            };
            if !seen.insert(index)
                || !patch
                    .as_object()
                    .is_some_and(|o| o.len() == 2 && o.contains_key(field))
            {
                return self.audit.clone();
            }
            updated[index][field] = patch[field].clone();
        }
        if seen.is_empty() {
            return self.audit.clone();
        }
        ground_claims(self.facts, &updated)
    }
}

pub fn review_claims<'a>(facts: &'a Value, claims: &'a Value) -> ClaimReview<'a> {
    let mut repairs = BTreeMap::new();
    let mut results = BTreeMap::new();
    let mut errors = Vec::new();
    let mut findings = Vec::new();
    let mut requests = Vec::new();
    for fact in facts.as_array().into_iter().flatten() {
        if fact["source"] == "results" {
            if let (Some(id), Some(text)) = (nonblank(fact, "id"), nonblank(fact, "text")) {
                if results.insert(id, text).is_some() {
                    errors.push(format!("ambiguous result id {id}"));
                }
            }
        }
    }
    for (index, row) in claims.as_array().into_iter().flatten().enumerate() {
        let Some(claim) = nonblank(row, "claim") else {
            errors.push(format!("row {index} has no claim"));
            continue;
        };
        match row["strength"].as_str() {
            Some("strong" | "moderate") => {
                let mut seen = HashSet::new();
                let spans: Option<Vec<_>> = row["fact_ids"].as_array().and_then(|ids| {
                    ids.iter()
                        .map(|id| {
                            let id = id.as_str()?;
                            if !seen.insert(id) {
                                return None;
                            }
                            results.get(id).copied()
                        })
                        .collect()
                });
                let Some(spans) = spans.filter(|v| !v.is_empty()) else {
                    repairs.insert(index, "fact_ids");
                    errors.push(format!("row {index} needs distinct fact_ids from results"));
                    continue;
                };
                let evidence = spans.join("\n");
                let tokens: HashSet<_> = claim_numerals(&evidence).collect();
                if let Some(n) = claim_numerals(claim).find(|n| !tokens.contains(n)) {
                    repairs.insert(index, "fact_ids");
                    errors.push(format!("row {index} number {n} absent from linked results"));
                    continue;
                }
                findings.push(json!({"claim":claim,"strength":row["strength"],"fact_ids":row["fact_ids"],"evidence":evidence}));
            }
            Some("none" | "weak") => {
                let exp = &row["experiment"];
                if let (Some(comparison), Some(metric), Some(falsifier)) = (
                    nonblank(exp, "comparison"),
                    nonblank(exp, "metric"),
                    nonblank(exp, "falsifier"),
                ) {
                    requests.push(json!({"claim":claim,"comparison":comparison,"metric":metric,"falsifier":falsifier}));
                } else {
                    repairs.insert(index, "experiment");
                    errors.push(format!(
                        "row {index} needs an experiment with comparison, metric and falsifier"
                    ));
                }
            }
            _ => errors.push(format!("row {index} needs an evidence strength")),
        }
    }
    if findings.is_empty() {
        errors.push("no supported result, including negative or null findings".to_owned());
    }
    ClaimReview {
        facts,
        original: claims,
        repairs,
        audit: json!({"claims":findings,"experiment_requests":requests,"errors":errors}),
    }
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

/// Whether a physical line begins a new TeX transcript record rather than
/// continuing a wrapped warning. Guards against a truncated warning absorbing
/// the next diagnostic line when its own line happens to end at the wrap column.
fn starts_new_log_record(line: &str) -> bool {
    const RECORD_PREFIXES: [&str; 11] = [
        "LaTeX Warning:",
        "LaTeX Font ",
        "LaTeX Info:",
        "LaTeX2e ",
        "Missing character:",
        "Overfull \\",
        "Underfull \\",
        "Output written on ",
        "Transcript written on ",
        "This is ",
        "! ",
    ];
    if RECORD_PREFIXES
        .iter()
        .any(|prefix| line.starts_with(prefix))
    {
        return true;
    }
    if line.starts_with("Package: ") || line.starts_with("Class: ") {
        return true;
    }
    // A wrapped key may legitimately continue with text starting "Package "
    // (keys may contain spaces), so require the structured record marker.
    (line.starts_with("Package ") || line.starts_with("Class "))
        && [" Warning:", " Info:", " Error:", " Note:"]
            .iter()
            .any(|kind| line.contains(kind))
}

/// TeX refuses `max_print_line < 60` at startup ("Ouch---my internal
/// constants have been clobbered!---case 2"); `tex.web` documents the value as
/// "width of longest text lines output; should be at least 60". A shorter
/// incomplete warning line therefore cannot be a real TeX wrap.
const TEX_MIN_MAX_PRINT_LINE: usize = 60;

/// True when `prefix` is a sequence of TeX transcript file-stack tokens
/// (`(` path or `)`) separated by whitespace and ending in whitespace, so a
/// warning may plausibly begin immediately after it in a merged external
/// transcript. Arbitrary prose before a warning-like substring is rejected.
fn is_tex_file_stack_prefix(prefix: &str) -> bool {
    if !prefix.ends_with(|c: char| c.is_ascii_whitespace()) {
        return false;
    }
    let bytes = prefix.as_bytes();
    let mut saw_token = false;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b if b.is_ascii_whitespace() => i += 1,
            b')' => {
                saw_token = true;
                i += 1;
            }
            b'(' => {
                i += 1;
                let start = i;
                while i < bytes.len()
                    && !bytes[i].is_ascii_whitespace()
                    && bytes[i] != b'('
                    && bytes[i] != b')'
                {
                    i += 1;
                }
                if i == start {
                    return false;
                }
                saw_token = true;
            }
            _ => return false,
        }
    }
    saw_token
}

/// Pick the structured warning regex for a physical line. Real LaTeX/natbib
/// warnings normally start at column 0 (`\GenericWarning` writes a leading
/// newline), while merged external transcripts may place one immediately after
/// TeX file-stack tokens on the same physical line. Complete warnings anywhere
/// in a line are still found by the final regex scans; this matcher only
/// decides which lines are eligible for wrap reassembly and uncertainty
/// accounting.
fn warning_matcher_for_line<'a>(
    line: &'a str,
    re_ref: &'a Regex,
    re_cite: &'a Regex,
    re_dup_lbl: &'a Regex,
) -> Option<&'a Regex> {
    const PREFIXES: [(&str, usize); 4] = [
        ("LaTeX Warning: Reference ", 0),
        ("LaTeX Warning: Citation ", 1),
        ("Package natbib Warning: Citation ", 1),
        ("LaTeX Warning: Label ", 2),
    ];
    let mut best: Option<(usize, &Regex)> = None;
    for (prefix, kind) in PREFIXES {
        let re = match kind {
            0 => re_ref,
            1 => re_cite,
            _ => re_dup_lbl,
        };
        let mut search = 0usize;
        while let Some(relative) = line[search..].find(prefix) {
            let pos = search + relative;
            if pos == 0 || is_tex_file_stack_prefix(&line[..pos]) {
                if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                    best = Some((pos, re));
                }
                break;
            }
            search = pos + 1;
            if search >= line.len() {
                break;
            }
        }
    }
    // A log cut off at EOF can end exactly at a warning header without the
    // trailing space that starts its key; it is still an unresolved warning,
    // never a clean log. Prose before the header is not accepted.
    const TRUNCATED_HEADERS: [(&str, usize); 4] = [
        ("LaTeX Warning: Reference", 0),
        ("LaTeX Warning: Citation", 1),
        ("Package natbib Warning: Citation", 1),
        ("LaTeX Warning: Label", 2),
    ];
    for (header, kind) in TRUNCATED_HEADERS {
        if let Some(prefix) = line.strip_suffix(header) {
            if prefix.is_empty() || is_tex_file_stack_prefix(prefix) {
                let re = match kind {
                    0 => re_ref,
                    1 => re_cite,
                    _ => re_dup_lbl,
                };
                let pos = prefix.len();
                if best.is_none_or(|(best_pos, _)| pos < best_pos) {
                    best = Some((pos, re));
                }
            }
        }
    }
    best.map(|(_, re)| re)
}

/// Rejoin TeX log warning lines wrapped at the installed `max_print_line`
/// width. TeX breaks such lines at a fixed column count with no continuation
/// marker, splitting even keys and their suffixes; the width is not recorded
/// in the log, so it is inferred from the first incomplete physical warning
/// line and every non-final chunk must repeat that exact width. Only
/// structured warnings we parse are rejoined (including synthetic mid-line
/// warnings directly after TeX file-stack tokens), never across the start of
/// a new transcript record, and a line that cannot be resolved is counted as
/// uncertain rather than silently dropped.
fn rejoin_wrapped_warning_lines(
    log: &str,
    re_ref: &Regex,
    re_cite: &Regex,
    re_dup_lbl: &Regex,
) -> (String, usize) {
    let lines: Vec<&str> = log.lines().collect();
    let mut repaired = String::with_capacity(log.len());
    let mut uncertain = 0usize;
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        let matcher = warning_matcher_for_line(line, re_ref, re_cite, re_dup_lbl);
        let Some(re) = matcher else {
            repaired.push_str(line);
            repaired.push('\n');
            idx += 1;
            continue;
        };
        let wrap_width = line.len();
        let mut joined = line.to_owned();
        let mut consumed = 1usize;
        let mut resolved = false;
        loop {
            if re.is_match(&joined) {
                resolved = true;
                break;
            }
            if wrap_width < TEX_MIN_MAX_PRINT_LINE {
                break;
            }
            let previous = lines[idx + consumed - 1];
            if previous.len() != wrap_width {
                break;
            }
            let Some(next) = lines.get(idx + consumed) else {
                break;
            };
            if starts_new_log_record(next) {
                break;
            }
            joined.push_str(next);
            consumed += 1;
        }
        if resolved {
            repaired.push_str(&joined);
            idx += consumed;
        } else {
            repaired.push_str(line);
            idx += 1;
            uncertain += 1;
        }
        repaired.push('\n');
    }
    (repaired, uncertain)
}

/// Parse pdflatex `.log`, `.aux`, and BibTeX `.blg` diagnostics:
/// overfull hbox/vbox warnings (both `>1pt` severe and ALL TeX kernel boxes `>0.1pt`),
/// `Float too large for page`, duplicate labels, missing font characters,
/// undefined references & citations (rejoined across TeX `max_print_line` log
/// wraps), BibTeX errors, and body page count from
/// `\newlabel{tofu-pipeline-body-end}`.
pub fn parse_compile_logs(log_text: &str, aux_text: Option<&str>, blg_text: Option<&str>) -> Value {
    // If `log_text` is a multi-pass `latexmk` transcript, analyze ONLY the final TeX pass
    // so resolved pass-1 undefined references/citations never poison compile QA!
    let final_pass_log = [
        "This is pdfTeX",
        "This is XeTeX",
        "This is LuaTeX",
        "This is LuaHBTeX",
    ]
    .iter()
    .filter_map(|banner| log_text.rfind(banner))
    .max()
    .map(|pos| &log_text[pos..])
    .unwrap_or(log_text);

    static RE_OVERFULL: OnceLock<Regex> = OnceLock::new();
    static RE_UNDEF_REF: OnceLock<Regex> = OnceLock::new();
    static RE_UNDEF_CITE: OnceLock<Regex> = OnceLock::new();
    static RE_BIB_ERR: OnceLock<Regex> = OnceLock::new();
    static RE_BODY_END: OnceLock<Regex> = OnceLock::new();
    static RE_FIG_PAGE: OnceLock<Option<Regex>> = OnceLock::new();
    static RE_FLOAT_LARGE: OnceLock<Regex> = OnceLock::new();
    static RE_DUP_LABEL: OnceLock<Regex> = OnceLock::new();
    static RE_MISSING_CHAR: OnceLock<Regex> = OnceLock::new();
    static RE_FLOAT_SPEC: OnceLock<Option<Regex>> = OnceLock::new();

    let re_over = RE_OVERFULL.get_or_init(|| {
        Regex::new(r"(?m)^Overfull \\([hv])box \(([\d.]+)pt too \w+\)(.*)$")
            .expect("valid static regex: tex_overfull")
    });
    let re_ref = RE_UNDEF_REF.get_or_init(|| {
        Regex::new(r"LaTeX Warning: Reference `([^'\n]+)' on page \d+ undefined")
            .expect("valid static regex: tex_undef_ref")
    });
    let re_cite = RE_UNDEF_CITE.get_or_init(|| {
        Regex::new(r"(?:LaTeX|Package natbib) Warning: Citation `([^'\n]+)' on page \d+ undefined")
            .expect("valid static regex: tex_undef_cite")
    });
    let re_bib = RE_BIB_ERR.get_or_init(|| {
        Regex::new(r"(?m)^(.*)---line \d+ of file").expect("valid static regex: bib_err")
    });
    let re_body = RE_BODY_END.get_or_init(|| {
        Regex::new(r"\\newlabel\{tofu-pipeline-body-end\}\{\{[^}]*\}\{(\d+)\}")
            .expect("valid static regex: tex_body_end")
    });
    let re_float_large = RE_FLOAT_LARGE.get_or_init(|| {
        Regex::new(r"(?m)^LaTeX Warning: Float too large for page.*$")
            .expect("valid static regex: tex_float_large")
    });
    let re_dup_lbl = RE_DUP_LABEL.get_or_init(|| {
        Regex::new(r"LaTeX Warning: Label `([^'\n]+)' multiply defined")
            .expect("valid static regex: tex_dup_label")
    });
    let re_missing_char = RE_MISSING_CHAR.get_or_init(|| {
        Regex::new(r"(?m)^Missing character:.*$").expect("valid static regex: tex_missing_char")
    });

    // Rejoin warnings TeX wrapped at its configured max_print_line before
    // scanning, but only inside the final pass so early-pass warnings can
    // never leak in.
    let (rejoined_log, unresolved_warning_lines) =
        rejoin_wrapped_warning_lines(final_pass_log, re_ref, re_cite, re_dup_lbl);
    let parse_uncertain = unresolved_warning_lines > 0;
    let final_pass_log = rejoined_log.as_str();

    // Walk `final_pass_log` line-by-line while tracking TeX's `(...file.tex` / `)` open-file
    // stack so every `Overfull \hbox` / `\vbox` reports the exact owning `.tex` file!
    let mut file_stack: Vec<Option<String>> = Vec::new();
    let mut overfull = Vec::new();
    let mut all_overfull = Vec::new();
    let mut overfull_vbox_count = 0usize;
    for line in final_pass_log.lines() {
        if let Some(cap) = re_over.captures(line) {
            let axis = &cap[1];
            let pts = cap[2].parse::<f64>().unwrap_or(0.0);
            let cur_file = file_stack.iter().rev().find_map(|f| f.as_ref()).cloned();
            let mut entry = json!({
                "box": format!("{axis}box"),
                "pt": (pts * 100.0).round() / 100.0,
                "context": cap[3].trim(),
            });
            if let Some(f) = cur_file {
                entry["file"] = json!(f);
            }
            if axis == "v" {
                overfull_vbox_count += 1;
            }
            all_overfull.push(entry.clone());
            if pts > 1.0 {
                overfull.push(entry);
            }
        }
        // Update parenthesis-delimited file stack on non-error TeX transcript lines.
        let bytes = line.as_bytes();
        let mut idx = 0usize;
        while idx < bytes.len() {
            if bytes[idx] == b'(' {
                let start = idx + 1;
                let mut end = start;
                while end < bytes.len()
                    && !matches!(bytes[end], b' ' | b'\t' | b')' | b'(' | b'\r' | b'\n')
                {
                    end += 1;
                }
                let tok = &line[start..end];
                let clean = tok.strip_prefix("./").unwrap_or(tok);
                let is_tex = clean.ends_with(".tex")
                    || clean.ends_with(".bbl")
                    || clean.ends_with(".sty")
                    || clean.ends_with(".cls");
                file_stack.push(if is_tex {
                    Some(clean.to_string())
                } else {
                    None
                });
                idx = end;
                continue;
            } else if bytes[idx] == b')' {
                file_stack.pop();
            }
            idx += 1;
        }
    }

    let mut undef_refs: Vec<String> = re_ref
        .captures_iter(final_pass_log)
        .map(|c| c[1].to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    undef_refs.sort();

    let mut undef_cites: Vec<String> = re_cite
        .captures_iter(final_pass_log)
        .map(|c| c[1].to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    undef_cites.sort();

    let float_too_large: Vec<String> = re_float_large
        .find_iter(final_pass_log)
        .map(|m| m.as_str().trim().to_string())
        .collect();

    let mut duplicate_labels: Vec<String> = re_dup_lbl
        .captures_iter(final_pass_log)
        .map(|c| c[1].to_string())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    duplicate_labels.sort();

    let missing_characters: Vec<String> = re_missing_char
        .find_iter(final_pass_log)
        .map(|m| m.as_str().trim().to_string())
        .collect();

    let float_specifier_warnings: Vec<String> = RE_FLOAT_SPEC
        .get_or_init(|| {
            Regex::new(r"(?m)^LaTeX Warning: `[!htbp]+' float specifier changed to `[^']+'\.?$")
                .ok()
        })
        .as_ref()
        .map(|re| {
            re.find_iter(final_pass_log)
                .map(|m| m.as_str().trim().to_string())
                .collect()
        })
        .unwrap_or_default();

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
    static RE_TOTAL_PAGES: OnceLock<Regex> = OnceLock::new();
    let re_total_pages = RE_TOTAL_PAGES.get_or_init(|| {
        Regex::new(r"Output written on [^\n]+\((\d+)\s+pages?,")
            .expect("valid static regex: total_pages")
    });
    let total_pages = re_total_pages
        .captures(final_pass_log)
        .and_then(|c| c[1].parse::<u64>().ok());

    static RE_APP_EXPLICIT: OnceLock<Regex> = OnceLock::new();
    let re_app_explicit = RE_APP_EXPLICIT.get_or_init(|| {
        Regex::new(r"\\newlabel\{tofu-pipeline-appendix-start\}\{\{[^}]*\}\{(\d+)\}")
            .expect("valid static regex: app_explicit")
    });
    static RE_APP_TOC: OnceLock<Regex> = OnceLock::new();
    let re_app_toc = RE_APP_TOC.get_or_init(|| {
        Regex::new(r"\\contentsline\s*\{section\}\{\\numberline\s*\{A\}[^}]*\}\{(\d+)\}")
            .expect("valid static regex: app_toc")
    });
    static RE_APP_LABEL: OnceLock<Regex> = OnceLock::new();
    let re_app_label = RE_APP_LABEL.get_or_init(|| {
        Regex::new(r"\\newlabel\{([^}]+)\}\{\{A(?:\.1)?\}\{(\d+)\}")
            .expect("valid static regex: app_label")
    });
    let min_app_page = body_pages.unwrap_or(1);
    let appendix_start_page = aux_text.and_then(|aux| {
        re_app_explicit
            .captures(aux)
            .and_then(|c| c[1].parse::<u64>().ok())
            .or_else(|| {
                re_app_toc
                    .captures(aux)
                    .and_then(|c| c[1].parse::<u64>().ok())
            })
            .or_else(|| {
                re_app_label
                    .captures_iter(aux)
                    .filter(|c| {
                        let k = &c[1];
                        !k.starts_with("fig:") && !k.starts_with("tab:") && !k.starts_with("eq:")
                    })
                    .filter_map(|c| c[2].parse::<u64>().ok())
                    .filter(|p| *p >= min_app_page)
                    .min()
            })
    });
    let appendix_pages = match (appendix_start_page, total_pages) {
        (Some(start), Some(tot)) if tot >= start => Some(tot - start + 1),
        _ => None,
    };
    let mut overview_page = None;
    let mut results_page = None;
    if let (Some(aux), Some(re)) = (
        aux_text,
        RE_FIG_PAGE
            .get_or_init(|| {
                Regex::new(r"(?m)^\\newlabel\{fig:(overview|results)\}\{\{[^}]*\}\{(\d+)\}").ok()
            })
            .as_ref(),
    ) {
        for label in re.captures_iter(aux) {
            let page = label[2].parse::<u64>().ok().filter(|page| *page > 0);
            match &label[1] {
                "overview" => overview_page = page,
                "results" => results_page = page,
                _ => {}
            }
        }
    }

    let clean = overfull.is_empty()
        && float_too_large.is_empty()
        && duplicate_labels.is_empty()
        && missing_characters.is_empty()
        && undef_refs.is_empty()
        && undef_cites.is_empty()
        && bib_errors.is_empty()
        && !parse_uncertain;

    json!({
        "clean": clean,
        "parse_uncertain": parse_uncertain,
        "overfull_count": overfull.len(),
        "overfull_boxes": overfull,
        "all_overfull_count": all_overfull.len(),
        "all_overfull_boxes": all_overfull,
        "overfull_vbox_count": overfull_vbox_count,
        "float_too_large": float_too_large,
        "float_specifier_warnings": float_specifier_warnings,
        "duplicate_labels": duplicate_labels,
        "missing_characters": missing_characters,
        "undefined_references": undef_refs,
        "undefined_citations": undef_cites,
        "bibtex_errors": bib_errors,
        "body_pages": body_pages,
        "total_pages": total_pages,
        "appendix_start_page": appendix_start_page,
        "appendix_pages": appendix_pages,
        "overview_page": overview_page,
        "results_page": results_page,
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
        vertical_marker: None,
        annotations: Vec::new(),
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
mod compile_log_tests;
#[cfg(test)]
mod tests;
