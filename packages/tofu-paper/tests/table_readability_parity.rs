use std::fs;

use tempfile::TempDir;
use tofu_paper::document_engine::booktabs_table_quality_audit_in_project;
use tofu_paper::project_overview::{
    analyze_paper_project, PaperManuscriptOverview, PaperOverviewInput,
};

const CLEAN_ICML_TEX: &str = r#"\documentclass[10pt,twocolumn]{article}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{icml2026}
\title{Deterministic Submission Readiness}
\author{Anonymous}
\begin{document}
\maketitle
\begin{abstract}
We present a deterministic submission readiness projection for research manuscripts with hyperparameter reporting.
\end{abstract}
\section{Introduction}
This paper evaluates readiness using reproducible batch size and random seed reporting.
Figure~\ref{fig:overview} summarizes the deterministic readiness pipeline.
\begin{figure}[t]
\begin{tikzpicture}
\node[font=\small] {Encoder};
\end{tikzpicture}
\caption{Deterministic readiness overview.}
\label{fig:overview}
\end{figure}
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}
"#;

const ICML_META: &str = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;

fn readiness_tex_with_table(table_block: &str, refs_sentence: &str) -> String {
    CLEAN_ICML_TEX
        .replace(
            "\\usepackage{booktabs}\n",
            "\\usepackage{booktabs}\n\\usepackage{adjustbox}\n",
        )
        .replace(
            "Figure~\\ref{fig:overview} summarizes the deterministic readiness pipeline.",
            &format!(
                "Figure~\\ref{{fig:overview}} summarizes the deterministic readiness pipeline. {refs_sentence}"
            ),
        )
        .replace(
            "\\label{tofu-pipeline-body-end}",
            &format!("{table_block}\n\\label{{tofu-pipeline-body-end}}"),
        )
}

fn write_readiness_fixture(tmp: &TempDir, main_tex: &str, meta: Option<&str>) {
    fs::write(tmp.path().join("main.tex"), main_tex).expect("write main.tex");
    fs::write(tmp.path().join("refs.bib"), "").expect("write refs.bib");
    if let Some(meta) = meta {
        fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir .tofu");
        fs::write(tmp.path().join(".tofu_paper_meta.json"), meta).expect("write meta");
    }
}

fn readiness_overview(tmp: &TempDir) -> PaperManuscriptOverview {
    let canon = fs::canonicalize(tmp.path()).expect("canonicalize fixture");
    let input = PaperOverviewInput {
        project_id: "readiness".to_owned(),
        project_path: canon,
        project_name: "readiness".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let overview = analyze_paper_project(&input);
    assert!(overview.is_paper_project, "fixture must be a paper project");
    overview.manuscripts.into_iter().next().expect("manuscript")
}

#[test]
fn overview_readiness_surfaces_table_readability_warnings_from_paper_audit_authority() {
    // Reproduces the Knowledge Table 1 shape from the lead: three methods share slash
    // cells (`0.0531 ± .022 / 0.1125 ± .018 / 0.1594 ± .004`), a repeated `1.0000`
    // column, and a small-error `0.0069 ± .0012` cell that must stay exempt.
    let main_table = r#"\begin{table*}[t]
\caption{Zero-defect multi-family evaluation on natural\_wiki.}
\label{tab:main}
\begin{adjustbox}{max width=\linewidth}
\begin{tabular}{lcccc}
\toprule
Dataset & Qwen3-0.6B & Qwen2.5-1.5B & Gemma-2B & Defect-free \\
\midrule
ships200/ULP-Scope-Res & 0.0531 $\pm$ .022 / 0.1125 $\pm$ .018 / 0.1594 $\pm$ .004 & 1.0000 & 1.0000 & 1.0000 \\
natural\_wiki & 0.0069 $\pm$ .0012 & 1.0000 & 0.9912 & 1.0000 \\
\bottomrule
\end{tabular}
\end{adjustbox}
\end{table*}"#;
    let tex = readiness_tex_with_table(
        main_table,
        "Table~\\ref{tab:main} reports the zero-defect evaluation.",
    );
    let authority = booktabs_table_quality_audit_in_project(
        &[("main.tex#inline_table_1".to_owned(), main_table.to_owned())],
        [tex.as_str()],
    );
    assert_eq!(authority["passed"], false, "{authority}");
    assert!(
        authority["errors"]
            .to_string()
            .contains("table_excessive_decimal_precision"),
        "{authority}"
    );

    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &tex, Some(ICML_META));
    let ms = readiness_overview(&tmp);
    let warnings: Vec<_> = ms
        .check_health
        .issues
        .iter()
        .filter(|issue| issue.code == "table_excessive_decimal_precision")
        .collect();
    assert_eq!(warnings.len(), 1, "{:#?}", ms.check_health.issues);
    let warning = warnings[0];
    assert_eq!(warning.severity, "warning");
    assert_eq!(warning.source_file, "main.tex");
    assert!(warning.line.is_some_and(|line| line > 0));
    assert!(
        warning.message.contains("4+ decimal places") && warning.message.contains("tiny values"),
        "{}",
        warning.message
    );
    assert_eq!(
        ms.check_health.warning_count, 1,
        "{:#?}",
        ms.check_health.issues
    );
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert!(ms.check_health.passed_checks);
    assert_eq!(
        ms.submission_readiness.verdict, "amber",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(
        ms.submission_readiness.blocking_gaps.is_empty(),
        "{:#?}",
        ms.submission_readiness.blocking_gaps
    );
    assert!(
        ms.submission_readiness
            .reasons
            .iter()
            .any(|reason| reason.contains("0 blocking error(s), 1 warning(s)")),
        "{:#?}",
        ms.submission_readiness.reasons
    );
    assert!(
        ms.submission_readiness
            .next_actions
            .iter()
            .any(|action| action.contains("Review 1 warning(s)")),
        "{:#?}",
        ms.submission_readiness.next_actions
    );
    assert_eq!(
        ms.submission_readiness
            .venue_policy
            .as_ref()
            .and_then(|gate| gate.passed),
        Some(true)
    );
}

#[test]
fn overview_surfaces_table_three_decimal_warning_without_blocking() {
    let table = r#"\begin{table}[t]
\caption{Three-decimal metrics without two-decimal ties.}
\label{tab:three}
\begin{tabular}{lccc}
\toprule
Method & R@1 & F1 & Acc \\
\midrule
Baseline A & .111 & .222 & .333 \\
Baseline B & .444 & .555 & .666 \\
\bottomrule
\end{tabular}
\end{table}"#;
    let tex = readiness_tex_with_table(table, "Table~\\ref{tab:three} reports metrics.");
    let authority = booktabs_table_quality_audit_in_project(
        &[("main.tex#inline_table_1".to_owned(), table.to_owned())],
        [tex.as_str()],
    );
    assert_eq!(authority["passed"], true, "{authority}");
    assert!(
        authority["warnings"]
            .to_string()
            .contains("table_excessive_decimal_precision"),
        "{authority}"
    );

    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &tex, Some(ICML_META));
    let ms = readiness_overview(&tmp);
    let warnings: Vec<_> = ms
        .check_health
        .issues
        .iter()
        .filter(|issue| issue.code == "table_excessive_decimal_precision")
        .collect();
    assert_eq!(warnings.len(), 1, "{:#?}", ms.check_health.issues);
    assert_eq!(warnings[0].severity, "warning");
    assert!(warnings[0].message.contains("3 decimal places"));
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert_eq!(ms.check_health.warning_count, 1);
    assert_eq!(
        ms.submission_readiness.verdict, "amber",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(ms.submission_readiness.blocking_gaps.is_empty());
}

#[test]
fn overview_table_warnings_preserve_tiny_errors_and_two_decimal_ties() {
    let table = r#"\begin{table}[t]
\caption{Justified precision for tiny errors and two-decimal ties.}
\label{tab:preserve}
\begin{tabular}{lccc}
\toprule
Method & Drift & Score & Rate \\
\midrule
A & 0.0019 & 0.9418 & 0.0069 $\pm$ .0012 \\
B & 0.0020 & 0.9442 & 0.0071 $\pm$ .0014 \\
C & 0.0070 & 0.9431 & 0.0065 $\pm$ .0011 \\
\bottomrule
\end{tabular}
\end{table}"#;
    let tex = readiness_tex_with_table(
        table,
        "Table~\\ref{tab:preserve} reports preserved precision.",
    );
    let authority = booktabs_table_quality_audit_in_project(
        &[("main.tex#inline_table_1".to_owned(), table.to_owned())],
        [tex.as_str()],
    );
    assert_eq!(authority["passed"], true, "{authority}");
    assert_eq!(authority["errors"], serde_json::json!([]), "{authority}");
    assert_eq!(authority["warnings"], serde_json::json!([]), "{authority}");

    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &tex, Some(ICML_META));
    let ms = readiness_overview(&tmp);
    assert!(
        ms.check_health.issues.is_empty(),
        "{:#?}",
        ms.check_health.issues
    );
    assert_eq!(ms.check_health.warning_count, 0);
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert_eq!(
        ms.submission_readiness.verdict, "green",
        "{:#?}",
        ms.submission_readiness
    );
}

#[test]
fn overview_surfaces_slash_cramming_warnings_from_paper_audit_authority() {
    let table = r#"\begin{table}[t]
\caption{Methods and metrics packed into shared slash cells.}
\label{tab:slash}
\begin{tabular}{lccc}
\toprule
Method & Hit/F1 & Mem/Lat & Throughput \\
\midrule
BM25 / Dense & 0.42/0.51 & 128/4.2 & 0.5/0.6 \\
Ours / Abl & 0.91/0.88 & 512/1.8 & 0.7/0.8 \\
\bottomrule
\end{tabular}
\end{table}"#;
    let tex = readiness_tex_with_table(table, "Table~\\ref{tab:slash} reports packed metrics.");
    let authority = booktabs_table_quality_audit_in_project(
        &[("main.tex#inline_table_1".to_owned(), table.to_owned())],
        [tex.as_str()],
    );
    for code in ["table_slash_cramming", "table_multi_method_rows"] {
        assert!(
            authority["errors"].to_string().contains(code),
            "missing {code} in {authority}"
        );
    }

    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &tex, Some(ICML_META));
    let ms = readiness_overview(&tmp);
    for code in ["table_slash_cramming", "table_multi_method_rows"] {
        assert!(
            ms.check_health
                .issues
                .iter()
                .any(|issue| issue.code == code && issue.severity == "warning"),
            "missing {code} warning in {:#?}",
            ms.check_health.issues
        );
    }
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert_eq!(
        ms.check_health.warning_count, 2,
        "{:#?}",
        ms.check_health.issues
    );
    assert_eq!(
        ms.submission_readiness.verdict, "amber",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(ms.submission_readiness.blocking_gaps.is_empty());
}

#[test]
fn overview_table_warnings_preserve_appendix_precision() {
    let appendix = r#"\appendix
\section{Appendix Tables}
Table~\ref{tab:app} lists full-precision appendix results.
\begin{table}[t]
\caption{Appendix high-precision results.}
\label{tab:app}
\begin{tabular}{lcc}
\toprule
Method & R@1 & F1 \\
\midrule
A & .3786 & .4119 \\
B & .5310 & .5714 \\
C & .8357 & .8119 \\
D & .1234 & .5678 \\
\bottomrule
\end{tabular}
\end{table}
"#;
    let tex = CLEAN_ICML_TEX.replace(
        "\\label{tofu-pipeline-body-end}",
        "\\label{tofu-pipeline-body-end}\n\\input{sections/appendix}",
    );
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &tex, Some(ICML_META));
    fs::create_dir_all(tmp.path().join("sections")).expect("mkdir sections");
    fs::write(tmp.path().join("sections/appendix.tex"), appendix).expect("write appendix");
    let ms = readiness_overview(&tmp);
    assert!(
        !ms.check_health
            .issues
            .iter()
            .any(|issue| issue.code.starts_with("table_")),
        "{:#?}",
        ms.check_health.issues
    );
    assert_eq!(
        ms.check_health.warning_count, 0,
        "{:#?}",
        ms.check_health.issues
    );
    assert_eq!(
        ms.submission_readiness.verdict, "green",
        "{:#?}",
        ms.submission_readiness
    );
}
