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

fn sanitize_markdown_outside_math(text: &str) -> String {
    static RE_MD_BOLD: OnceLock<Regex> = OnceLock::new();
    static RE_MD_CODE: OnceLock<Regex> = OnceLock::new();
    let re_bold = RE_MD_BOLD.get_or_init(|| {
        Regex::new(r"\*\*([^\*\n]{1,120}?)\*\*").expect("valid static regex: md_bold")
    });
    let re_code = RE_MD_CODE
        .get_or_init(|| Regex::new(r"`([^`\n]{1,80}?)`").expect("valid static regex: md_code"));

    // Process line by line, skipping full-line LaTeX comments and splitting on `$...$`.
    let mut lines_out = Vec::new();
    for line in text.lines() {
        if line.trim_start().starts_with('%') {
            lines_out.push(line.to_string());
            continue;
        }
        let mut rebuilt = String::with_capacity(line.len());
        let mut in_math = false;
        let mut chunk_start = 0usize;
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'$' {
                let seg = &line[chunk_start..i];
                if !in_math {
                    let s1 = re_bold.replace_all(seg, r"\textbf{$1}");
                    let s2 = re_code.replace_all(&s1, r"\texttt{$1}");
                    rebuilt.push_str(&s2);
                } else {
                    rebuilt.push_str(seg);
                }
                rebuilt.push('$');
                in_math = !in_math;
                chunk_start = i + 1;
            }
            i += 1;
        }
        let tail = &line[chunk_start..];
        if !in_math {
            let s1 = re_bold.replace_all(tail, r"\textbf{$1}");
            let s2 = re_code.replace_all(&s1, r"\texttt{$1}");
            rebuilt.push_str(&s2);
        } else {
            rebuilt.push_str(tail);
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
                if at_line_start {
                    // Genuine full-line comment: copy verbatim to newline.
                    while i < n && chars[i].1 != '\n' {
                        out.push(chars[i].1);
                        i += 1;
                    }
                } else if !in_math {
                    // Unescaped bare `%` mid-line (e.g., `82.1% accuracy`): escape to `\%`.
                    out.push_str("\\%");
                    i += 1;
                } else {
                    out.push_str("\\%");
                    i += 1;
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
mod tests {
    use super::*;

    fn digits_key(len: usize) -> String {
        "0123456789".chars().cycle().take(len).collect()
    }

    fn author_year_key(len: usize) -> String {
        let mut key = String::from("smith2020");
        let mut next = 0usize;
        while key.len() < len {
            key.push((b'a' + (next % 26) as u8) as char);
            next += 1;
        }
        key.truncate(len);
        key
    }

    /// Wrap a logical TeX log line exactly as TeX does at `max_print_line`
    /// (every `width` bytes, without preferring spaces).
    fn wrap_tex_line(width: usize, line: &str) -> String {
        let mut wrapped = String::new();
        let mut start = 0usize;
        while start + width < line.len() {
            wrapped.push_str(&line[start..start + width]);
            wrapped.push('\n');
            start += width;
        }
        wrapped.push_str(&line[start..]);
        wrapped
    }

    fn string_list(value: &Value) -> Vec<String> {
        value
            .as_array()
            .expect("array value")
            .iter()
            .map(|row| row.as_str().expect("string row").to_string())
            .collect()
    }

    #[test]
    fn new_outline_requires_title_suggestions_with_reasons_and_limits() {
        let sections = REQUIRED_SECTIONS.map(|id| json!({"id":id,"takeaway":id}));
        let valid = json!({"title":"When pooling fails","support":"Held-out accuracy fell",
            "boundary":"Only repeated keys","difference":"Tests the bounded case"});
        let mut plan = json!({"sections":sections,"opening_rationale":"Lead with the definition.","title_options":[valid]});
        assert!(outline_errors(&plan).is_empty());
        for options in [
            Value::Null,
            json!([]),
            json!("draft title"),
            json!([{"title":"Pool"}]),
        ] {
            plan["title_options"] = options;
            assert!(outline_errors(&plan)
                .iter()
                .any(|err| err.contains("title_options")));
        }
    }

    #[test]
    fn linked_opening_rejects_reversed_signs_in_values_and_captions() {
        let claims = json!([{"evidence":"The measured change was −8.36%."}]);
        let mut plan = json!({"figure1_spec":{"kind":"bar","categories":["Change"],
            "series":[{"name":"Model","values":[-8.36]}],"ylabel":"Change (%)"},
            "figure1_caption":"Change was −8.36%."});
        assert_eq!(linked_opening_errors(&plan, &claims), Vec::<String>::new());
        plan["figure1_spec"]["series"][0]["values"][0] = json!(8.36);
        assert!(!linked_opening_errors(&plan, &claims).is_empty());
        plan["figure1_spec"]["series"][0]["values"][0] = json!(-8.36);
        plan["figure1_caption"] = json!("Change was +8.36%.");
        assert!(!linked_opening_errors(&plan, &claims).is_empty());
    }

    #[test]
    fn opening_visual_checks_adjacent_array_measurements_individually() {
        let mut plan = json!({"figure1_spec":{"kind":"bar","categories":["A","B"],
            "series":[{"name":"Model","values":[71.5,83.9]}],"ylabel":"Accuracy (%)",
            "title":"Performance (%)"},"figure1_caption":"Paired measurements."});
        let brief = json!({"sources_text":"A scored 71.5% and B scored 83.9%."});
        assert!(opening_figure(&plan, &brief).unwrap().unwrap().wide);
        plan["figure1_caption"] = json!("Figure 1. Paired measurements.");
        assert_eq!(
            opening_figure(&plan, &brief).unwrap().unwrap().caption,
            "Paired measurements."
        );
        plan["figure1_caption"] = json!("Figure 1: Gains of 98.2%.");
        assert!(opening_figure(&plan, &brief)
            .err()
            .unwrap()
            .contains("98.2"));
        plan["figure1_caption"] = json!("Paired measurements.");
        plan["figure1_spec"]["series"][0]["values"][1] = json!(92.7);
        assert!(opening_figure(&plan, &brief)
            .err()
            .unwrap()
            .contains("92.7"));
    }

    fn concrete_hero_plan() -> Value {
        json!({
            "figure1_spec": {
                "kind": "concept_hero",
                "concrete_example": "A café remaking a spilled oat latte",
                "stages": [
                    {"short_label": "Order slip", "role": "input"},
                    {"short_label": "Steam milk", "role": "process"},
                    {"short_label": "Pour espresso", "role": "process"},
                    {"short_label": "Oat latte", "role": "output"}
                ]
            },
            "figure1_caption": "The same order slip rebuilds the oat latte step by step."
        })
    }

    #[test]
    fn opening_concept_hero_requires_a_concrete_example_and_short_role_labels() {
        let brief = json!({"sources_text": ""});
        let mut plan = concrete_hero_plan();
        let figure = opening_figure(&plan, &brief).unwrap().unwrap();
        assert!(!figure.wide);
        for expected in [
            "A café remaking a spilled oat latte",
            "Order slip",
            "Steam milk",
            "Pour espresso",
            "Oat latte",
        ] {
            assert!(
                figure.tex.contains(expected),
                "missing {expected}: {}",
                figure.tex
            );
        }
        assert!(figure.tex.contains("(n0.south) -- (n1.north)"));
        assert!(linked_opening_errors(&plan, &json!([])).is_empty());

        // Missing concrete example is rejected at the shared outline gate.
        plan["figure1_spec"]["concrete_example"] = json!("");
        let errs = linked_opening_errors(&plan, &json!([]));
        assert!(
            errs.iter().any(|e| e.contains("concrete_example")),
            "{errs:?}"
        );
        plan["figure1_spec"]["concrete_example"] = json!("A café remaking a spilled oat latte");

        // Metric-number piles are rejected even when the numbers appear in sources.
        plan["figure1_spec"]["stages"][1]["short_label"] = json!("87.3% / 91.1% / 72.0%");
        let grounded = json!([{"evidence": "Scores were 87.3% / 91.1% / 72.0%."}]);
        let errs = linked_opening_errors(&plan, &grounded);
        assert!(
            errs.iter().any(|e| e.contains("contains a number")),
            "{errs:?}"
        );
        plan["figure1_spec"]["stages"][1]["short_label"] = json!("Steam milk");

        // Bullet/long-list blobs are rejected instead of overflowing a node.
        plan["figure1_spec"]["stages"][2]["short_label"] = json!("- Steam milk\n- Pour espresso");
        let err = opening_figure(&plan, &brief).err().unwrap();
        assert!(
            err.contains("multi-line") || err.contains("bullet/list"),
            "{err}"
        );
        plan["figure1_spec"]["stages"][2]["short_label"] = json!("Pour espresso");

        // Roles must follow input -> process* -> output and stage count is 3-6.
        plan["figure1_spec"]["stages"][1]["role"] = json!("output");
        let err = opening_figure(&plan, &brief).err().unwrap();
        assert!(err.contains("role"), "{err}");
        plan["figure1_spec"]["stages"][1]["role"] = json!("process");
        plan["figure1_spec"]["stages"][1]
            .as_object_mut()
            .unwrap()
            .remove("role");
        let err = opening_figure(&plan, &brief).err().unwrap();
        assert!(err.contains("role"), "{err}");
        plan["figure1_spec"]["stages"][1]["role"] = json!("process");
        plan["figure1_spec"]["stages"]
            .as_array_mut()
            .unwrap()
            .truncate(2);
        let err = opening_figure(&plan, &brief).err().unwrap();
        assert!(err.contains("semantic stages"), "{err}");
    }

    #[test]
    fn novelty_quotes_bind_number_and_work_boundaries_at_the_same_source_occurrence() {
        let neighbors = [json!({"title":"Pool", "bib_key":"pool24",
            "summary":"The change was −9.5% on held-out cases. Other trials reached 9.5%."})];
        let audit = |survey: &str, quote: &str| {
            ground_positions(
                &neighbors,
                survey,
                &json!({
                    "closest":0, "positions":[{"neighbor":0, "quote":quote, "they_do":"pool first",
                        "we_add":"merge on demand","shared_assumption":"bounded storage","delta_clear":true}]
                }),
            )
        };
        for (survey, quote) in [
            ("", "9.5% on held-out cases"),
            ("pool24 lost 8.2% under load.", "pool24 lost 8.2"),
            (
                "xpool24 lost under load. pool24 used a different setup.",
                "pool24 lost under load.",
            ),
            ("No change for pool24b.", "No change for pool24"),
        ] {
            assert_ne!(audit(survey, quote)["errors"], json!([]), "{quote}");
        }
        assert_eq!(audit("", "−9.5% on held-out cases")["errors"], json!([]));
        let survey = "xpool24 lost under load. Later, pool24 lost under load.";
        assert_eq!(
            audit(survey, "pool24 lost under load.")["errors"],
            json!([])
        );
    }

    #[test]
    fn novelty_requires_a_grounded_difference_from_the_actual_closest_neighbor() {
        let neighbors = vec![
            json!({"title":"Cache","summary":"Evict by recency."}),
            json!({"title":"Pool","bib_key":"pool24"}),
        ];
        let survey = "pool24 pools tokens before retrieval.";
        let mut reply = json!({"closest":0, "positions":[
            {"neighbor":0,"quote":"Evict by recency.","they_do":"recency eviction","we_add":"merge by key","shared_assumption":"finite cache","delta_clear":true},
            {"neighbor":1,"quote":survey,"they_do":"pool first","we_add":"merge on demand","shared_assumption":"bounded storage","delta_clear":true}
        ]});
        let audit = ground_positions(&neighbors, survey, &reply);
        assert_eq!(audit["errors"], json!([]));
        assert_eq!(audit["positions"][0]["title"], "Cache");
        assert_eq!(audit["positions"][1]["source"], "survey");
        for bad in [
            json!({"delta_clear":true}),
            json!({"closest":1,"positions":[]}),
        ] {
            assert_ne!(
                ground_positions(&neighbors, survey, &bad)["errors"],
                json!([])
            );
        }
        for (key, value) in [
            ("neighbor", json!(1)),
            ("quote", json!(survey)),
            ("delta_clear", json!(false)),
            ("we_add", json!("")),
        ] {
            let mut bad = reply.clone();
            bad["positions"][0][key] = value;
            assert_ne!(
                ground_positions(&neighbors, survey, &bad)["errors"],
                json!([]),
                "{key}"
            );
        }
        reply["positions"][1]["quote"] = json!("pool24");
        assert_ne!(
            ground_positions(&neighbors, survey, &reply)["errors"],
            json!([])
        );
        reply["positions"][1]["quote"] = json!("pools tokens");
        assert_ne!(
            ground_positions(&neighbors, survey, &reply)["errors"],
            json!([])
        );
    }

    #[test]
    fn evidence_uses_only_linked_results_and_routes_gaps_to_experiments() {
        let facts = json!([
            {"id":"main","source":"results","text":"Held-out accuracy fell from 86.71 to 81.32."},
            {"id":"other","source":"survey","text":"Earlier work reports 97.54."}
        ]);
        let finding =
            json!({"claim":"Accuracy fell to 81.32.","fact_ids":["main"],"strength":"strong"});
        let gap = json!({"claim":"Generalizes to other domains","strength":"none","fact_ids":[],"experiment":{"comparison":"new method vs frozen baseline","metric":"accuracy","falsifier":"no gain under matched budgets"}});
        let audit = ground_claims(&facts, &json!([finding, gap]));
        assert_eq!(audit["errors"], json!([]), "{audit}");
        assert_eq!(audit["claims"].as_array().unwrap().len(), 1);
        assert_eq!(audit["claims"][0]["evidence"], facts[0]["text"]);
        assert_eq!(audit["experiment_requests"][0]["claim"], gap["claim"]);
        for invalid in [
            json!({"strength":"strong"}),
            json!({"claim":"Result","strength":"moderate","fact_ids":["missing"]}),
            json!({"claim":"Claim 97.54","strength":"strong","fact_ids":["other"]}),
            json!({"claim":"Claim 97.54","strength":"strong","fact_ids":["main"]}),
            json!({"claim":"Claim","strength":"weak","fact_ids":[]}),
        ] {
            let bad = ground_claims(&facts, &json!([finding, invalid]));
            assert!(!bad["errors"].as_array().unwrap().is_empty(), "{invalid}");
        }
        assert!(!ground_claims(&facts, &json!([gap]))["errors"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn section_provenance_skips_pairwise_math_until_a_derived_value_is_needed() {
        let facts = json!([{"source":"results","text":"Effect −8.36%."}]);
        let claims = json!([{"evidence":"Effect −8.36%."}]);
        let sources = ManuscriptEvidence::new(
            &facts,
            &claims,
            "accuracy=82.10\naccuracy=71.40",
            "year={2024}",
        );
        let results = sources.section("experiments");
        assert!(results
            .unsourced(r"Compared with 2024 work, we reach 82.10\%.")
            .is_empty());
        assert!(results.results.derived.get().is_none());
        assert!(results.unsourced("The gap is 10.70.").is_empty());
        assert!(results.results.derived.get().is_some());
        let headline = sources.section("abstract");
        assert!(headline.unsourced(r"Effect −8.36\%.").is_empty());
        for bad in [r"Effect 8.36\%.", r"Effect −8.36.", r"Effect 20.24\%."] {
            assert!(!headline.unsourced(bad).is_empty(), "{bad}");
        }
    }

    #[test]
    fn evidence_repairs_only_fill_rejected_fields_and_preserve_null_results_and_gaps() {
        let facts = json!([{"id":"r","source":"results","text":"No gain at 72%."}]);
        let rows = json!([
            {"claim":"No gain at 72%.","strength":"strong","fact_ids":["r"]},
            {"claim":"Works on unseen languages","strength":"none",
                "experiment":{"comparison":"matched baseline","metric":"accuracy","falsifier":"no gain"}},
            {"claim":"Accuracy was 72%.","strength":"moderate","fact_ids":["missing"]},
            {"claim":"Robust to noise","strength":"weak"}
        ]);
        let review = review_claims(&facts, &rows);
        assert_eq!(review.repairs.len(), 2);
        let fix = json!({"row":2,"fact_ids":["r"]});
        let plan = json!({"row":3,"experiment":{"comparison":"clean vs noisy","metric":"recall","falsifier":"lower recall"}});
        let repaired = review.apply_repairs(&json!([plan, fix]));
        assert_eq!(repaired["errors"], json!([]));
        assert_eq!(repaired["claims"][0]["claim"], rows[0]["claim"]);
        assert_eq!(repaired["claims"][1]["strength"], "moderate");
        assert_eq!(
            repaired["experiment_requests"][0]["claim"],
            rows[1]["claim"]
        );
        assert_eq!(
            repaired["experiment_requests"][1]["claim"],
            rows[3]["claim"]
        );
        for bad in [
            json!([]),
            json!([fix, fix]),
            json!([fix,{"row":3,"fact_ids":["r"]}]),
            json!([fix,plan,{"row":0,"fact_ids":[]}]),
            json!([plan,{"row":2,"fact_ids":["r"],"strength":"strong"}]),
            json!([plan,{"row":2,"fact_ids":["r"],"claim":"Huge gain."}]),
        ] {
            let refused = review.apply_repairs(&bad);
            assert_ne!(refused["errors"], json!([]), "{bad}");
            assert_eq!(refused["claims"][0]["claim"], rows[0]["claim"]);
            assert_eq!(refused["experiment_requests"][0]["claim"], rows[1]["claim"]);
        }
        let gaps = json!([rows[1]]);
        let only_gaps = review_claims(&facts, &gaps);
        assert!(only_gaps.repairs.is_empty());
        assert_ne!(only_gaps.audit["errors"], json!([]));
    }

    #[test]
    fn dossier_quotes_must_preserve_the_local_sign_precision_and_unit() {
        let sources = std::collections::HashMap::from([(
            "results".into(),
            "Control 12. Measured 12.38%. Delta −12.38%. N=12,500. Shift 12e-3. Run 12K. Other 12.38% and 12.38 units.".into(),
        )]);
        let check = |text: &str| {
            dossier_errors(
                &json!([{"id":"x","source":"results","text":text}]),
                &sources,
            )
        };
        for partial in [
            "Measured 12",
            "Measured 12.38",
            "12.38%. N",
            "N=12",
            "Shift 12",
            "Run 12",
        ] {
            assert!(!check(partial).is_empty(), "{partial}");
        }
        for complete in [
            "Measured 12.38%",
            "−12.38%. N=12,500",
            "12.38%",
            "12.38",
            "Shift 12e-3",
            "Run 12K",
        ] {
            assert!(check(complete).is_empty(), "{complete}");
        }
    }

    #[test]
    fn dossier_refuses_fictional_sources_duplicate_ids_and_out_of_context_numbers() {
        let facts = json!([{"id":"f","source":"results","text":"Accuracy 88.72"}]);
        let sources = std::collections::HashMap::from([(
            "results".into(),
            "Run A: Accuracy 88.72. Run B: Recall 97.36.".into(),
        )]);
        assert_eq!(dossier_errors(&facts, &sources), Vec::<String>::new());
        for bad in [
            json!([{"id":"f","source":"imaginary","text":"Accuracy 97.36"}]),
            json!([facts[0], facts[0]]),
            json!([{"id":"f","source":"results","text":"Accuracy 97.36"}]),
            json!([{"source":"results","text":"Accuracy 88.72"}]),
        ] {
            assert!(!dossier_errors(&bad, &sources).is_empty(), "{bad}");
        }
    }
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
    fn cited_keys_include_natbib_notes_and_skip_commented_out_references() {
        let text = r"Rates reached 90\% \citep*[see {Fig. 2}][pp. 3--4]{one, two}. % \cite{draft}
            \citet [also] {three} and \citeauthor{one}. \\cite{literal}
            \citep[updated in \citeyear{four}]{five}.";
        assert_eq!(cited_keys(text), ["one", "two", "three", "four", "five"]);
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
        let log = "(./main.tex (./sections/method.tex\n\
                   Overfull \\hbox (14.25pt too wide) in paragraph at lines 10--12\n\
                   Overfull \\hbox (0.5pt too wide) in paragraph at lines 14--15\n\
                   )\n\
                   LaTeX Warning: Reference `fig:missing' on page 3 undefined.\n\
                   Package natbib Warning: Citation `ghost2025' on page 4 undefined.\n)";
        let aux = "\\newlabel{tofu-pipeline-body-end}{{5}{9}{Conclusion}{section.5}{}}\n\\newlabel{fig:overview}{{1}{2}{A}{figure.1}{}}";
        let parsed = parse_compile_logs(log, Some(aux), None);
        assert_eq!(parsed["clean"], false);
        assert_eq!(parsed["overfull_count"], 1);
        assert_eq!(parsed["overfull_boxes"][0]["file"], "sections/method.tex");
        assert_eq!(parsed["undefined_references"], json!(["fig:missing"]));
        assert_eq!(parsed["undefined_citations"], json!(["ghost2025"]));
        assert_eq!(parsed["body_pages"], 9);
        assert_eq!(parsed["overview_page"], 2);
        let labels =
            format!("{aux}\n\\newlabel{{fig:results}}{{{{2}}{{5}}{{Scores}}{{figure.2}}{{}}}}");
        assert_eq!(
            parse_compile_logs("", Some(&labels), None)["results_page"],
            5
        );
        assert!(parsed["results_page"].is_null());
        assert!(parse_compile_logs("", None, None)["overview_page"].is_null());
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

    #[test]
    fn sanitizer_fixes_weak_model_latex_mistakes_idempotently() {
        let allowed: HashSet<String> = ["xiao2024".into(), "li_2024".into()].into_iter().collect();
        let messy = "```latex\n\\section{Experiments}\n\\label{sec:exp}\n\
            Our **SpecFold** achieves 82.1% accuracy (2.9× faster, ±0.8) on `long_bench` — see R&D notes \
            and KV_cache metrics \\citep{Xiao2024; li2024}.\n\
            \\begin{equation}\n\\mathbf{K}_e^\\top \\mathbf{V}_e \\le 1.\n\\end{equation}\n```";
        let clean = sanitize_section_latex(messy, &allowed);
        assert!(
            !clean.contains("```") && !clean.contains("\\section{"),
            "{clean}"
        );
        assert!(clean.contains("\\textbf{SpecFold}"), "{clean}");
        assert!(clean.contains("82.1\\%"), "{clean}");
        assert!(
            clean.contains("$\\times$") && clean.contains("$\\pm$"),
            "{clean}"
        );
        assert!(clean.contains("\\texttt{long_bench}"), "{clean}");
        assert!(clean.contains("R\\&D"), "{clean}");
        assert!(clean.contains("KV\\_cache"), "{clean}");
        assert!(clean.contains("\\citep{xiao2024, li_2024}"), "{clean}");
        assert!(
            clean.contains("\\mathbf{K}_e^\\top"),
            "math subscripts untouched: {clean}"
        );
        assert!(
            latex_syntax_errors(&clean).is_empty(),
            "sanitized output must pass syntax gate: {:?}",
            latex_syntax_errors(&clean)
        );
        // Must be idempotent!
        assert_eq!(sanitize_section_latex(&clean, &allowed), clean);

        // Must NEVER escape `&` inside `\begin{aligned}` / `\begin{cases}` / math mode!
        let aligned = "\\begin{equation}\n\\begin{aligned}\n\\|M_b\\|_F &= \\min \\|M_b - X\\|_F \\\\\n&= 0.\n\\end{aligned}\n\\end{equation}";
        let clean_aligned = sanitize_section_latex(aligned, &allowed);
        assert!(
            clean_aligned.contains("&= \\min") && !clean_aligned.contains("\\&="),
            "aligned ampersand must not be escaped: {clean_aligned}"
        );
    }

    #[test]
    fn provenance_allows_structured_scientific_derivations_while_blocking_hallucinations() {
        let sources = vec![
            "Model: Llama-3.1-8B-Instruct, 12.5% KV cache budget, 128K context.\n\
             - Full-KV (Oracle): QA=84.8, Code=80.4, NIAH=99.8, RULER=85.4, KV Mem=16.00 GB, Latency=41.8 ms/token\n\
             - SnapKV: QA=63.4 ± 1.5, Code=65.2 ± 1.0, NIAH=79.4 ± 1.1, RULER=67.9 ± 1.1, KV Mem=2.02 GB, Latency=21.4 ms/token\n\
             - SpecFold (B=512): QA=82.1 ± 0.8, Code=76.9 ± 0.6, NIAH=97.6 ± 0.4, RULER=82.1 ± 0.6, KV Mem=2.01 GB, Latency=14.2 ms/token\n\
             - 8K: SpecFold=84.4±0.5, SnapKV=81.2±0.7\n\
             - 128K: SpecFold=82.1±0.8, SnapKV=63.4±1.5"
                .to_string(),
        ];
        // Legitimate derivations: 84.8-82.1=2.7, 82.1/84.8*100=96.8%, 16.00/2.01=7.96x,
        // 21.4/14.2=1.51x, 81.2-63.4=17.8, 84.4-81.2=3.2, 1-12.5%=0.875, 512/8192=6.25%, oracle mean 87.6.
        let valid_analysis = "SpecFold stays within 2.7 points of oracle QA (retaining 96.8\\% of QA and 95.6\\% of Code; oracle mean 87.6), \
            compresses KV memory by 7.96$\\times$, runs 1.51$\\times$ faster than SnapKV, widens its 8K lead of 3.2 points as SnapKV drops 17.8 points, \
            with discarded fraction 0.875 and 6.25\\% effective ratio at 8K.";
        assert!(
            unsourced_numbers(valid_analysis, &sources).is_empty(),
            "valid derived analysis flagged: {:?}",
            unsourced_numbers(valid_analysis, &sources)
        );
        // Hallucinated numbers MUST still be caught!
        let fabricated = "SpecFold reaches 94.7\\% accuracy at 11.3 ms/token latency.";
        let bad = unsourced_numbers(fabricated, &sources);
        assert!(
            bad.contains(&"94.7".to_string()) && bad.contains(&"11.3".to_string()),
            "{bad:?}"
        );
    }

    #[test]
    fn provenance_allows_structural_refs_and_math_constants_but_blocks_fake_metrics() {
        let sources =
            vec!["LongBench 128000 context accuracy 82.1% and latency 14.2 ms".to_string()];
        let clean = "In Section 3 and Theorem 1, we show (1)~exact $\\mathcal{O}(1)$ overhead, \
            (2)~$L_2$ norm preservation over $\\sum_{i=1}^{n} \\mathbf{K}_i^\\top \\mathbf{V}_i$ with \
            $\\mathbf{\\Sigma}_r^{-1/2}$, reaching 82.1\\% at 128K context (14.2 ms, Figure 2, Eq. (4)).";
        assert!(
            unsourced_numbers(clean, &sources).is_empty(),
            "false positive on legitimate structural/math numbers: {:?}",
            unsourced_numbers(clean, &sources)
        );
        let fabricated = "In Section 3, our method reaches 94.7\\% accuracy at 128K context.";
        assert_eq!(
            unsourced_numbers(fabricated, &sources),
            vec!["94.7".to_string()]
        );
    }

    #[test]
    fn symbol_and_label_registry_extracts_labels_and_symbols() {
        let secs = vec![json!({
            "id": "method",
            "latex": "Let $\\mathbf{K}_e$ and $\\mathcal{O}(d)$ satisfy Eq. \\label{eq:fold} and \\label{thm:gram}."
        })];
        let reg = extract_symbol_and_label_registry(&secs);
        assert_eq!(reg["defined_labels"], json!(["eq:fold", "thm:gram"]));
        assert!(reg["math_symbols"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some("\\mathbf{K}_e")));
    }

    #[test]
    fn compile_log_parser_tracks_all_overfull_float_too_large_and_duplicate_labels() {
        let log = "(./main.tex (./sections/experiments.tex\n\
                   Overfull \\hbox (0.45pt too wide) in paragraph at lines 8--9\n\
                   Overfull \\vbox (6.2pt too high) has occurred while \\output is active\n\
                   LaTeX Warning: Float too large for page by 18.4pt on input line 42.\n\
                   LaTeX Warning: `h' float specifier changed to `ht'.\n\
                   LaTeX Warning: Label `tab:main' multiply defined.\n\
                   Missing character: There is no \u{2713} in font ptmb8t!\n\
                   )\n)";
        let aux = "\\newlabel{tofu-pipeline-body-end}{{5}{8}{Conclusion}{section.5}{}}\n";
        let parsed = parse_compile_logs(log, Some(aux), None);
        assert_eq!(parsed["overfull_count"], 1);
        assert_eq!(parsed["all_overfull_count"], 2);
        assert_eq!(parsed["overfull_vbox_count"], 1);
        assert_eq!(parsed["float_too_large"].as_array().unwrap().len(), 1);
        assert_eq!(
            parsed["float_specifier_warnings"].as_array().unwrap().len(),
            1
        );
        assert_eq!(parsed["duplicate_labels"], json!(["tab:main"]));
        assert_eq!(parsed["missing_characters"].as_array().unwrap().len(), 1);
        assert_eq!(parsed["clean"], false);
    }

    #[test]
    fn compile_log_parser_rejoins_real_natbib_wrapped_keys_for_all_lengths() {
        let log =
            include_str!("../../tests/fixtures/compile_logs/pdflatex_natbib_keys_1_95.log.txt");
        // Real pdflatex broke the 41-character natbib citation warning between
        // "on" and "page"; numeric/author-year keys past 53 columns wrap inside
        // the key itself (53 columns for Reference, 45 for natbib Citation).
        assert!(
            log.contains("' on\n page"),
            "fixture must exercise natbib on/page wrap"
        );
        for key in [digits_key(41), author_year_key(41)] {
            assert!(
                log.contains(&format!(
                    "Package natbib Warning: Citation `{key}' on\n page 1 undefined"
                )),
                "fixture must wrap the 41-char natbib citation between on and page"
            );
        }
        assert!(
            log.contains(&format!("{}\n", &digits_key(80)[..53])),
            "fixture must wrap a reference label key across physical lines"
        );
        assert!(
            log.contains(&format!("{}\n", &digits_key(80)[..45])),
            "fixture must wrap a citation key across physical lines"
        );
        let parsed = parse_compile_logs(log, None, None);
        let mut expected_refs = Vec::new();
        let mut expected_cites = Vec::new();
        for len in 1..=95 {
            expected_refs.push(digits_key(len));
            expected_refs.push(author_year_key(len));
            expected_cites.push(digits_key(len));
            expected_cites.push(author_year_key(len));
        }
        expected_refs.sort();
        expected_cites.sort();
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            expected_refs,
            "every wrapped reference key 1..=95 must keep its exact identity"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            expected_cites,
            "every wrapped natbib citation key 1..=95 must keep its exact identity"
        );
        assert_eq!(parsed["clean"], false);
    }

    #[test]
    fn compile_log_parser_rejoins_real_duplicate_label_warnings() {
        let log = include_str!(
            "../../tests/fixtures/compile_logs/pdflatex_duplicate_labels_wrapped.log.txt"
        );
        let short = format!("dup:{}", "a".repeat(36));
        let long = format!("dup:{}", "b".repeat(86));
        assert_eq!(short.len(), 40);
        assert_eq!(long.len(), 90);
        assert!(
            log.contains("multiply define\nd."),
            "fixture must split the duplicate-label suffix"
        );
        assert!(
            log.contains(&format!("{}\n", &long[..57])),
            "fixture must wrap the duplicate-label key mid-key"
        );
        let parsed = parse_compile_logs(log, None, None);
        let mut expected = vec![short, long];
        expected.sort();
        assert_eq!(string_list(&parsed["duplicate_labels"]), expected);
    }

    #[test]
    fn compile_log_parser_rejoins_real_kernel_citation_warnings() {
        let log = include_str!(
            "../../tests/fixtures/compile_logs/pdflatex_kernel_citations_wrapped.log.txt"
        );
        let lengths = [
            1, 12, 13, 24, 25, 32, 33, 34, 40, 41, 52, 53, 54, 55, 65, 79, 95,
        ];
        let mut expected: Vec<String> = lengths
            .iter()
            .enumerate()
            .map(|(idx, &len)| {
                if idx % 2 == 0 {
                    digits_key(len)
                } else {
                    author_year_key(len)
                }
            })
            .collect();
        expected.sort();
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(string_list(&parsed["undefined_citations"]), expected);
        assert_eq!(parsed["clean"], false);
    }

    fn expected_shape_keys(lengths: &[usize]) -> Vec<String> {
        let mut keys = Vec::new();
        for &len in lengths {
            keys.push(digits_key(len));
            keys.push(author_year_key(len));
        }
        keys.sort();
        keys
    }

    #[test]
    fn compile_log_parser_rejoins_real_natbib_max_print_line_100_keys() {
        let log = include_str!(
            "../../tests/fixtures/compile_logs/pdflatex_natbib_max_print_line_100.log.txt"
        );
        let lengths = [
            1usize, 13, 36, 45, 46, 53, 54, 60, 62, 66, 67, 74, 75, 80, 95,
        ];
        assert!(log.contains(&format!("{}\n", &digits_key(80)[..74])));
        assert!(log.contains(&format!("{}\n", &digits_key(80)[..66])));
        for key in [digits_key(62), author_year_key(62)] {
            assert!(log.contains(&format!(
                "Package natbib Warning: Citation `{key}' on\n page 1 undefined"
            )));
        }
        let expected = expected_shape_keys(&lengths);
        for key in [
            digits_key(60),
            author_year_key(60),
            digits_key(80),
            author_year_key(80),
            digits_key(95),
            author_year_key(95),
        ] {
            assert!(expected.contains(&key));
        }
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(string_list(&parsed["undefined_references"]), expected);
        assert_eq!(string_list(&parsed["undefined_citations"]), expected);
        assert_eq!(parsed["clean"], false);
        assert_eq!(parsed["parse_uncertain"], false);
    }

    #[test]
    fn compile_log_parser_rejoins_real_natbib_max_print_line_60_keys() {
        let log = include_str!(
            "../../tests/fixtures/compile_logs/pdflatex_natbib_max_print_line_60.log.txt"
        );
        let lengths = [1usize, 5, 6, 13, 14, 26, 27, 34, 35, 45, 60, 62, 80, 95];
        assert!(log.contains(&format!("{}\n", &digits_key(80)[..34])));
        assert!(log.contains(&format!("{}\n", &digits_key(80)[..26])));
        let expected = expected_shape_keys(&lengths);
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(string_list(&parsed["undefined_references"]), expected);
        assert_eq!(string_list(&parsed["undefined_citations"]), expected);
        assert_eq!(parsed["clean"], false);
        assert_eq!(parsed["parse_uncertain"], false);
    }

    #[test]
    fn compile_log_parser_rejoins_warnings_at_arbitrary_max_print_line_widths() {
        for width in [60usize, 66, 79, 100, 120, 200] {
            let mut log = String::from("This is pdfTeX, Version 3.141592653\n");
            let mut expected_refs = Vec::new();
            let mut expected_cites = Vec::new();
            for (is_cite, key) in [
                (false, digits_key(60)),
                (false, author_year_key(80)),
                (false, digits_key(95)),
                (true, digits_key(60)),
                (true, author_year_key(80)),
                (true, digits_key(95)),
            ] {
                let msg = if is_cite {
                    expected_cites.push(key.clone());
                    format!(
                        "Package natbib Warning: Citation `{key}' on page 1 undefined on input line 5."
                    )
                } else {
                    expected_refs.push(key.clone());
                    format!("LaTeX Warning: Reference `{key}' on page 1 undefined on input line 4.")
                };
                log.push_str(&wrap_tex_line(width, &msg));
                log.push('\n');
            }
            let duplicate_key = author_year_key(70);
            log.push_str(&wrap_tex_line(
                width,
                &format!("LaTeX Warning: Label `{duplicate_key}' multiply defined."),
            ));
            log.push('\n');
            expected_refs.sort();
            expected_cites.sort();
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                expected_refs,
                "refs at width {width}"
            );
            assert_eq!(
                string_list(&parsed["undefined_citations"]),
                expected_cites,
                "cites at width {width}"
            );
            assert_eq!(
                string_list(&parsed["duplicate_labels"]),
                vec![duplicate_key],
                "duplicate labels at width {width}"
            );
            assert_eq!(parsed["parse_uncertain"], false, "width {width}");
        }
    }

    #[test]
    fn compile_log_parser_reports_only_final_pass_wrapped_warnings() {
        for (log, width) in [
            (
                include_str!("../../tests/fixtures/compile_logs/latexmk_partial_long_keys.log.txt"),
                79usize,
            ),
            (
                include_str!(
                    "../../tests/fixtures/compile_logs/latexmk_max_print_line_100_partial.log.txt"
                ),
                100usize,
            ),
        ] {
            let resolved_ref = format!("sec:{}", author_year_key(37));
            let resolved_ref_long = format!("sec:{}", author_year_key(91));
            let resolved_cite = digits_key(41);
            let resolved_cite_long = digits_key(95);
            let missing_ref = format!("miss:{}", author_year_key(55));
            let missing_cite = format!("ghost{}", digits_key(55));
            assert_eq!(missing_ref.len(), 60);
            assert_eq!(missing_cite.len(), 60);
            let final_pos = log.rfind("This is pdfTeX").expect("final pass banner");
            let early = &log[..final_pos];
            let final_pass = &log[final_pos..];
            for (kind, key) in [
                ("Reference", &resolved_ref),
                ("Reference", &resolved_ref_long),
                ("Citation", &resolved_cite),
                ("Citation", &resolved_cite_long),
            ] {
                let marker = format!("{kind} `{}", &key[..20]);
                assert!(early.contains(&marker), "early pass must warn {kind} {key}");
                assert!(
                    !final_pass.contains(&marker),
                    "final pass must not warn resolved {kind} {key}"
                );
            }
            assert!(
                early.lines().any(|line| line.len() == width
                    && (line.contains("Warning: Reference `")
                        || line.contains("Warning: Citation `"))),
                "width {width}: early pass must contain width-wrapped warnings"
            );
            if width == 79 {
                assert!(early.contains("' on\n page"));
            }
            assert!(final_pass.contains("Warning: Reference `miss:"));
            assert!(final_pass.contains("Warning: Citation `ghost"));
            let parsed = parse_compile_logs(log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec![missing_ref],
                "width {width}"
            );
            assert_eq!(
                string_list(&parsed["undefined_citations"]),
                vec![missing_cite],
                "width {width}"
            );
            assert_eq!(parsed["clean"], false);
            assert_eq!(parsed["parse_uncertain"], false, "width {width}");
        }
    }

    #[test]
    fn compile_log_parser_clean_final_pass_ignores_early_wrapped_warnings() {
        for (log, width) in [
            (
                include_str!(
                    "../../tests/fixtures/compile_logs/latexmk_resolved_long_keys.log.txt"
                ),
                79usize,
            ),
            (
                include_str!(
                    "../../tests/fixtures/compile_logs/latexmk_max_print_line_100_resolved.log.txt"
                ),
                100usize,
            ),
        ] {
            let final_pos = log.rfind("This is pdfTeX").expect("final pass banner");
            let early = &log[..final_pos];
            let final_pass = &log[final_pos..];
            assert!(early.contains("LaTeX Warning: Reference `"));
            assert!(early.contains("Warning: Citation `"));
            if width == 79 {
                assert!(early.contains("' on\n page"));
            }
            assert!(
                early.lines().any(|line| line.len() == width
                    && (line.contains("Warning: Reference `")
                        || line.contains("Warning: Citation `"))),
                "width {width}: early pass must contain width-wrapped warnings"
            );
            assert!(!final_pass.contains("Warning: Reference `"));
            assert!(!final_pass.contains("Warning: Citation `"));
            let parsed = parse_compile_logs(log, None, None);
            assert_eq!(parsed["clean"], true, "width {width}: {parsed}");
            assert_eq!(parsed["parse_uncertain"], false, "width {width}");
            assert!(string_list(&parsed["undefined_references"]).is_empty());
            assert!(string_list(&parsed["undefined_citations"]).is_empty());
            assert_eq!(parsed["overfull_count"], 0);
        }

        // An early pass with a truncated warning must not poison a converged
        // clean final pass.
        let converged = "This is pdfTeX, Version 3.141592653\n\
            LaTeX Warning: Reference `truncated-early-warning\n\
            This is pdfTeX, Version 3.141592653\n\
            Output written on main.pdf (1 page, 123 bytes).\n";
        let parsed = parse_compile_logs(converged, None, None);
        assert_eq!(parsed["clean"], true, "{parsed}");
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
    }

    #[test]
    fn compile_log_parser_does_not_join_unrelated_or_non_wrapped_lines() {
        // A complete warning whose text happens to be exactly `width` columns
        // long must not absorb the following line as a continuation.
        for width in [79usize, 100] {
            let complete_key = author_year_key(width - 64);
            let complete = format!(
                "LaTeX Warning: Reference `{complete_key}' on page 1 undefined on input line 4."
            );
            assert_eq!(complete.len(), width);
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{complete}\n' on page 2 undefined on input line 5.\n"
            );
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec![complete_key],
                "width {width}"
            );
            assert_eq!(parsed["parse_uncertain"], false, "width {width}");
        }

        // A width-exact complete warning immediately followed by a wrapped
        // warning keeps both warnings separate.
        for width in [60usize, 79, 100] {
            let complete_key = author_year_key(width - 48);
            let complete =
                format!("LaTeX Warning: Reference `{complete_key}' on page 1 undefined.");
            assert_eq!(complete.len(), width);
            let wrapped_key = digits_key(80);
            let wrapped = format!(
                "LaTeX Warning: Reference `{wrapped_key}' on page 2 undefined on input line 5."
            );
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{complete}\n{}\n",
                wrap_tex_line(width, &wrapped)
            );
            let mut expected = vec![complete_key, wrapped_key];
            expected.sort();
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                expected,
                "width {width}"
            );
            assert_eq!(parsed["parse_uncertain"], false, "width {width}");
        }

        // A warning broken before it could be a TeX wrap is malformed, not
        // wrapped: never stitch the next line into the key, and never call the
        // log clean while a warning line is unresolved.
        let broken = "This is pdfTeX, Version 3.141592653\n\
                      LaTeX Warning: Reference `short\n\
                      key' on page 1 undefined on input line 4.\n";
        let parsed = parse_compile_logs(broken, None, None);
        assert!(
            string_list(&parsed["undefined_references"]).is_empty(),
            "{parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], true, "{parsed}");
        assert_eq!(parsed["clean"], false, "{parsed}");

        // A width-long unrelated line ending in a warning prefix must not absorb
        // the line after it into a fabricated key.
        for width in [79usize, 100] {
            let filler = format!("{}LaTeX Warning: Reference `fake", "x".repeat(width - 30));
            assert_eq!(filler.len(), width);
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{filler}\nreal' on page 1 undefined on input line 4.\n"
            );
            let parsed = parse_compile_logs(&log, None, None);
            assert!(
                string_list(&parsed["undefined_references"]).is_empty(),
                "width {width}: {parsed}"
            );
            assert_eq!(parsed["parse_uncertain"], false, "width {width}: {parsed}");
            assert_eq!(parsed["clean"], true, "width {width}: {parsed}");
        }

        // Adjacent wrapped warnings stay separate and preserve exact keys at
        // every width.
        for width in [60usize, 79, 100] {
            let key_a = author_year_key(60);
            let key_b = digits_key(60);
            let msg_a =
                format!("LaTeX Warning: Reference `{key_a}' on page 1 undefined on input line 4.");
            let msg_b = format!(
                "Package natbib Warning: Citation `{key_b}' on page 1 undefined on input line 5."
            );
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{}\n{}\n",
                wrap_tex_line(width, &msg_a),
                wrap_tex_line(width, &msg_b)
            );
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec![key_a],
                "width {width}"
            );
            assert_eq!(
                string_list(&parsed["undefined_citations"]),
                vec![key_b],
                "width {width}"
            );
            assert_eq!(parsed["parse_uncertain"], false, "width {width}");
        }
    }

    #[test]
    fn compile_log_parser_does_not_let_truncated_warning_swallow_next_warning() {
        for width in [60usize, 79, 100] {
            let truncated = format!("LaTeX Warning: Reference `{}", "x".repeat(width - 26));
            assert_eq!(truncated.len(), width);
            let next_ref_key = digits_key(80);
            let next_ref = wrap_tex_line(
                width,
                &format!(
                    "LaTeX Warning: Reference `{next_ref_key}' on page 1 undefined on input line 4."
                ),
            );
            let next_cite_key = author_year_key(60);
            let next_cite = wrap_tex_line(
                width,
                &format!(
                    "Package natbib Warning: Citation `{next_cite_key}' on page 1 undefined on input line 5."
                ),
            );
            let complete_ref =
                "LaTeX Warning: Reference `real' on page 1 undefined on input line 6.";
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{truncated}\n{next_ref}\n{next_cite}\n{complete_ref}\n"
            );
            let mut expected_refs = vec![next_ref_key, "real".to_string()];
            expected_refs.sort();
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                expected_refs,
                "width {width}: {parsed}"
            );
            assert_eq!(
                string_list(&parsed["undefined_citations"]),
                vec![next_cite_key],
                "width {width}: {parsed}"
            );
            assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
            assert_eq!(parsed["clean"], false, "width {width}: {parsed}");

            // A width-long warning that closes its key but truncated before
            // `undefined` must not be treated as a reference nor consume the
            // next warning line.
            let partial_key = author_year_key(width - 37);
            let partial = format!("LaTeX Warning: Reference `{partial_key}' on page 1");
            assert_eq!(partial.len(), width);
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{partial}\nLaTeX Warning: Reference `real' on page 1 undefined on input line 5.\n"
            );
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec!["real".to_string()],
                "width {width}: {parsed}"
            );
            assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
            assert_eq!(parsed["clean"], false, "width {width}: {parsed}");
        }
    }

    #[test]
    fn compile_log_parser_marks_truncated_warning_uncertain_and_never_clean() {
        let cases = [
            "This is pdfTeX, Version 3.141592653\n\
             LaTeX Warning: Reference `cut-off-reference\n"
                .to_string(),
            "This is pdfTeX, Version 3.141592653\n\
             Package natbib Warning: Citation `cut-off-citation"
                .to_string(),
            "This is pdfTeX, Version 3.141592653\n\
             LaTeX Warning: Label `cut-off-label\n"
                .to_string(),
            "This is pdfTeX, Version 3.141592653\n\
             LaTeX Warning: Reference `short\n\
             not a continuation\n"
                .to_string(),
            format!(
                "This is pdfTeX, Version 3.141592653\nLaTeX Warning: Reference `{}\n\n",
                "y".repeat(53)
            ),
            format!(
                "This is pdfTeX, Version 3.141592653\nLaTeX Warning: Reference `{}\n",
                "z".repeat(74)
            ),
        ];
        for log in cases {
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(parsed["parse_uncertain"], true, "{parsed}");
            assert_eq!(parsed["clean"], false, "{parsed}");
            assert!(string_list(&parsed["undefined_references"]).is_empty());
            assert!(string_list(&parsed["undefined_citations"]).is_empty());
        }
    }

    #[test]
    fn compile_log_parser_rejoins_synthetic_midline_file_prefix_wrapped_warning() {
        let wrapped = include_str!(
            "../../tests/fixtures/compile_logs/synthetic_midline_file_prefix_wrapped_79.log.txt"
        );
        let unwrapped = include_str!(
            "../../tests/fixtures/compile_logs/synthetic_midline_file_prefix_unwrapped.log.txt"
        );
        assert!(
            wrapped
                .lines()
                .any(|line| line.len() == 79 && line.ends_with("undefin")),
            "fixture must hard-wrap the mid-line warning before `undefined`"
        );
        assert!(unwrapped.contains("LaTeX Warning: Reference `foo'"));
        let parsed_unwrapped = parse_compile_logs(unwrapped, None, None);
        assert_eq!(
            string_list(&parsed_unwrapped["undefined_references"]),
            vec!["foo".to_string()]
        );
        let parsed = parse_compile_logs(wrapped, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec!["foo".to_string()],
            "mid-line file prefix wrap must recover foo: {parsed}"
        );
        assert_eq!(parsed["clean"], false, "{parsed}");
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");

        // Nested TeX file-stack tokens before the mid-line warning also count.
        let nested_logical = "(./main.tex (./sections/intro.tex LaTeX Warning: Reference `foo' on page 1 undefined on input line 4.";
        let nested = format!(
            "This is pdfTeX, Version 3.141592653\n{}\n",
            wrap_tex_line(79, nested_logical)
        );
        assert!(nested
            .lines()
            .any(|line| line.len() == 79 && !line.contains("undefined")));
        let parsed = parse_compile_logs(&nested, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec!["foo".to_string()],
            "{parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
    }

    #[test]
    fn compile_log_parser_rejoins_synthetic_midline_long_keys_wrapped() {
        let log = include_str!(
            "../../tests/fixtures/compile_logs/synthetic_midline_long_keys_wrapped_79.log.txt"
        );
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec![digits_key(80)],
            "{parsed}"
        );
        assert_eq!(
            string_list(&parsed["undefined_citations"]),
            vec![author_year_key(60)],
            "{parsed}"
        );
        assert_eq!(parsed["clean"], false, "{parsed}");
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");

        // A mid-line duplicate label wraps the same way as references/citations.
        let duplicate_key = author_year_key(80);
        let logical =
            format!("(./main.tex LaTeX Warning: Label `{duplicate_key}' multiply defined.");
        let log = format!(
            "This is pdfTeX, Version 3.141592653\n{}\n",
            wrap_tex_line(79, &logical)
        );
        let parsed = parse_compile_logs(&log, None, None);
        assert_eq!(
            string_list(&parsed["duplicate_labels"]),
            vec![duplicate_key],
            "{parsed}"
        );
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
    }

    #[test]
    fn compile_log_parser_synthetic_midline_adjacent_records_keep_next_warning() {
        let log = include_str!(
            "../../tests/fixtures/compile_logs/synthetic_midline_adjacent_records_79.log.txt"
        );
        let expected_key = digits_key(60);
        let parsed = parse_compile_logs(log, None, None);
        assert_eq!(
            string_list(&parsed["undefined_references"]),
            vec![expected_key],
            "truncated mid-line warning must not swallow the next wrapped warning: {parsed}"
        );
        for key in string_list(&parsed["undefined_references"]) {
            assert!(!key.contains("LaTeX Warning"), "{key}");
            assert!(!key.contains("xxxxxxxx"), "{key}");
        }
        assert_eq!(parsed["parse_uncertain"], true, "{parsed}");
        assert_eq!(parsed["clean"], false, "{parsed}");
    }

    #[test]
    fn compile_log_parser_synthetic_ordinary_text_not_misjudged() {
        let log = include_str!("../../tests/fixtures/compile_logs/synthetic_ordinary_text.log.txt");
        let parsed = parse_compile_logs(log, None, None);
        assert!(string_list(&parsed["undefined_references"]).is_empty());
        assert!(string_list(&parsed["undefined_citations"]).is_empty());
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
        assert_eq!(parsed["clean"], true, "{parsed}");

        // Prose after a file token is not a warning start, even if it quotes a
        // warning prefix followed by ordinary text.
        let prose = "This is pdfTeX, Version 3.141592653\n\
                     (./main.tex ordinary prose with LaTeX Warning: Reference `not-a-warning\n\
                     still ordinary text\n";
        let parsed = parse_compile_logs(prose, None, None);
        assert!(string_list(&parsed["undefined_references"]).is_empty());
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
        assert_eq!(parsed["clean"], true, "{parsed}");
    }

    #[test]
    fn compile_log_parser_rejoins_real_width_key_continuation_starting_package_delta() {
        for (width, log) in [
            (
                60usize,
                include_str!(
                    "../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_60.log.txt"
                ),
            ),
            (
                79usize,
                include_str!(
                    "../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_79.log.txt"
                ),
            ),
            (
                100usize,
                include_str!(
                    "../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_100.log.txt"
                ),
            ),
            (
                120usize,
                include_str!(
                    "../../tests/fixtures/compile_logs/pdflatex_label_package_delta_max_print_line_120.log.txt"
                ),
            ),
        ] {
            let key = format!("{}Package delta", "k".repeat(width - 26));
            assert!(
                log.lines()
                    .any(|line| line.len() == width
                        && line.starts_with("LaTeX Warning: Reference `")),
                "width {width}: fixture must wrap exactly after the repeated key prefix"
            );
            assert!(
                log.contains("Package delta' on page 1 undefined"),
                "width {width}: continuation line must start with Package delta"
            );
            let parsed = parse_compile_logs(log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec![key],
                "width {width}: {parsed}"
            );
            assert_eq!(parsed["parse_uncertain"], false, "width {width}: {parsed}");
            assert_eq!(parsed["clean"], false, "width {width}: {parsed}");
        }
    }

    #[test]
    fn compile_log_parser_adjacent_real_record_not_swallowed_by_package_delta_key() {
        for width in [60usize, 79, 100, 120] {
            let first = format!("LaTeX Warning: Reference `{}", "k".repeat(width - 26));
            assert_eq!(first.len(), width);
            let next_ref = "LaTeX Warning: Reference `real' on page 1 undefined on input line 6.";

            // A real warning record after the truncated line must stay separate.
            let package_warning =
                "Package natbib Warning: Citation `foo' on page 1 undefined on input line 5.";
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{first}\n{package_warning}\n{next_ref}\n"
            );
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec!["real".to_string()],
                "width {width}: {parsed}"
            );
            assert_eq!(
                string_list(&parsed["undefined_citations"]),
                vec!["foo".to_string()],
                "width {width}: {parsed}"
            );
            assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
            assert_eq!(parsed["clean"], false, "width {width}: {parsed}");

            // A different package record is not a key continuation either.
            let package_record = "Package delta Warning: unrelated package diagnostic";
            let log = format!(
                "This is pdfTeX, Version 3.141592653\n{first}\n{package_record}\n{next_ref}\n"
            );
            let parsed = parse_compile_logs(&log, None, None);
            assert_eq!(
                string_list(&parsed["undefined_references"]),
                vec!["real".to_string()],
                "width {width}: {parsed}"
            );
            assert_eq!(parsed["parse_uncertain"], true, "width {width}: {parsed}");
            assert_eq!(parsed["clean"], false, "width {width}: {parsed}");
            for key in string_list(&parsed["undefined_references"]) {
                assert!(!key.contains("Package"), "{key}");
                assert!(!key.contains("kkkk"), "{key}");
            }
        }
    }

    #[test]
    fn compile_log_parser_marks_eof_truncated_warning_headers_uncertain() {
        for (label, log) in [
            (
                "reference",
                include_str!(
                    "../../tests/fixtures/compile_logs/synthetic_eof_truncated_reference_header.log.txt"
                ),
            ),
            (
                "citation",
                include_str!(
                    "../../tests/fixtures/compile_logs/synthetic_eof_truncated_citation_header.log.txt"
                ),
            ),
            (
                "label",
                include_str!(
                    "../../tests/fixtures/compile_logs/synthetic_eof_truncated_label_header.log.txt"
                ),
            ),
            (
                "natbib citation",
                include_str!(
                    "../../tests/fixtures/compile_logs/synthetic_eof_truncated_natbib_citation_header.log.txt"
                ),
            ),
            (
                "midline reference",
                include_str!(
                    "../../tests/fixtures/compile_logs/synthetic_eof_truncated_midline_reference_header.log.txt"
                ),
            ),
        ] {
            assert!(!log.ends_with(' '), "{label}: fixture must end without a space");
            let parsed = parse_compile_logs(log, None, None);
            assert_eq!(parsed["parse_uncertain"], true, "{label}: {parsed}");
            assert_eq!(parsed["clean"], false, "{label}: {parsed}");
            assert!(string_list(&parsed["undefined_references"]).is_empty());
            assert!(string_list(&parsed["undefined_citations"]).is_empty());
            assert!(string_list(&parsed["duplicate_labels"]).is_empty());
        }

        // Ordinary prose that merely ends with the same words is not uncertain.
        let prose = "This is pdfTeX, Version 3.141592653\n\
                     ordinary prose ending with LaTeX Warning: Reference\n";
        let parsed = parse_compile_logs(prose, None, None);
        assert_eq!(parsed["parse_uncertain"], false, "{parsed}");
        assert_eq!(parsed["clean"], true, "{parsed}");
    }

    #[test]
    fn bib_years_corpus_blocks_volume_and_page_numbers_from_sourcing_prose_metrics() {
        let bib = "@inproceedings{li2024,\n  title={SnapKV},\n  author={Li, Yuhong},\n  volume={37},\n  pages={120--145},\n  year={2024}\n}\n";
        let years_only = extract_bib_years_corpus(bib);
        let sources = vec!["LongBench accuracy 82.1%".to_string(), years_only];
        // Year 2024 from citation is allowed, while bib volume 37 and pages 145 MUST NOT source prose metrics!
        assert!(
            unsourced_numbers("Following 2024 baselines, we reach 82.1\\%.", &sources).is_empty()
        );
        let leaked = unsourced_numbers("Our model gains 37 points across 145 tasks.", &sources);
        assert!(
            leaked.contains(&"37".to_string()) && leaked.contains(&"145".to_string()),
            "bib volume/pages must not source empirical prose numbers: {leaked:?}"
        );
    }
}
