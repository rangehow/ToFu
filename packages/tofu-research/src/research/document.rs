//! Pure gates for the native document (paper) pipeline: LaTeX syntax,
//! numeric provenance, citation keys, outline/dossier/evidence gates and
//! the lexicographic review-badness measure driving monotonic revision.
//! The resident executor owns model calls and file writes; every stage
//! boundary here is deterministic and unit-tested.

use serde_json::Value;
use std::collections::HashSet;

/// Required section ids in order for a research paper draft.
pub const REQUIRED_SECTIONS: [&str; 5] = [
    "abstract",
    "introduction",
    "method",
    "experiments",
    "conclusion",
];

/// Check drafted LaTeX prose for the mechanical classes that silently break
/// small-model output: bare `%`/`_` outside commands and math, unbalanced
/// braces, and mismatched `\begin`/`\end` environments. Returns error texts
/// suitable as micro-repair feedback (empty = pass).
pub fn latex_syntax_errors(text: &str) -> Vec<String> {
    let mut errors = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut brace_depth: i64 = 0;
    let mut env_stack: Vec<String> = Vec::new();
    let mut in_math = false;
    while i < bytes.len() {
        let b = bytes[i];
        match b {
            b'%' => {
                if (i == 0 || bytes[i - 1] != b'\\') && !in_math {
                    errors.push(
                        "bare % in prose (comments out the rest of the line) - escape as \\%"
                            .to_string(),
                    );
                }
                i += 1;
            }
            b'$' => {
                in_math = !in_math;
                i += 1;
            }
            b'\\' => {
                // Command name: collect letters / single symbol.
                let start = i + 1;
                let mut j = start;
                while j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'@') {
                    j += 1;
                }
                let name = &text[start..j];
                if name == "begin" || name == "end" {
                    // \begin{env} / \end{env}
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
                                env_stack.push(env.to_string());
                            } else if env_stack.pop().as_deref() != Some(env) {
                                errors.push(format!("\\end{{{env}}} without matching \\begin"));
                            }
                            i = e + 1;
                            continue;
                        }
                    }
                }
                if j == start {
                    // Escaped symbol (\%, \_, \\, ...): consume it.
                    i = (start + 1).min(bytes.len());
                } else {
                    i = j;
                }
            }
            b'{' => {
                brace_depth += 1;
                i += 1;
            }
            b'}' => {
                brace_depth -= 1;
                if brace_depth < 0 {
                    errors.push("unbalanced closing brace".to_string());
                    brace_depth = 0;
                }
                i += 1;
            }
            b'_' => {
                if !in_math && (i == 0 || bytes[i - 1] != b'\\') {
                    errors.push("bare _ in prose - escape as \\_ or use math mode".to_string());
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    if brace_depth != 0 {
        errors.push("unbalanced braces at end of section".to_string());
    }
    for env in &env_stack {
        errors.push(format!("unclosed environment {env}"));
    }
    if in_math {
        errors.push("unclosed math mode ($ without closing $)".to_string());
    }
    errors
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

/// Every number written in `text` must trace to `sources` (dossier facts,
/// result files, captions). Returns unsourced numerals.
pub fn unsourced_numbers(text: &str, sources: &[String]) -> Vec<String> {
    let corpus: Vec<String> = sources.iter().flat_map(|s| numbers_in(s)).collect();
    numbers_in(text)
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

/// Render a pure-vector pgfplots line chart from `(label, x, y)` series
/// rows. Returns a self-contained `tikzpicture` snippet (the document
/// preamble must load `pgfplots`); numbers are emitted from the parsed
/// f64 values so unescaped source text never reaches TeX.
pub fn tikz_chart(series: &[(String, f64, f64)], xlabel: &str, ylabel: &str) -> String {
    let mut out = String::new();
    out.push_str("\\begin{tikzpicture}\n\\begin{axis}[width=0.85\\linewidth, xlabel={");
    out.push_str(&xlabel.replace(['{', '}', '\\'], ""));
    out.push_str("}, ylabel={");
    out.push_str(&ylabel.replace(['{', '}', '\\'], ""));
    out.push_str("}, grid=major]\n\\addplot[mark=*] coordinates {");
    for (label, x, y) in series {
        let _ = label;
        out.push_str(&format!(" ({x},{y})"));
    }
    out.push_str(" };\n\\end{axis}\n\\end{tikzpicture}\n");
    out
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
        assert!(!latex_syntax_errors("accuracy of 61.5% overall").is_empty());
        assert!(latex_syntax_errors("accuracy of 61.5\\% overall").is_empty());
        assert!(!latex_syntax_errors(r"\begin{itemize} x").is_empty());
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
    fn tikz_chart_escapes_labels_and_emits_coordinates() {
        let rows = parse_xy_csv("baseline,1,0.5\nours,2,0.75\njunk,row,here\n");
        assert_eq!(rows.len(), 2);
        let chart = tikz_chart(&rows, "scale {x}", "acc%");
        assert!(
            chart.contains("\\addplot[mark=*] coordinates { (1,0.5) (2,0.75) };"),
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
