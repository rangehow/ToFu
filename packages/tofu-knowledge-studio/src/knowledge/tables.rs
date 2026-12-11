//! Format-neutral Markdown table normalization and header inference.
//!
//! Pure-Rust parity port of `packages/tofu-core-utils/src`.

use crate::knowledge::search::py_casefold;
use std::collections::{HashMap, HashSet};

fn has_textual_char(s: &str) -> bool {
    s.chars()
        .any(|c| c.is_ascii_alphabetic() || matches!(c, '\u{3400}'..='\u{9FFF}'))
}

/// Normalize one cell string to a single-line, Markdown-pipe-escaped value.
pub fn cell_text_str(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut prev_ws = false;
    for ch in value.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() && !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            prev_ws = false;
            if ch == '|' {
                out.push_str("\\|");
            } else {
                out.push(ch);
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn trim_rows(rows: &[Vec<String>]) -> Vec<Vec<String>> {
    let mut cleaned = Vec::new();
    for row in rows {
        let mut values: Vec<String> = row.iter().map(|v| cell_text_str(v)).collect();
        while values.last().is_some_and(String::is_empty) {
            values.pop();
        }
        if values.iter().any(|v| !v.is_empty()) {
            cleaned.push(values);
        }
    }
    cleaned
}

/// Infer the most likely header row index among the first 50 non-empty rows.
pub fn infer_header_row_cleaned(cleaned: &[Vec<String>]) -> usize {
    if cleaned.is_empty() {
        return 0;
    }
    let width = cleaned.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let mut best_index = 0usize;
    let mut best_score = f64::NEG_INFINITY;

    let scan_limit = cleaned.len().min(50);
    for (index, row) in cleaned.iter().take(scan_limit).enumerate() {
        let values: Vec<&str> = row
            .iter()
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .collect();
        let populated = values.len();
        if populated == 0 {
            continue;
        }
        let density = populated as f64 / width as f64;
        let textual = values.iter().filter(|v| has_textual_char(v)).count();
        let text_ratio = textual as f64 / populated as f64;
        let unique_set: HashSet<String> = values.iter().map(|v| py_casefold(v)).collect();
        let unique_ratio = unique_set.len() as f64 / populated as f64;
        let short_ratio =
            values.iter().filter(|v| v.chars().count() <= 48).count() as f64 / populated as f64;

        let next_density = if index + 1 < cleaned.len() {
            cleaned[index + 1].iter().filter(|v| !v.is_empty()).count() as f64 / width as f64
        } else {
            0.0
        };
        let following_row_support =
            if index + 1 < cleaned.len() && next_density >= (0.5_f64).max(density * 0.75) {
                0.4
            } else {
                0.0
            };

        let mut score = density * 2.2
            + text_ratio * 2.0
            + unique_ratio * 0.7
            + short_ratio * 0.5
            + density.min(next_density) * 1.4
            + following_row_support
            - (index as f64) * 0.06;
        if populated == 1 && width > 1 {
            score -= 3.5;
        }
        let total_chars: usize = values.iter().map(|v| v.chars().count()).sum();
        if total_chars > 180 {
            score -= 1.0;
        }
        if score > best_score {
            best_index = index;
            best_score = score;
        }
    }
    best_index
}

fn unique_headers(values: &[String], width: usize) -> Vec<String> {
    let mut out = Vec::with_capacity(width);
    let mut counts: HashMap<String, usize> = HashMap::new();
    for index in 0..width {
        let base = values
            .get(index)
            .filter(|v| !v.is_empty())
            .cloned()
            .unwrap_or_else(|| format!("Column {}", index + 1));
        let key = py_casefold(&base);
        let count = counts.entry(key).or_insert(0);
        *count += 1;
        if *count == 1 {
            out.push(base);
        } else {
            out.push(format!("{base} ({count})"));
        }
    }
    out
}

/// Render ragged rows with an inferred, repeatable Markdown header.
pub fn render_markdown_table(rows: &[Vec<String>], context_label: &str) -> String {
    let mut cleaned = trim_rows(rows);
    if cleaned.is_empty() {
        return String::new();
    }
    let width = cleaned.iter().map(Vec::len).max().unwrap_or(0);
    let mut values_cost: usize = 0;
    let mut sparse_cost: usize = 0;
    for (row_index, row) in cleaned.iter().enumerate() {
        let row_num_len = (row_index + 1).to_string().len();
        for (col_index, value) in row.iter().enumerate() {
            if !value.is_empty() {
                let vlen = value.chars().count();
                values_cost += vlen;
                sparse_cost += vlen + row_num_len + (col_index + 1).to_string().len() + 12;
            }
        }
    }
    let dense_cost = values_cost + 3 * width * cleaned.len();
    if sparse_cost < dense_cost {
        let mut parts = vec![
            "| Table row | Column | Value |".to_owned(),
            "| --- | --- | --- |".to_owned(),
        ];
        for (row_index, row) in cleaned.iter().enumerate() {
            for (col_index, value) in row.iter().enumerate() {
                if !value.is_empty() {
                    parts.push(format!(
                        "| {} | {} | {} |",
                        row_index + 1,
                        col_index + 1,
                        value
                    ));
                }
            }
        }
        return parts.join("\n");
    }

    for row in &mut cleaned {
        row.resize(width, String::new());
    }
    let header_index = infer_header_row_cleaned(&cleaned);
    let headers = unique_headers(&cleaned[header_index], width);
    let mut parts = Vec::with_capacity(cleaned.len() + 2);
    for row in &cleaned[..header_index] {
        let values: Vec<&str> = row
            .iter()
            .filter(|v| !v.is_empty())
            .map(String::as_str)
            .collect();
        if !values.is_empty() {
            parts.push(format!("{context_label}: {}", values.join(" · ")));
        }
    }
    parts.push(format!("| {} |", headers.join(" | ")));
    let seps = vec!["---"; width];
    parts.push(format!("| {} |", seps.join(" | ")));
    for row in &cleaned[header_index + 1..] {
        parts.push(format!("| {} |", row[..width].join(" | ")));
    }
    parts.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preamble_and_duplicate_headers() {
        let mut rows: Vec<Vec<String>> = (0..12)
            .map(|i| vec![format!("Report context line {i}")])
            .collect();
        rows.push(vec!["Employee".into(), "".into(), "Employee".into()]);
        rows.push(vec!["Alice".into(), "Zoom".into(), "Workplace IT".into()]);
        let rendered = render_markdown_table(&rows, "Table context");
        assert!(rendered.contains("Table context: Report context line 11"));
        assert!(rendered.contains("| Employee | Column 2 | Employee (2) |"));
        assert!(rendered.contains("| Alice | Zoom | Workplace IT |"));
    }
}
