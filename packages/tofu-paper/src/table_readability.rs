//! Advisory table-readability projection for source-level checks.
//!
//! Reuses `document_engine::booktabs_table_quality_audit_in_project` — the same
//! authority `paper_audit` blocks on — and projects its findings as `warning`
//! rows for `paper_check`, `project_overview`, submission readiness, and the
//! build audit. The skinny-table layout rows are skipped here because
//! `tex_diagnostics::layout_quality_rows` already emits them for source checks.

use std::collections::{HashMap, HashSet};

use serde_json::{json, Value};

use crate::tex_diagnostics::{
    find_float_blocks, is_standalone_tex_source, label_re, layout_token_re, line_at,
    path_looks_appendix, strip_tex_comments, MAX_ROWS_PER_RULE,
};

/// Authoritative table readability findings (booktabs rules, numeric precision,
/// slash cramming, unit repetition, label/caption hygiene) exposed as advisory
/// `warning` rows for source checks (`paper_check`, `project_overview`, readiness).
///
/// Mirrors `paper_audit`'s manuscript scope: inline `table`/`table*` floats in
/// non-appendix sources plus standalone files in the entry closure's `tables/`
/// directory. Appendix content is excluded so appendix precision keeps the same
/// behavior as `paper_audit`.
pub(crate) fn table_readability_rows(tex_files: &[(String, String)]) -> Vec<Value> {
    if tex_files.is_empty() {
        return Vec::new();
    }
    let mut tables: Vec<(String, String)> = Vec::new();
    let mut meta: HashMap<String, (String, i64)> = HashMap::new();
    let mut direct_tables: Vec<(String, String, String, i64)> = Vec::new();
    let mut inline_candidates: Vec<(String, String, String, i64)> = Vec::new();

    for (path, raw) in tex_files {
        let stripped = strip_tex_comments(raw);
        if is_standalone_tex_source(&stripped) || path_looks_appendix(path) {
            continue;
        }
        let main = main_body_prefix(&stripped);
        if let Some(file_name) = direct_tables_file_name(path) {
            if !main.contains("\\begin{tabular") {
                continue;
            }
            let line = main
                .find("\\begin{tabular")
                .map(|pos| line_at(&stripped, pos))
                .unwrap_or(1);
            direct_tables.push((file_name.to_owned(), main.to_owned(), path.clone(), line));
            continue;
        }
        let mut table_idx = 0usize;
        for block in find_float_blocks(main) {
            if !matches!(block.env, "table" | "table*") {
                continue;
            }
            table_idx += 1;
            inline_candidates.push((
                format!("{path}#inline_table_{table_idx}"),
                main[block.full_start..block.full_end].to_owned(),
                path.clone(),
                line_at(&stripped, block.full_start),
            ));
        }
    }

    let mut seen_direct_labels: HashSet<String> = HashSet::new();
    for (name, tex, path, line) in direct_tables {
        for cap in label_re().captures_iter(&tex) {
            seen_direct_labels.insert(cap[1].trim().to_owned());
        }
        meta.insert(name.clone(), (path, line));
        tables.push((name, tex));
    }
    for (name, tex, path, line) in inline_candidates {
        let block_labels: Vec<String> = label_re()
            .captures_iter(&tex)
            .map(|cap| cap[1].trim().to_owned())
            .collect();
        if !block_labels.is_empty()
            && block_labels
                .iter()
                .all(|label| seen_direct_labels.contains(label))
        {
            continue;
        }
        meta.insert(name.clone(), (path, line));
        tables.push((name, tex));
    }
    if tables.is_empty() {
        return Vec::new();
    }

    let audit = crate::document_engine::booktabs_table_quality_audit_in_project(
        &tables,
        tex_files.iter().map(|(_, raw)| raw.as_str()),
    );
    let mut per_code: HashMap<&str, usize> = HashMap::new();
    let mut rows = Vec::new();
    for key in ["errors", "warnings"] {
        let Some(items) = audit.get(key).and_then(Value::as_array) else {
            continue;
        };
        for message in items.iter().filter_map(Value::as_str) {
            if message.contains("[skinny_table_layout]")
                || message.contains("[consecutive_skinny_tables]")
            {
                continue;
            }
            let code = table_finding_code(message);
            let count = per_code.entry(code).or_insert(0);
            if *count >= MAX_ROWS_PER_RULE {
                continue;
            }
            *count += 1;
            let (file, line) = table_finding_location(message, &meta);
            rows.push(check_row("warning", code, message, &file, line));
        }
    }
    rows
}

fn main_body_prefix(stripped: &str) -> &str {
    let Some(tok_re) = layout_token_re() else {
        return stripped;
    };
    let mut cursor = 0usize;
    while cursor < stripped.len() {
        let Some(caps) = tok_re.captures(&stripped[cursor..]) else {
            break;
        };
        let matched = caps.get_match();
        let abs_start = cursor + matched.start();
        let abs_end = cursor + matched.end();
        let token = matched.as_str();
        if token.starts_with("\\appendix")
            || token.contains("{appendix}")
            || token.contains("tofu-pipeline-body-end")
        {
            return &stripped[..abs_start];
        }
        cursor = abs_end;
    }
    stripped
}

fn direct_tables_file_name(path: &str) -> Option<&str> {
    let (dir, file) = path.rsplit_once('/')?;
    (dir == "tables" || dir.ends_with("/tables")).then_some(file)
}

fn table_finding_code(message: &str) -> &str {
    if let Some(start) = message.find("[table_") {
        let tag_start = start + 1;
        if let Some(rel_end) = message[tag_start..].find(']') {
            let tag = &message[tag_start..tag_start + rel_end];
            if tag
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
            {
                return tag;
            }
        }
    }
    if message.contains("contains vertical rules") {
        "table_vertical_rules"
    } else if message.contains("missing booktabs rules") {
        "table_missing_booktabs_rules"
    } else if message.contains("lacks shrink-only adjustbox") {
        "table_missing_adjustbox"
    } else if message.contains("uses \\resizebox") {
        "table_resizebox_scaling"
    } else if message.contains("missing \\label") {
        "table_missing_label"
    } else if message.contains("caption should end with terminal punctuation") {
        "table_caption_punctuation"
    } else {
        "table_quality_audit"
    }
}

fn table_finding_location(
    message: &str,
    meta: &HashMap<String, (String, i64)>,
) -> (String, Option<i64>) {
    let Some(rest) = message.strip_prefix("table \"") else {
        return (String::new(), None);
    };
    let Some((name, _)) = rest.split_once("\":") else {
        return (String::new(), None);
    };
    if let Some((file, line)) = meta.get(name) {
        return (file.clone(), Some(*line));
    }
    (name.split('#').next().unwrap_or(name).to_owned(), None)
}

fn check_row(severity: &str, code: &str, message: &str, file: &str, line: Option<i64>) -> Value {
    json!({
        "severity": severity,
        "code": code,
        "message": message.chars().take(2000).collect::<String>(),
        "file": file.chars().take(512).collect::<String>(),
        "line": line,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_readability_rows_reuse_authoritative_findings_for_inline_and_tables_dir_sources() {
        let main = r#"\documentclass{article}
\begin{document}
\begin{table}
\caption{Inline table needs polishing}
\label{tab:inline}
\begin{tabular}{|l|c|}
\hline
A & 0.3786 \\
B & 0.5310 \\
\hline
\end{tabular}
\end{table}
\end{document}"#;
        let generated = r#"\begin{tabular}{lccc}
\toprule
Method & R@1 & F1 & Acc \\
\midrule
Baseline A & .111 & .222 & .333 \\
Baseline B & .444 & .555 & .666 \\
\bottomrule
\end{tabular}"#;
        let rows = table_readability_rows(&[
            ("main.tex".into(), main.into()),
            ("tables/tab_gen.tex".into(), generated.into()),
        ]);
        assert!(
            rows.iter().all(|row| row["severity"] == "warning"),
            "advisory table rows must never block: {rows:?}"
        );
        let inline: Vec<&Value> = rows
            .iter()
            .filter(|row| row["file"] == "main.tex")
            .collect();
        for code in [
            "table_vertical_rules",
            "table_missing_booktabs_rules",
            "table_caption_punctuation",
        ] {
            assert!(
                inline.iter().any(|row| row["code"] == code),
                "missing {code} row in {inline:?}"
            );
        }
        let generated_warning = rows
            .iter()
            .find(|row| row["code"] == "table_excessive_decimal_precision")
            .expect("standalone tables/ table keeps the authoritative precision warning");
        assert_eq!(generated_warning["file"], "tables/tab_gen.tex");
        assert_eq!(generated_warning["severity"], "warning");
        assert!(generated_warning["message"]
            .as_str()
            .unwrap_or("")
            .contains("tab_gen.tex"));

        let check = crate::tex_diagnostics::run_pure_source_checks(
            &[("main.tex".into(), main.into())],
            &[],
        );
        let check_rows = check["rows"].as_array().expect("rows");
        assert!(check_rows
            .iter()
            .any(|row| row["code"] == "table_vertical_rules" && row["severity"] == "warning"));
    }

    #[test]
    fn table_readability_rows_skip_appendix_sources_and_do_not_duplicate_layout_rows() {
        let skinny_table = r#"\documentclass[10pt,twocolumn]{article}
\begin{document}
\begin{table*}[t]
\caption{Skinny unexpanded full-width table.}
\label{tab:skinny}
\begin{tabular}{lcc}
\toprule
Method & A & B \\
\midrule
Ours & .11 & .22 \\
\bottomrule
\end{tabular}
\end{table*}
\end{document}"#;
        let appendix = r#"\appendix
\section{Appendix}
\begin{table}
\caption{Appendix high precision.}
\label{tab:appendix}
\begin{tabular}{lcc}
\toprule
Method & A & B \\
\midrule
X & .3786 & .4119 \\
Y & .5310 & .5714 \\
Z & .8357 & .8119 \\
W & .1234 & .5678 \\
\bottomrule
\end{tabular}
\end{table}"#;
        let rows = table_readability_rows(&[
            ("main.tex".into(), skinny_table.into()),
            ("sections/appendix.tex".into(), appendix.into()),
        ]);
        assert!(
            !rows
                .iter()
                .any(|row| row["file"] == "sections/appendix.tex"),
            "appendix precision must stay unreported: {rows:?}"
        );
        assert!(
            !rows.iter().any(|row| row["code"] == "skinny_table_layout"
                || row["code"] == "consecutive_skinny_tables"),
            "layout_quality_rows owns skinny-table diagnostics: {rows:?}"
        );
    }

    #[test]
    fn table_finding_codes_cover_authoritative_message_shapes() {
        assert_eq!(
            table_finding_code(
                "table \"a\": [table_excessive_decimal_precision] 6 cells print 4+ decimal places"
            ),
            "table_excessive_decimal_precision"
        );
        assert_eq!(
            table_finding_code(
                "table \"a\": tabular spec \"|l|\" contains vertical rules (|); ACL/CCF-A"
            ),
            "table_vertical_rules"
        );
        assert_eq!(
            table_finding_code("table \"a\": missing booktabs rules (\\toprule/\\bottomrule)"),
            "table_missing_booktabs_rules"
        );
        assert_eq!(
            table_finding_code(
                "table \"a\": 5-column tabular lacks shrink-only adjustbox{max width=\\linewidth}"
            ),
            "table_missing_adjustbox"
        );
        assert_eq!(
            table_finding_code(
                "table \"a\": uses \\resizebox{\\linewidth}{!} which scales up narrow tables"
            ),
            "table_resizebox_scaling"
        );
        assert_eq!(
            table_finding_code("table \"a\": missing \\label{tab:...}"),
            "table_missing_label"
        );
        assert_eq!(
            table_finding_code("table \"a\": caption should end with terminal punctuation"),
            "table_caption_punctuation"
        );
    }
}
