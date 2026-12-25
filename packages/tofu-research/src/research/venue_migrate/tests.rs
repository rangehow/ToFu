use super::*;

const SAMPLE_ICLR_MANUSCRIPT: &str = r#"\documentclass{article}
\usepackage{iclr2027_conference,times}
\input{math_commands.tex}
\usepackage{microtype}
\usepackage{hyperref}
\usepackage{booktabs}
\usepackage{bm}
\DeclareMathOperator{\SpecFold}{SpecFold}
\newcommand{\myMethod}{\textsc{SpecFold}}
\title{Spectral Folding for Long-Context KV Compression}
\author{Alice Researcher \and Bob Scientist}
\begin{document}
\maketitle
\begin{abstract}
We present \myMethod{}, reducing KV cache memory by 4x on LongBench.
\end{abstract}
\section{Introduction}
We evaluate \myMethod{} on LongBench \citep{li2024} with 3 random seeds on A100 GPUs.
\begin{figure}[t]
\centering
\includegraphics[width=0.95\textwidth]{figures/fig_overview.pdf}
\caption{Overview of \myMethod{}.}
\label{fig:overview}
\end{figure}
\section{Method}
We define $\SpecFold(\bm{K}, \bm{V})$ via rank-$r$ projection.
\section{Experiments}
\begin{table}[t]
\centering
\begin{tabular}{lccccc}
\toprule
Method & M1 & M2 & M3 & M4 & Avg \\
\midrule
Ours & 80.1 & 81.2 & 82.3 & 83.4 & 81.8 \\
\bottomrule
\end{tabular}
\caption{Main benchmark results.}
\label{tab:main}
\end{table}
\section{Limitations}
Our analysis assumes approximate low-rank key energy.
\section{Conclusion}
\myMethod{} preserves retrieval accuracy under tight memory budgets.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{AI use statement}
An LLM assisted only with grammar checks; all proofs and experiments are human-verified.
\bibliographystyle{iclr2027_conference}
\bibliography{custom_refs}
\appendix
\section{Additional Proofs}
Full derivation of Theorem 1.
\end{document}
"#;

#[test]
fn iclr_to_acl_preserves_macros_reorders_limitations_adapts_floats_and_passes_conformance() {
    let cat = venue::shipped_catalogue();
    let acl_kit = json!({
        "stage": "submission",
        "files": {"acl.sty": "hash", "acl_natbib.bst": "hash"},
        "main_style_file": "acl.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(acl_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(
        SAMPLE_ICLR_MANUSCRIPT,
        &[],
        None,
        "ACL 2027",
        None,
        &opts,
        &cat,
    )
    .expect("ICLR -> ACL migration succeeds");

    assert_eq!(out.source_family, "iclr");
    assert!(!out.source_two_column);
    assert_eq!(out.target_profile.family, "acl");
    assert!(out.target_profile.geometry.two_column);
    assert!(out.official_kit_used);

    let tex = &out.new_main_tex;
    // Official ACL preamble & anonymous review mode
    assert!(tex.contains("\\documentclass[11pt]{article}"), "{tex}");
    assert!(tex.contains("\\usepackage[review]{acl}"), "{tex}");
    assert!(!tex.contains("iclr2027_conference"), "{tex}");
    // Preserved author macros & custom bib filename
    assert!(
        tex.contains("\\DeclareMathOperator{\\SpecFold}{SpecFold}"),
        "{tex}"
    );
    assert!(
        tex.contains("\\newcommand{\\myMethod}{\\textsc{SpecFold}}"),
        "{tex}"
    );
    assert!(tex.contains("\\usepackage{bm}"), "{tex}");
    assert!(tex.contains("\\bibliography{custom_refs}"), "{tex}");
    // Preserved math_commands.tex safely via \IfFileExists
    assert!(tex.contains("\\IfFileExists{math_commands.tex}"), "{tex}");
    // Wide 1-col figure & 6-col table promoted to two-column starred floats
    assert!(tex.contains("\\begin{figure*}[t]"), "{tex}");
    assert!(tex.contains("\\begin{table*}[t]"), "{tex}");
    // Limitations moved AFTER Conclusion & AFTER body-end marker, unnumbered!
    let concl_pos = tex.find("\\section{Conclusion}").unwrap();
    let body_end_pos = tex.find(BODY_END_LABEL).unwrap();
    let lim_pos = tex.find("\\section*{Limitations}").unwrap();
    let bib_pos = tex.find("\\bibliography{custom_refs}").unwrap();
    let app_pos = tex.find("\\appendix").unwrap();
    assert!(concl_pos < body_end_pos, "body-end must follow Conclusion");
    assert!(
        body_end_pos < lim_pos,
        "ACL exempt Limitations must follow body-end"
    );
    assert!(lim_pos < bib_pos, "Limitations must precede bibliography");
    assert!(bib_pos < app_pos, "Appendix must remain after bibliography");
    // Prior ICLR AI use statement archived cleanly (not required by ACL)
    assert!(!tex.contains("AI use statement"), "{tex}");
    assert!(out
        .archived_sections
        .iter()
        .any(|(name, _)| name.contains("ai_statement")));

    // Migrated ACL manuscript passes hard venue conformance gate!
    let conf = venue::audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        tex,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(
        conf["passed"], true,
        "migrated ACL tex must pass conformance: {conf}"
    );
}

#[test]
fn iclr_to_icml_maps_ai_disclosure_and_scaffolds_impact_statement() {
    let cat = venue::shipped_catalogue();
    let icml_kit = json!({
        "stage": "submission",
        "files": {"icml2027.sty": "hash", "icml2027.bst": "hash"},
        "main_style_file": "icml2027.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(icml_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(
        SAMPLE_ICLR_MANUSCRIPT,
        &[],
        None,
        "ICML 2027",
        None,
        &opts,
        &cat,
    )
    .expect("ICLR -> ICML migration succeeds");

    let tex = &out.new_main_tex;
    assert!(tex.contains("\\usepackage{icml2027}"), "{tex}");
    assert!(tex.contains("\\icmltitle{Spectral Folding"), "{tex}");
    assert!(tex.contains("\\section*{AI Disclosure Statement}"), "{tex}");
    assert!(
        tex.contains("grammar checks"),
        "must keep author AI prose: {tex}"
    );
    assert!(tex.contains("\\section*{Impact Statement}"), "{tex}");
    // Limitations MUST stay BEFORE body-end in ICML (not exempt!)
    let lim_pos = tex.find("\\section{Limitations}").unwrap();
    let body_end_pos = tex.find(BODY_END_LABEL).unwrap();
    let impact_pos = tex.find("\\section*{Impact Statement}").unwrap();
    assert!(
        lim_pos < body_end_pos,
        "ICML Limitations counts toward 8p body"
    );
    assert!(body_end_pos < impact_pos, "ICML Impact Statement is exempt");

    let conf = venue::audit_venue_conformance(
        "ICML 2027",
        "submission",
        Some("regular"),
        tex,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(
        conf["passed"], true,
        "migrated ICML tex must pass conformance: {conf}"
    );
}

#[test]
fn acl_to_neurips_demotes_starred_floats_moves_limitations_into_body_and_scaffolds_checklist() {
    let cat = venue::shipped_catalogue();
    let acl_src = r#"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\title{Efficient Folding}
\author{Anonymous ACL submission}
\begin{document}
\maketitle
\begin{abstract}Short abstract.\end{abstract}
\section{Introduction}
Intro with hyperparameter learning rate 1e-4 and 3 random seeds on A100 GPUs \citep{a2024}.
\begin{figure*}[t]
\centering
\includegraphics[width=\columnwidth]{figures/fig1.pdf}
\caption{Plot.}
\label{fig:1}
\end{figure*}
\section{Conclusion}
Done.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{Limitations}
Assumes bounded rank.
\bibliography{refs}
\end{document}
"#;
    let neurips_kit = json!({
        "stage": "submission",
        "track_option": "main",
        "files": {"neurips_2026.sty": "hash"},
        "main_style_file": "neurips_2026.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(neurips_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(acl_src, &[], None, "NeurIPS 2026", None, &opts, &cat)
        .expect("ACL -> NeurIPS succeeds");

    let tex = &out.new_main_tex;
    assert!(tex.contains("\\usepackage[main]{neurips_2026}"), "{tex}");
    assert!(
        !tex.contains("\\begin{figure*}"),
        "2-col -> 1-col must demote figure*: {tex}"
    );
    assert!(
        tex.contains("width=0.78\\textwidth"),
        "should rescale full columnwidth graphic: {tex}"
    );
    let lim_pos = tex.find("\\section{Limitations}").unwrap();
    let body_end_pos = tex.find(BODY_END_LABEL).unwrap();
    assert!(
        lim_pos < body_end_pos,
        "NeurIPS Limitations must sit inside counted 9p body"
    );
    assert!(tex.contains("\\section*{NeurIPS Paper Checklist}"), "{tex}");
    assert!(out
        .manual_followups
        .iter()
        .any(|m| m.contains("NeurIPS Paper Checklist")));
}

#[test]
fn iclr_to_aaai_strips_forbidden_packages_splits_appendix_and_passes_conformance() {
    let cat = venue::shipped_catalogue();
    let src_with_forbidden = SAMPLE_ICLR_MANUSCRIPT.replace(
        "\\usepackage{bm}",
        "\\usepackage{bm}\n\\usepackage{wrapfig}\n\\usepackage{balance}\n\\usepackage{ulem}",
    );
    let aaai_kit = json!({
        "stage": "submission",
        "files": {"aaai2027.sty": "hash", "aaai2027.bst": "hash"},
        "main_style_file": "aaai2027.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(aaai_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(
        &src_with_forbidden,
        &[],
        None,
        "AAAI 2027",
        None,
        &opts,
        &cat,
    )
    .expect("ICLR -> AAAI succeeds");

    let tex = &out.new_main_tex;
    assert!(tex.contains("\\usepackage[submission]{aaai2027}"), "{tex}");
    assert!(!tex.contains("{hyperref}"), "AAAI forbids hyperref: {tex}");
    assert!(!tex.contains("{wrapfig}"), "AAAI forbids wrapfig: {tex}");
    assert!(!tex.contains("{balance}"), "AAAI forbids balance: {tex}");
    assert!(!tex.contains("{ulem}"), "AAAI forbids ulem: {tex}");
    assert!(
        !tex.contains("\\appendix"),
        "AAAI forbids inline appendix: {tex}"
    );
    assert!(
        out.supplementary_tex.is_some(),
        "appendix must be split to supplementary.tex"
    );
    assert!(out
        .supplementary_tex
        .as_deref()
        .unwrap()
        .contains("Additional Proofs"));
    assert!(out
        .stripped_forbidden_packages
        .contains(&"wrapfig".to_string()));

    let conf = venue::audit_venue_conformance(
        "AAAI 2027",
        "submission",
        Some("regular"),
        tex,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(
        conf["passed"], true,
        "migrated AAAI tex must pass conformance: {conf}"
    );
}

#[test]
fn neurips_to_ijcai_archives_checklist_shims_natbib_and_splits_appendix() {
    let cat = venue::shipped_catalogue();
    let neurips_src = r#"\documentclass{article}
\usepackage[main]{neurips_2026}
\usepackage{booktabs}
\title{Graph Compression}
\author{Anonymous Author(s)}
\begin{document}
\maketitle
\begin{abstract}We compress graphs.\end{abstract}
\section{Introduction}
Uses \citep{g2024} and \citet{h2025} with hyperparameters lr=1e-3, 3 seeds on A100 GPUs.
\section{Conclusion}
Done.
\section*{Contribution Statement}
Alice led theory.
\bibliography{refs}
\appendix
\section{Proofs}
Proof details.
\section*{NeurIPS Paper Checklist}
\begin{enumerate}\item Test \answerYes{}\end{enumerate}
\end{document}
"#;
    let ijcai_kit = json!({
        "stage": "submission",
        "files": {"ijcai27.sty": "hash", "named.bst": "hash"},
        "main_style_file": "ijcai27.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(ijcai_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(neurips_src, &[], None, "IJCAI 2027", None, &opts, &cat)
        .expect("NeurIPS -> IJCAI succeeds");

    let tex = &out.new_main_tex;
    assert!(tex.contains("\\usepackage{ijcai27}"), "{tex}");
    assert!(tex.contains("\\providecommand{\\citep}"), "{tex}");
    assert!(!tex.contains("NeurIPS Paper Checklist"), "{tex}");
    assert!(!tex.contains("Contribution Statement"), "{tex}");
    assert!(!tex.contains("\\appendix"), "{tex}");
    assert!(out.supplementary_tex.is_some());
    assert!(out
        .archived_sections
        .iter()
        .any(|(n, _)| n.contains("neurips_checklist")));
    assert!(out
        .archived_sections
        .iter()
        .any(|(n, _)| n.contains("contribution_statement")));

    let conf = venue::audit_venue_conformance(
        "IJCAI 2027",
        "submission",
        Some("regular"),
        tex,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(
        conf["passed"], true,
        "migrated IJCAI tex must pass conformance: {conf}"
    );
}

#[test]
fn list_supported_venues_enumerates_pinned_catalog() {
    let cat = venue::shipped_catalogue();
    let list = list_supported_venues(&cat);
    assert!(
        list["pinned_editions"].as_u64().unwrap_or(0) >= 10,
        "{list}"
    );
    let eds = list["editions"].as_array().unwrap();
    for expected in [
        "icml-2027",
        "neurips-2026",
        "iclr-2027",
        "colm-2026",
        "arr-rolling",
        "acl-2027",
        "cvpr-2027",
        "aaai-2027",
        "ijcai-2027",
    ] {
        assert!(
            eds.iter().any(|e| e["edition_id"] == expected),
            "missing expected edition {expected}"
        );
    }
}

#[test]
fn title_preserves_balanced_braces_and_macros_while_dropping_stray_braces() {
    assert_eq!(
        preserve_balanced_braces(r"\textsc{SpecFold}: \emph{Fast} {LLM} Compression"),
        r"\textsc{SpecFold}: \emph{Fast} {LLM} Compression"
    );
    assert_eq!(
        preserve_balanced_braces(r"Cost \{A\} and unbalanced } trailing {"),
        r"Cost \{A\} and unbalanced  trailing "
    );

    let cat = venue::shipped_catalogue();
    let src = SAMPLE_ICLR_MANUSCRIPT.replace(
        r"\title{Spectral Folding for Long-Context KV Compression}",
        r"\title{\textsc{SpecFold}: \emph{Fast} {LLM} Compression}",
    );
    let acl_kit = json!({
        "stage": "submission",
        "files": {"acl.sty": "hash", "acl_natbib.bst": "hash"},
        "main_style_file": "acl.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(acl_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(&src, &[], None, "ACL 2027", None, &opts, &cat)
        .expect("migration with formatted title succeeds");
    assert!(
        out.new_main_tex
            .contains(r"\title{\textsc{SpecFold}: \emph{Fast} {LLM} Compression}"),
        "balanced title macros/braces must remain intact: {}",
        out.new_main_tex
    );
}

#[test]
fn inline_thebibliography_preserves_literal_dollar_tokens_without_regex_expansion() {
    let cat = venue::shipped_catalogue();
    let src = r#"\documentclass{article}
\usepackage{iclr2027_conference,times}
\title{Dollar Safe}
\author{Alice}
\begin{document}
\maketitle
\begin{abstract}Short abstract.\end{abstract}
\section{Introduction}
We cite \citep{cost2026}.
\section{Conclusion}
Done.
\begin{thebibliography}{1}
\bibitem{cost2026} Cost $0, $1, and $$O(n)$$ scaling for $100 budgets.
\end{thebibliography}
\end{document}
"#;
    let acl_kit = json!({
        "stage": "submission",
        "files": {"acl.sty": "hash", "acl_natbib.bst": "hash"},
        "main_style_file": "acl.sty"
    });
    let opts = MigrationOptions {
        official_kit: Some(acl_kit),
        ..MigrationOptions::default()
    };
    let out = migrate_manuscript(src, &[], None, "ACL 2027", None, &opts, &cat)
        .expect("migration with inline thebibliography succeeds");
    assert!(
        out.new_main_tex
            .contains(r"Cost $0, $1, and $$O(n)$$ scaling for $100 budgets."),
        "dollar tokens in thebibliography must not expand as regex backreferences: {}",
        out.new_main_tex
    );
}

#[test]
fn count_tabular_columns_parses_nested_braces_in_at_p_and_gt_specs() {
    assert_eq!(
        count_tabular_columns(r"\begin{tabular}{@{}lcc@{}} a & b & c \end{tabular}"),
        3
    );
    assert_eq!(
        count_tabular_columns(
            r"\begin{tabular}{@{}>{\centering\arraybackslash}p{2cm}ccr@{}} x \end{tabular}"
        ),
        4
    );
    assert_eq!(
        count_tabular_columns(
            r"\begin{tabular*}{\linewidth}[t]{@{\extracolsep{\fill}}l*{5}{@{}c}} x \end{tabular*}"
        ),
        6
    );
    assert_eq!(
        count_tabular_columns(
            r"\begin{tabularx}{\textwidth}{>{\raggedright}p{3cm}XXXX} x \end{tabularx}"
        ),
        5
    );
}

#[test]
fn appendix_splitter_ignores_appendixname_appendixpage_and_comments() {
    let doc = concat!(
        "\\section{Intro}\n",
        "See \\appendixname~A and \\appendixpage.\n",
        "% \\appendix\n",
        "Literal \\\\appendix does not split.\n",
        "\\section{Conclusion}\nDone.\n"
    );
    assert_eq!(find_appendix_command(doc), None);

    let with_real = format!("{doc}\\appendix\n\\section{{Proofs}}\n");
    let pos = find_appendix_command(&with_real).expect("real \\appendix must match");
    assert!(with_real[pos..].starts_with("\\appendix\n"));

    // Verify end-to-end parse_existing_manuscript does not split on \appendixname or comments
    let full = format!(
            "\\documentclass{{article}}\n\\title{{T}}\n\\begin{{document}}\n\\begin{{abstract}}A\\end{{abstract}}\n{doc}\\end{{document}}\n"
        );
    let parsed = parse_existing_manuscript(&full, None, &[]);
    assert!(
        parsed.appendix_block.is_none(),
        "must not split on \\appendixname or commented \\appendix: {:?}",
        parsed.appendix_block
    );
    assert!(parsed.body_before_bib.contains("\\appendixname"));
}
