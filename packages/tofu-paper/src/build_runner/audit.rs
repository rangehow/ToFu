//! Advisory citation and reference checks for one frozen build snapshot.
//!
//! The engine log remains authoritative. A scan failure never changes the
//! build verdict, and keys the engine log already reported are not repeated.

use super::sources::read_source;
use super::{Fault, Outcome};
use crate::bib_citations::{audit_citations_with_bibliography, AuditBibliography, AUDIT_MAX_ROWS};
use serde_json::Value;
use std::path::Path;

const AUDIT_BUDGET_BYTES: u64 = 8 * 1024 * 1024;

fn is_tex(path: &str) -> bool {
    let lower = path.to_lowercase();
    lower.ends_with(".tex") || lower.ends_with(".ltx")
}

pub(crate) fn audit_citations(
    snapshot_root: &Path,
    files: &[String],
    existing: &[Value],
) -> Outcome<Vec<Value>> {
    let tex_paths: Vec<&String> = files.iter().filter(|p| is_tex(p)).collect();
    let bib_paths: Vec<&String> = files
        .iter()
        .filter(|p| p.to_lowercase().ends_with(".bib"))
        .collect();
    if tex_paths.is_empty() && bib_paths.is_empty() {
        return Ok(Vec::new());
    }
    let mut budget = 0u64;
    let mut read = |path: &str| -> Outcome<String> {
        if budget > AUDIT_BUDGET_BYTES {
            return Err(Fault::build(
                "audit_limit",
                "Citation audit byte budget reached",
            ));
        }
        let data = read_source(
            snapshot_root,
            &snapshot_root.join(path),
            Some(AUDIT_BUDGET_BYTES - budget + 1),
            None,
        )?;
        budget += data.len() as u64;
        Ok(String::from_utf8_lossy(&data).into_owned())
    };
    let mut tex_pairs = Vec::with_capacity(tex_paths.len());
    for path in tex_paths {
        tex_pairs.push((path.clone(), read(path)?));
    }
    let mut bibliography = AuditBibliography::default();
    for path in bib_paths {
        bibliography.add_file(path, &read(path)?);
    }
    let mut rows = audit_citations_with_bibliography(&tex_pairs, &bibliography, existing);
    // Append advisory layout warnings (downgrading `error` to `warning` so an
    // advisory source audit never fails compilation of an in-progress draft).
    for mut finding in crate::tex_diagnostics::layout_quality_rows(&tex_pairs) {
        if let Some(obj) = finding.as_object_mut() {
            obj.insert("severity".into(), Value::String("warning".into()));
        }
        rows.push(finding);
    }
    // Table readability findings come from the same `booktabs_table_quality_audit`
    // authority `paper_audit` blocks on; keep them advisory here so an in-progress
    // build never fails on formatting.
    for mut finding in crate::table_readability::table_readability_rows(&tex_pairs) {
        if let Some(obj) = finding.as_object_mut() {
            obj.insert("severity".into(), Value::String("warning".into()));
        }
        rows.push(finding);
    }
    rows.truncate(AUDIT_MAX_ROWS);
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bib_entries_and_duplicates() {
        let dir = tempfile::tempdir().unwrap();
        let bib = "@article{a,\n title={x}}\n@misc{b,}\n@string{s = 1}\n@book{a,}\n";
        std::fs::write(dir.path().join("refs.bib"), bib).unwrap();
        std::fs::write(dir.path().join("extra.bib"), "@book{b,}").unwrap();
        let rows =
            audit_citations(dir.path(), &["refs.bib".into(), "extra.bib".into()], &[]).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0]["code"], "duplicate_bib_key");
        assert_eq!(
            rows[0]["message"],
            "BibTeX key 'a' is defined more than once"
        );
        assert_eq!(rows[0]["line"], 1);
        assert_eq!(rows[1]["code"], "duplicate_bib_key");
        assert_eq!(
            rows[1]["message"],
            "BibTeX key 'b' is defined more than once (also in extra.bib:1)"
        );
        assert_eq!(rows[1]["line"], 3);
        assert_eq!(rows[2]["message"], "2 of 2 .bib entries are never cited");
    }

    #[test]
    fn audit_citations_appends_advisory_layout_warnings_without_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let tex = "\\documentclass{article}\\begin{document}\\section{Intro}Hi\\appendix\\begin{figure}\\includegraphics{a}\\end{figure}\\end{document}";
        std::fs::write(dir.path().join("main.tex"), tex).expect("write");
        let rows = audit_citations(dir.path(), &["main.tex".to_string()], &[]).expect("audit");
        assert!(
            rows.iter()
                .any(|r| r["code"] == "main_body_zero_figures" && r["severity"] == "warning"),
            "expected advisory warning, got {rows:?}"
        );
        assert!(
            rows.iter().all(|r| r["severity"] != "error"),
            "advisory build audit must never emit error rows: {rows:?}"
        );
    }
}
