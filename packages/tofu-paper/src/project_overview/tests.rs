use super::*;
use flate2::write::GzEncoder;
use flate2::Compression;
use std::io::Write;
use tempfile::TempDir;

fn sample_pdf_bytes(pages: usize) -> Vec<u8> {
    let mut out = b"%PDF-1.5\n/Type /Pages\n".to_vec();
    for i in 1..=pages {
        out.extend_from_slice(format!("/Type /Page\n(Sample page {i} content)\n").as_bytes());
    }
    out
}

#[test]
fn non_paper_code_repo_is_not_detected_as_paper_project() {
    let tmp = TempDir::new().expect("tempdir");
    fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\n",
    )
    .expect("write");
    fs::create_dir_all(tmp.path().join("src")).expect("mkdir");
    fs::write(tmp.path().join("src/main.rs"), "fn main() {}\n").expect("write");
    // Even a test fixture `.tex` under `tests/fixtures/` must not false-positive.
    fs::create_dir_all(tmp.path().join("tests/fixtures")).expect("mkdir");
    fs::write(
        tmp.path().join("tests/fixtures/sample.tex"),
        "\\documentclass{article}\n\\begin{document}Fixture\\end{document}\n",
    )
    .expect("write");

    let overview = analyze_paper_project(&PaperOverviewInput {
        project_id: stable_project_id("demo"),
        project_path: tmp.path().to_path_buf(),
        project_name: "demo".to_owned(),
        asset_url_prefix: "/api/v4/paper/project-asset?project=demo&file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1_700_000_000_000,
    });

    assert!(!overview.is_paper_project);
    assert!(overview.manuscripts.is_empty());
    assert!(summarize_paper_project(&overview).is_none());
}

#[test]
fn detects_latex_manuscript_extracts_vitality_figures_checks_and_reading_guide() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join("sections")).expect("mkdir");
    fs::create_dir_all(tmp.path().join("figures")).expect("mkdir");
    fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir");

    fs::write(
        tmp.path().join("main.tex"),
        r#"
\documentclass{article}
\usepackage{neurips_2026}
\graphicspath{{figures/}}
\title{FlashPaper: Rapid Structured Paper Understanding}
\author{Alice Smith \and Bob Chen\thanks{Equal contribution}}
\begin{document}
\maketitle
\begin{abstract}
We propose FlashPaper, a deterministic pipeline that extracts paper structure, visual figures, and a five-step fast-read roadmap directly from LaTeX manuscripts. Across 120 research repositories, FlashPaper cuts orientation time by 64\%.
\end{abstract}
\section{Introduction}\label{sec:intro}
Reading active manuscripts during multi-agent iteration is hard. Our contributions are:
\begin{itemize}
\item Automatic zero-config detection of academic paper projects.
\item Deterministic 5-step fast-read roadmap linked to exact PDF pages and source lines.
\end{itemize}
\input{sections/method}
\input{sections/experiments}
\bibliography{refs}
\end{document}
"#,
    )
    .expect("write main.tex");

    fs::write(
        tmp.path().join("sections/method.tex"),
        r#"
\section{Method}\label{sec:method}
FlashPaper parses the LaTeX AST and SyncTeX geometry in pure Rust \cite{smith2025}.
\subsection{Graph Projection}
We project sections, captions, and citations into a unified overview.
\begin{figure}[t]
\centering
\includegraphics[width=0.9\textwidth]{arch}
\caption{Overview of the FlashPaper architecture connecting projects to Paper Mode.}
\label{fig:arch}
\end{figure}
"#,
    )
    .expect("write method.tex");

    fs::write(
        tmp.path().join("sections/experiments.tex"),
        r#"
\section{Experiments}\label{sec:exp}
We evaluate FlashPaper against manual navigation \cite{missing_ref_2026}.
\begin{table}[t]
\caption{Main benchmark results comparing orientation latency across tasks.}
\label{tab:main}
\begin{tabular}{lr}
Method & Latency \\
FlashPaper & 2.8 min \\
\end{tabular}
\end{table}
"#,
    )
    .expect("write experiments.tex");

    fs::write(
        tmp.path().join("refs.bib"),
        r#"
@inproceedings{smith2025,
  title={Prior Paper Tooling},
  author={Smith, Alice},
  year={2025}
}
"#,
    )
    .expect("write refs.bib");

    // Minimal PNG header + compiled PDF + SyncTeX gz + review receipt
    fs::write(tmp.path().join("figures/arch.png"), b"\x89PNG\r\n\x1a\n").expect("write png");
    fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(9)).expect("write pdf");

    let synctex_raw = "SyncTeX Version:1\nInput:1:main.tex\nInput:2:sections/method.tex\nInput:3:sections/experiments.tex\n{1\nh1,10:0,0:100,100,0\n}\n{3\nh2,2:0,0:100,100,0\nh2,7:0,0:100,100,0\n}\n{6\nh3,2:0,0:100,100,0\nh3,5:0,0:100,100,0\n}\n";
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(synctex_raw.as_bytes()).expect("gz write");
    let gz_bytes = enc.finish().expect("gz finish");
    fs::write(tmp.path().join("main.synctex.gz"), gz_bytes).expect("write synctex");

    fs::write(
        tmp.path().join(".tofu/paper_review.json"),
        r#"{"venue":"NeurIPS","overall_rating":"7/10","summary":"Strong engineering and clear motivation.","blockers":["Fix missing citation missing_ref_2026 before camera ready."]}"#,
    )
    .expect("write review");

    let overview = analyze_paper_project(&PaperOverviewInput {
        project_id: "abc123".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "flashpaper".to_owned(),
        asset_url_prefix: "/api/v4/paper/project-asset?project=abc123&file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1_700_000_000_000,
    });

    assert!(overview.is_paper_project);
    assert_eq!(overview.manuscripts.len(), 1);
    let ms = &overview.manuscripts[0];
    assert_eq!(ms.title, "FlashPaper: Rapid Structured Paper Understanding");
    assert_eq!(ms.authors, vec!["Alice Smith", "Bob Chen"]);
    assert_eq!(ms.venue_hint.as_deref(), Some("NeurIPS"));
    assert_eq!(ms.compile_status, "compiled");
    assert_eq!(ms.page_count, 6); // SyncTeX max_page = 6
    assert_eq!(ms.figure_count, 1);
    assert_eq!(ms.table_count, 1);
    assert_eq!(ms.citation_count, 2);
    assert_eq!(ms.bib_entry_count, 1);
    assert!(ms.pdf_url.as_deref().unwrap_or("").contains("main.pdf"));

    // Figure resolved with exact SyncTeX page 3 and previewable URL
    let fig = ms
        .figures
        .iter()
        .find(|f| f.kind == "figure")
        .expect("figure");
    assert_eq!(fig.label, "fig:arch");
    assert!(fig.previewable);
    assert_eq!(fig.page_hint, Some(3));
    assert!(fig.file_url.as_deref().unwrap_or("").contains("arch.png"));

    // Table resolved with exact SyncTeX page 6
    let tab = ms
        .figures
        .iter()
        .find(|f| f.kind == "table")
        .expect("table");
    assert_eq!(tab.label, "tab:main");
    assert_eq!(tab.page_hint, Some(6));

    // 5-step Fast-Read Guide populated with exact anchors & page hints
    assert_eq!(ms.reading_guide.len(), 5);
    assert_eq!(ms.reading_guide[0].id, "problem_and_claims");
    assert_eq!(ms.reading_guide[0].page_hint, Some(1));
    assert!(ms.reading_guide[0].bullets.len() >= 2);
    assert_eq!(ms.reading_guide[1].id, "method_and_figures");
    assert_eq!(ms.reading_guide[1].page_hint, Some(3));
    assert_eq!(ms.reading_guide[1].section_anchor, "sec:method");
    assert_eq!(ms.reading_guide[2].id, "results_and_tables");
    assert_eq!(ms.reading_guide[2].page_hint, Some(6));
    assert_eq!(ms.reading_guide[3].id, "recent_iteration");
    assert_eq!(ms.reading_guide[4].id, "open_review_items");
    assert_eq!(ms.reading_guide[4].status, "attention");
    assert_eq!(ms.check_health.review_score.as_deref(), Some("7/10"));
    assert!(ms.check_health.open_blocker_count >= 1);
}

#[test]
fn guide_does_not_invent_checks_or_experiments() {
    let tmp = TempDir::new().unwrap();
    let input = PaperOverviewInput {
        project_id: "guide".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "guide".to_owned(),
        asset_url_prefix: "/assets/".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 0,
    };
    fs::write(tmp.path().join("paper.pdf"), sample_pdf_bytes(4)).unwrap();
    fs::write(tmp.path().join("refs.bib"), "").unwrap();
    let pdf = analyze_paper_project(&input);
    let paper = &pdf.manuscripts[0];
    assert!(!paper.check_health.passed_checks);
    assert_eq!(paper.reading_guide[4].status, "empty");

    let write = |body: &str| {
        let tex = format!("\\documentclass{{article}}\n\\title{{Theory}}\n\\begin{{document}}\n{body}\n\\end{{document}}\n");
        fs::write(tmp.path().join("paper.tex"), tex).unwrap();
        analyze_paper_project(&input)
    };
    let math = write(
        r"% \begin{abstract}ignored\end{abstract}
\begin{abstract}We learn $\frac{a_i}{b^2}$ and \(\alpha \leq x\).\end{abstract}
\section{Introduction} A question.
\section{Method}\label{sec:m} We use \[\sum_{i=1}^n x_i\] for prediction.
\section{Results} We find $$x! + y = 2$$ improves accuracy.",
    );
    let guide = &math.manuscripts[0].reading_guide;
    assert_eq!(guide[0].line, Some(5));
    assert_eq!(guide[0].section_anchor, "abstract");
    assert_eq!(
        guide[0].summary,
        r"We learn $\frac{a_i}{b^2}$ and \(\alpha \leq x\)."
    );
    assert_eq!(
        guide[1].summary,
        r"We use \[\sum_{i=1}^n x_i\] for prediction."
    );
    assert_eq!(
        guide[2].summary,
        "We find $$x! + y = 2$$ improves accuracy."
    );

    let floats = write(
        r"\section{Method}
\begin{figure}[t]\caption{An example $\alpha$ graph.}\end{figure}
Our model uses \begin{equation}a=b!\end{equation} to route tokens.",
    );
    let manuscript = &floats.manuscripts[0];
    assert_eq!(manuscript.figures[0].caption, r"An example $\alpha$ graph.");
    assert_eq!(
        manuscript.reading_guide[1].summary,
        r"Our model uses \begin{equation}a=b!\end{equation} to route tokens."
    );

    let theory = write(
        r"\section{Introduction} A conjecture.
\section{Theoretical Analysis} A proof.
\section{Conclusion} No experiments.
\section{Acknowledgments} We thank readers.",
    );
    assert_eq!(theory.manuscripts[0].reading_guide[1].status, "empty");
    let results = &theory.manuscripts[0].reading_guide[2];
    assert_eq!(results.status, "empty");
    assert!(results.section_title.is_empty() && results.summary.is_empty());

    let empirical = write(
        r"\section{Theoretical Analysis} A proof.
\section{Experiments} Measurements.",
    );
    let results = &empirical.manuscripts[0].reading_guide[2];
    assert_eq!(results.status, "ready");
    assert_eq!(results.section_title, "Experiments");
}

#[test]
fn supports_multiple_manuscripts_in_one_project() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join("workshop")).expect("mkdir");
    fs::write(
        tmp.path().join("main.tex"),
        "\\documentclass{article}\n\\title{Main Conference Paper}\n\\begin{document}\n\\section{Intro} Hello.\n\\end{document}\n",
    )
    .expect("write");
    fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(8)).expect("write");
    fs::write(
        tmp.path().join("workshop/short.tex"),
        "\\documentclass{article}\n\\title{Workshop Companion}\n\\begin{document}\n\\section{Overview} Short.\n\\end{document}\n",
    )
    .expect("write");

    let overview = analyze_paper_project(&PaperOverviewInput {
        project_id: "multi".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "research".to_owned(),
        asset_url_prefix: "/api/v4/paper/project-asset?project=multi&file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1_700_000_000_000,
    });

    assert!(overview.is_paper_project);
    assert_eq!(overview.manuscripts.len(), 2);
    assert_eq!(overview.manuscripts[0].title, "Main Conference Paper");
    assert_eq!(overview.manuscripts[0].compile_status, "compiled");
    assert_eq!(overview.manuscripts[1].title, "Workshop Companion");
    assert_eq!(overview.manuscripts[1].compile_status, "source_only");
}

#[test]
fn skips_tofu_worktrees_and_nested_git_repos_while_reading_tofu_review_receipts() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join(".tofu/worktrees/lane-1")).expect("mkdir");
    fs::create_dir_all(tmp.path().join("child-repo/.git")).expect("mkdir");
    fs::write(
        tmp.path().join(".tofu/worktrees/lane-1/main.tex"),
        "\\documentclass{article}\n\\title{Worktree Noise}\n\\begin{document}x\\end{document}\n",
    )
    .expect("write");
    fs::write(
        tmp.path().join("child-repo/paper.tex"),
        "\\documentclass{article}\n\\title{Nested Child Paper}\n\\begin{document}x\\end{document}\n",
    )
    .expect("write");

    let input = PaperOverviewInput {
        project_id: "parent".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "parent".to_owned(),
        asset_url_prefix: "/api/v4/paper/project-asset?project=parent&file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1_700_000_000_000,
    };
    let parent_overview = analyze_paper_project(&input);
    assert!(
        !parent_overview.is_paper_project,
        "worktree and nested git repo tex files must not classify parent container as a paper project"
    );
    assert!(analyze_paper_project_summary(&input).is_none());

    // Adding a real manuscript + `.tofu/paper_review.json` at the root works cleanly.
    fs::write(
        tmp.path().join("main.tex"),
        "\\documentclass{article}\n\\title{Root Paper}\n\\begin{document}\\section{Intro}ok\\end{document}\n",
    )
    .expect("write");
    fs::write(
        tmp.path().join(".tofu/paper_review.json"),
        r#"{"score":"8/10","venue":"ACL","summary":"Strong"}"#,
    )
    .expect("write");
    let full = analyze_paper_project(&input);
    assert!(full.is_paper_project);
    assert_eq!(full.manuscripts.len(), 1);
    assert_eq!(full.manuscripts[0].title, "Root Paper");
    assert_eq!(
        full.manuscripts[0].check_health.review_score.as_deref(),
        Some("8/10")
    );
    let fast = analyze_paper_project_summary(&input).expect("fast summary");
    let from_full = summarize_paper_project(&full).expect("full summary");
    assert_eq!(fast.title, from_full.title);
    assert_eq!(fast.manuscript_count, from_full.manuscript_count);
    assert_eq!(fast.review_score, from_full.review_score);
}

#[test]
fn extracts_multiline_icmltitle_and_formatted_title_variants() {
    let icml = r#"
\documentclass{article}
% \icmltitle{Commented Out Template Title}
\renewcommand{\icmltitle}[1]{#1}
\icmltitlerunning{Short Running Title}
\begin{document}
\twocolumn[
  \icmltitle{Documents or Questions? An Exploratory Out-of-Sample Test\\[2pt]
  of a \textbf{Pre-Registered} \emph{Token-Budget} Allocation Rule\thanks{Equal contribution.} % trailing note
  }
]
\end{document}
"#;
    assert_eq!(
        extract_manuscript_title(icml, None).as_deref(),
        Some("Documents or Questions? An Exploratory Out-of-Sample Test of a Pre-Registered Token-Budget Allocation Rule")
    );

    let with_short = r#"
\documentclass[11pt]{article}
\title[Short {[}v2{]}]{Stored but Not Extractable:\\
\textit{How \textbf{bf16} Rounding} Decouples Storage\footnote{Code attached.}}
\begin{document}\maketitle\end{document}
"#;
    assert_eq!(
        extract_manuscript_title(with_short, None).as_deref(),
        Some("Stored but Not Extractable: How bf16 Rounding Decouples Storage")
    );

    let running_only = r#"
\documentclass{article}
\icmltitlerunning{Fallback Running Headline}
\begin{document}Hello\end{document}
"#;
    assert_eq!(
        extract_manuscript_title(running_only, None).as_deref(),
        Some("Fallback Running Headline")
    );

    // Regression: `\texorpdfstring{\\}{ }` contains `\\}` where the closing brace is NOT escaped.
    let texorpdf = r#"
\documentclass{article}
\begin{document}
\twocolumn[
  \icmltitle{Documents or Questions? An Exploratory Out-of-Sample Test\texorpdfstring{\\}{ }of a Pre-Registered Token-Budget Allocation Rule}
  \begin{icmlauthorlist}\icmlauthor{Anonymous}{a}\end{icmlauthorlist}
]
Body text that must never be swallowed into the title.
\end{document}
"#;
    assert_eq!(
        extract_manuscript_title(texorpdf, None).as_deref(),
        Some("Documents or Questions? An Exploratory Out-of-Sample Test of a Pre-Registered Token-Budget Allocation Rule")
    );
}

#[test]
fn filters_standalone_templates_aux_and_dedups_while_keeping_five_distinct_papers() {
    let tmp = TempDir::new().expect("tempdir");
    let write = |rel: &str, content: &str| {
        let p = tmp.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(p, content).expect("write");
    };
    let write_pdf = |rel: &str, pages: usize| {
        let p = tmp.path().join(rel);
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(p, sample_pdf_bytes(pages)).expect("write pdf");
    };

    // 5 genuine distinct papers (including ICML + ACL venue editions sharing the exact same title).
    let icml_main = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\twocolumn[\n  \\icmltitle{Answer Containment Is Not Faithful Recitation: Storage, Routing,\n  and the Limits of Parametric Document Memory}\n]\n\\section{Intro}Body.\\end{document}\n";
    let acl_main = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Answer Containment Is Not Faithful Recitation:\\\\\nStorage, Routing, and the Limits of Parametric Document Memory}\n\\begin{document}\\maketitle\\section{Intro}Body.\\end{document}\n";
    let alloc = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\twocolumn[\n  \\icmltitle{Documents or Questions? An Exploratory Out-of-Sample Test\\\\\n  of a Pre-Registered Token-Budget Allocation Rule}\n]\n\\section{Intro}Body.\\end{document}\n";
    let mech_icml = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\twocolumn[\n  \\icmltitle{Stored but Not Extractable: A 0.6B--3B Study\\\\\n  of bf16 Master-Weight Rounding in Knowledge Injection}\n]\n\\section{Intro}Body.\\end{document}\n";
    let mech_acl = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Stored but Not Extractable: How bf16 Master-Weight Rounding\\\\\nDecouples Factual Storage from Question Answering}\n\\begin{document}\\maketitle\\section{Intro}Body.\\end{document}\n";

    write("paper/main.tex", icml_main);
    write_pdf("paper/main.pdf", 48);
    write("paper/acl2027/main.tex", acl_main);
    write_pdf("paper/acl2027/main.pdf", 13);
    write("paper/allocation/main.tex", alloc);
    write_pdf("paper/allocation/main.pdf", 21);
    write("paper/mechanism/main.tex", mech_icml);
    write_pdf("paper/mechanism/main.pdf", 23);
    write("paper/mechanism/acl2027/main.tex", mech_acl);
    write_pdf("paper/mechanism/acl2027/main.pdf", 15);

    // Standalone figures, preview, tikzposter (must be excluded).
    write(
        "paper/acl2027/figures/fig1.tex",
        "\\documentclass[tikz,border=2pt]{standalone}\n\\begin{document}fig\\end{document}\n",
    );
    write(
        "paper/standalone_root.tex",
        "\\documentclass{standalone}\n\\begin{document}x\\end{document}\n",
    );
    write(
        "paper/preview_root.tex",
        "\\documentclass{preview}\n\\begin{document}x\\end{document}\n",
    );
    write(
        "paper/poster_root.tex",
        "\\documentclass{tikzposter}\n\\begin{document}x\\end{document}\n",
    );

    // Style guides and bundled venue templates (must be excluded).
    let icml_tpl = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{Submission and Formatting Instructions for \\\\ International Conference on Machine Learning (ICML 2027)}]\\end{document}\n";
    write("docs/vendor/icml2027/example_paper.tex", icml_tpl);
    write("paper/style/example_paper.tex", icml_tpl);
    write("paper/icml2027_style/guide.tex", icml_tpl);
    write("paper/acl_latex.tex", "\\documentclass{article}\n\\usepackage{acl}\n\\title{Instructions for ACL Proceedings}\\begin{document}x\\end{document}\n");

    // Supplementary, backup, archive, scratch, and anonymous/same-dir duplicates.
    write("supplementary/out/analysis/allocation/main.tex", alloc);
    write("supplementary/out/analysis/mechanism/main.tex", mech_icml);
    write("backup_20261215/main.tex", icml_main);
    write("archive/old.tex", icml_main);
    write("paper/anonymous_submission/main.tex", icml_main);
    write("paper/allocation/main_baseline.tex", alloc);

    let input = PaperOverviewInput {
        project_id: "kr".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "knowledge-restored".to_owned(),
        asset_url_prefix: "/api/v4/paper/project-asset?project=kr&file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1_700_000_000_000,
    };
    let overview = analyze_paper_project(&input);
    assert_eq!(
        overview.manuscripts.len(),
        5,
        "got: {:#?}",
        overview
            .manuscripts
            .iter()
            .map(|m| (&m.main_tex_path, &m.title, &m.venue_hint))
            .collect::<Vec<_>>()
    );
    assert!(overview.excluded_aux_count >= 12);

    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "paper/acl2027/main.tex",
            "paper/allocation/main.tex",
            "paper/main.tex",
            "paper/mechanism/acl2027/main.tex",
            "paper/mechanism/main.tex",
        ])
    );
    for m in &overview.manuscripts {
        assert!(
            !matches!(
                m.title.as_str(),
                "paper" | "allocation" | "mechanism" | "figures" | "style" | "icml2027"
            ),
            "fallback dir title leaked: {} -> {}",
            m.main_tex_path.as_deref().unwrap_or(""),
            m.title
        );
    }

    let summary = analyze_paper_project_summary(&input).expect("summary");
    assert_eq!(summary.manuscript_count, 5);
    assert_eq!(summary.excluded_aux_count, overview.excluded_aux_count);
    assert_eq!(summary.papers.len(), 5);
}

#[test]
fn duplicate_prefers_compiled_canonical_paper_over_source_only_or_mirror() {
    let tmp = TempDir::new().expect("tempdir");
    let tex = "\\documentclass{article}\n\\title{Shared Paper Title}\n\\begin{document}\\section{Intro}Hi\\end{document}\n";
    fs::create_dir_all(tmp.path().join("paper")).expect("mkdir");
    fs::create_dir_all(tmp.path().join("anonymous_submission")).expect("mkdir");
    fs::write(tmp.path().join("paper/main.tex"), tex).expect("write");
    fs::write(tmp.path().join("anonymous_submission/main.tex"), tex).expect("write");
    fs::write(tmp.path().join("paper/main.pdf"), sample_pdf_bytes(4)).expect("pdf");
    fs::write(
        tmp.path().join("anonymous_submission/main.pdf"),
        sample_pdf_bytes(4),
    )
    .expect("pdf");

    let ov = analyze_paper_project(&PaperOverviewInput {
        project_id: "d".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "d".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    });
    assert_eq!(ov.manuscripts.len(), 1);
    assert_eq!(
        ov.manuscripts[0].main_tex_path.as_deref(),
        Some("paper/main.tex")
    );
    assert_eq!(ov.excluded_aux_count, 1);
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), Compression::default());
    z.write_all(b"1 0 <</Type /Pages /Count 12 /Kids []>>")
        .expect("zlib write");
    let compressed = z.finish().expect("zlib finish");
    let mut pdf = b"%PDF-1.5\n1 0 obj <</Type /ObjStm /Filter /FlateDecode>>\nstream\n".to_vec();
    pdf.extend_from_slice(&compressed);
    pdf.extend_from_slice(b"\nendstream\nendobj\n%%EOF\n");
    assert_eq!(pdf_page_count_from_objstm(&pdf), Some(12));

    assert_eq!(
        clean_latex_prose(r"Gain $\Delta$ and $9\times 10^4$"),
        r"Gain $\Delta$ and $9\times 10^4$"
    );
    assert!(!is_manuscript_relevant_path("paper3/acl2027/"));
    assert!(!is_manuscript_relevant_path("paper/main.log"));
    assert!(is_manuscript_relevant_path("paper/main.tex"));
}

#[test]
fn skips_operational_directories_in_non_git_walk() {
    let tmp = TempDir::new().expect("tempdir");
    for dir in [
        "data",
        "worktrees",
        "shadow-checkpoints",
        "backups",
        "logs",
        "uploads",
    ] {
        fs::create_dir_all(tmp.path().join(dir)).expect("mkdir");
        fs::write(
            tmp.path().join(dir).join("main.tex"),
            "\\documentclass{article}\n\\title{Operational Noise}\n\\begin{document}x\\end{document}\n",
        )
        .expect("write");
    }
    let input = PaperOverviewInput {
        project_id: "ops".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "ops".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let ov = analyze_paper_project(&input);
    assert!(!ov.is_paper_project);
    assert!(ov.manuscripts.is_empty());
    assert!(analyze_paper_project_summary(&input).is_none());
}

#[test]
fn summary_mode_matches_full_mode_fields_and_skips_synctex() {
    let tmp = TempDir::new().expect("tempdir");
    fs::create_dir_all(tmp.path().join("sections")).expect("mkdir");
    fs::create_dir_all(tmp.path().join("figures")).expect("mkdir");
    fs::create_dir_all(tmp.path().join("workshop")).expect("mkdir");
    fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir");

    fs::write(
        tmp.path().join("main.tex"),
        r#"\documentclass{article}
\usepackage{neurips_2026}
\title{Summary Parity Paper}
\begin{document}
\section{Intro} Hello \cite{a2025,b2025}.
\input{sections/body}
\bibliography{refs}
\end{document}
"#,
    )
    .expect("write");
    fs::write(
        tmp.path().join("sections/body.tex"),
        r#"\begin{figure}\includegraphics{arch}\caption{Arch}\label{fig:a}\end{figure}
\begin{table}\caption{Res}\label{tab:r}\end{table}
"#,
    )
    .expect("write");
    fs::write(tmp.path().join("figures/arch.png"), b"\x89PNG\r\n\x1a\n").expect("write");
    fs::write(tmp.path().join("figures/extra.png"), b"\x89PNG\r\n\x1a\n").expect("write");
    fs::write(tmp.path().join("refs.bib"), "@article{a2025, title={A}}\n").expect("write");
    fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(7)).expect("write");
    fs::write(
        tmp.path().join("main.log"),
        "Output written on main.pdf (7 pages, 12345 bytes).\n",
    )
    .expect("write");
    let synctex_raw = "SyncTeX Version:1\nInput:1:main.tex\n{7\nh1,1:0,0:10,10,0\n}\n";
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(synctex_raw.as_bytes()).expect("gz");
    fs::write(
        tmp.path().join("main.synctex.gz"),
        enc.finish().expect("fin"),
    )
    .expect("write");
    fs::write(
        tmp.path().join(".tofu/paper_review.json"),
        r#"{"venue":"NeurIPS","overall_rating":"8/10","summary":"Great.","blockers":["Add ablation study."]}"#,
    )
    .expect("write");
    fs::write(
        tmp.path().join("workshop/short.tex"),
        "\\documentclass{article}\n\\title{Companion Note}\n\\begin{document}Hi\\end{document}\n",
    )
    .expect("write");

    let input = PaperOverviewInput {
        project_id: "par".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "parity".to_owned(),
        asset_url_prefix: "/asset?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 42,
    };
    let full = analyze_paper_project(&input);
    let from_full = summarize_paper_project(&full).expect("from_full");
    let fast = analyze_paper_project_summary(&input).expect("fast");
    assert_eq!(
        serde_json::to_value(&fast).expect("json fast"),
        serde_json::to_value(&from_full).expect("json full")
    );
    assert_eq!(fast.figure_count, 2);
    assert_eq!(fast.table_count, 1);
    assert_eq!(fast.citation_count, 2);
    assert_eq!(fast.open_blocker_count, 1);
    assert_eq!(fast.page_count, 7);

    // Replacing `.synctex.gz` with a mismatched page count proves summary mode does not
    // decompress `.synctex.gz` (it relies on `.log` / `.pdf` instead).
    let synctex_diff = "SyncTeX Version:1\nInput:1:main.tex\n{99\nh1,1:0,0:10,10,0\n}\n";
    let mut enc2 = GzEncoder::new(Vec::new(), Compression::default());
    enc2.write_all(synctex_diff.as_bytes()).expect("gz2");
    fs::write(
        tmp.path().join("main.synctex.gz"),
        enc2.finish().expect("fin2"),
    )
    .expect("write");
    let fast_after = analyze_paper_project_summary(&input).expect("fast_after");
    assert_eq!(fast_after.page_count, 7);
}

#[test]
fn review_for_one_pdf_does_not_rate_its_siblings() {
    let tmp = tempfile::tempdir().unwrap();
    for dir in ["first", "second"] {
        let root = tmp.path().join(dir);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.tex"), format!("\\documentclass{{article}}\n\\title{{Study {dir}}}\n\\begin{{document}}\\section{{Introduction}}A question.\\end{{document}}")).unwrap();
    }
    let input = PaperOverviewInput {
        project_id: "fixture".into(),
        project_path: tmp.path().into(),
        project_name: "fixture".into(),
        asset_url_prefix: "/assets/".into(),
        retained_builds: vec![],
        cached_review: None,
        now_ms: 1,
    };
    let mut overview = analyze_paper_project(&input);
    assert_eq!(overview.manuscripts.len(), 2);
    let hint = CachedReviewHint {venue:Some("ACL".into()), review_body:"## Revision plan\nTest a matched control.\n## Quantitative Scores\n- Overall Assessment: 3.5 — check Table 1".into()};
    apply_cached_review_hint(&mut overview, &hint);
    let health = &overview.manuscripts[0].check_health;
    assert_eq!(health.review_score.as_deref(), Some("3.5"));
    assert_eq!(
        health.simulated_review.as_ref().unwrap().revision_plan,
        "Test a matched control."
    );
    assert!(overview.manuscripts[1].check_health.review_score.is_none());
    let mut input = input;
    input.cached_review = Some(hint);
    assert!(analyze_paper_project(&input).manuscripts[1]
        .check_health
        .review_score
        .is_none());
}

#[test]
fn apply_cached_review_hint_matches_second_full_analysis() {
    let tmp = TempDir::new().expect("tempdir");
    fs::write(
        tmp.path().join("main.tex"),
        "\\documentclass{article}\n\\usepackage{icml2027}\n\\title{Patch Test}\n\\begin{document}\n\\section{Intro} Body.\n\\begin{figure}\\caption{Missing label}\\end{figure}\n\\end{document}\n",
    )
    .expect("write");
    fs::write(tmp.path().join("main.pdf"), sample_pdf_bytes(5)).expect("write");
    let hint = CachedReviewHint {
        venue: Some("ICLR".to_owned()),
        review_body: format!(
            "# Review\n\n## Summary\nCrisp methodology and strong empirical gains.\n\n{}\n\n## Quantitative Scores\n- **Overall Rating**: 7\n- **Confidence**: 4\n",
            crate::review::SCORECARD_SEPARATOR_EN
        ),
    };
    let base_input = PaperOverviewInput {
        project_id: "patch".to_owned(),
        project_path: tmp.path().to_path_buf(),
        project_name: "patch".to_owned(),
        asset_url_prefix: "/asset?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 10,
    };
    let mut first_pass = analyze_paper_project(&base_input);
    apply_cached_review_hint(&mut first_pass, &hint);
    assert_eq!(
        first_pass.manuscripts[0]
            .check_health
            .review_score
            .as_deref(),
        Some("7")
    );
    assert_eq!(
        first_pass.manuscripts[0]
            .check_health
            .review_venue
            .as_deref(),
        Some("ICLR")
    );

    let mut enriched_input = base_input;
    enriched_input.cached_review = Some(hint);
    let second_pass = analyze_paper_project(&enriched_input);
    assert_eq!(
        serde_json::to_value(&first_pass).expect("patched json"),
        serde_json::to_value(&second_pass).expect("second pass json")
    );
}

#[test]
fn git_repo_discovery_skips_dot_and_nested_git_dirs_honors_gitignore_and_preserves_index() {
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let git_ok = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success());
    if !git_ok {
        return;
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "user.email", "test@example.com"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["config", "user.name", "Test"])
        .status();

    let write = |rel: &str, body: &str| {
        let full = canon.join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(full, body).expect("write");
    };
    let tex = |title: &str| {
        format!("\\documentclass{{article}}\n\\title{{{title}}}\n\\begin{{document}}Hi\\end{{document}}\n")
    };

    write("tracked.tex", &tex("Tracked Paper"));
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["add", "tracked.tex"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(&canon)
        .args(["commit", "-qm", "init"])
        .status();

    // Untracked skipped trees must never be surfaced as manuscripts.
    write("node_modules/pkg/noise.tex", &tex("Node Modules Noise"));
    write("target/debug/noise.tex", &tex("Target Noise"));
    write(".worktrees/w1/noise.tex", &tex("Worktree Noise"));
    write(".hidden/noise.tex", &tex("Hidden Dotdir Noise"));
    fs::create_dir_all(canon.join("nested_repo/.git")).expect("nested git");
    write("nested_repo/noise.tex", &tex("Nested Repo Noise"));
    write(
        ".tofu/worktrees/lane/noise.tex",
        &tex("Tofu Worktree Noise"),
    );

    // Normal untracked subdir + nested `.gitignore` (with negation) + empty subdir.
    write("normal_untr/notes.txt", "keep dir non-empty\n");
    write("normal_untr/sub/paper.tex", &tex("Normal Untracked Paper"));
    write(
        "normal_untr/nested_gi/.gitignore",
        "ignored.tex\nign_dir/\nign_star/*\n!ign_star/kept.tex\n",
    );
    write("normal_untr/nested_gi/ignored.tex", &tex("Ignored Paper"));
    write(
        "normal_untr/nested_gi/ign_dir/drop.tex",
        &tex("Ignored Dir Paper"),
    );
    write(
        "normal_untr/nested_gi/ign_star/drop.tex",
        &tex("Ignored Star Paper"),
    );
    write(
        "normal_untr/nested_gi/ign_star/kept.tex",
        &tex("Kept Negated Paper"),
    );
    fs::create_dir_all(canon.join("normal_untr/nested_gi/empty_sub")).expect("empty_sub");

    // Make `.git/index` stat-dirty by shifting tracked.tex mtime without altering contents.
    let past = UNIX_EPOCH + std::time::Duration::from_secs(1_577_836_800);
    fs::File::options()
        .write(true)
        .open(canon.join("tracked.tex"))
        .expect("open tracked")
        .set_modified(past)
        .expect("set_modified");
    let index_before = PaperFileStamp::from_symlink_path(&canon.join(".git/index"));

    let input = PaperOverviewInput {
        project_id: "git-opt".to_owned(),
        project_path: canon.clone(),
        project_name: "git-opt".to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    };
    let (overview, manifest) = analyze_paper_project_with_manifest(&input);
    assert!(manifest.used_git);
    assert!(manifest.captured_git_snapshot);

    // `--no-optional-locks` must leave a stat-dirty `.git/index` untouched.
    assert_eq!(
        PaperFileStamp::from_symlink_path(&canon.join(".git/index")),
        index_before,
        "read-only analysis must not rewrite .git/index"
    );

    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "normal_untr/nested_gi/ign_star/kept.tex",
            "normal_untr/sub/paper.tex",
            "tracked.tex",
        ])
    );

    let watched_dirs: BTreeSet<&Path> = manifest
        .watched_dirs
        .iter()
        .map(|(p, _)| p.as_path())
        .collect();
    assert!(watched_dirs.contains(canon.join("normal_untr").as_path()));
    assert!(watched_dirs.contains(canon.join("normal_untr/sub").as_path()));
    assert!(watched_dirs.contains(canon.join("normal_untr/nested_gi").as_path()));
    assert!(watched_dirs.contains(canon.join("normal_untr/nested_gi/empty_sub").as_path()));
    assert!(!watched_dirs.contains(canon.join("node_modules").as_path()));
    assert!(!watched_dirs.contains(canon.join(".worktrees").as_path()));
    assert!(!watched_dirs.contains(canon.join("nested_repo").as_path()));
    assert!(!watched_dirs.contains(canon.join("normal_untr/nested_gi/ign_dir").as_path()));

    let nested_markers: BTreeSet<&Path> = manifest
        .nested_git_markers
        .iter()
        .map(|(p, _)| p.as_path())
        .collect();
    assert!(nested_markers.contains(canon.join("nested_repo/.git").as_path()));

    // Untracked manuscript file discovered in the walk is merged into recent changes.
    let changed_paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .flat_map(|m| m.recent_changes.changed_files.iter())
        .map(|f| f.path.as_str())
        .collect();
    assert!(changed_paths.contains("normal_untr/sub/paper.tex"));

    // Verify exact git invocations & reused digests before running validation helpers.
    let invocations = TEST_GIT_INVOCATIONS
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.get(&canon).cloned())
        .unwrap_or_default();
    assert!(!invocations.is_empty());
    for argv in &invocations {
        assert_eq!(
            argv.first().map(String::as_str),
            Some("--no-optional-locks"),
            "every git call must pass --no-optional-locks: {argv:?}"
        );
        if argv.iter().any(|a| a == "ls-files") && argv.iter().any(|a| a == "--others") {
            for spec in PAPER_GIT_PATHSPECS {
                assert!(
                    !argv.iter().any(|a| a == spec),
                    "ls-files --others must not pass bare wildcard pathspec {spec}: {argv:?}"
                );
            }
        }
    }
    assert!(invocations
        .iter()
        .any(|a| a.iter().any(|s| s == "--cached")));
    assert!(invocations.iter().any(|a| {
        a.iter().any(|s| s == "--others")
            && a.iter().any(|s| s == "--directory")
            && a.iter().any(|s| s == "--no-empty-directory")
    }));
    assert!(invocations.iter().any(|a| {
        a.iter().any(|s| s == "status") && a.iter().any(|s| s == "--untracked-files=no")
    }));

    assert!(manifest.untracked_files_digest.is_some());
    assert_eq!(
        manifest.untracked_files_digest,
        git_untracked_files_digest(&canon)
    );
    assert!(manifest.git_status_digest.is_some());
    assert_eq!(
        manifest.git_status_digest,
        git_tracked_status_digest(&canon)
    );

    let (summary, summary_manifest) = analyze_paper_project_summary_with_manifest(&input);
    assert!(summary.is_some());
    assert_eq!(
        summary_manifest.untracked_files_digest,
        manifest.untracked_files_digest
    );
    assert!(summary_manifest.git_status_digest.is_none());
}

fn init_test_git_repo(canon: &Path) -> bool {
    let ok = Command::new("git")
        .arg("-C")
        .arg(canon)
        .args(["init", "-q"])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return false;
    }
    let _ = Command::new("git")
        .arg("-C")
        .arg(canon)
        .args(["config", "user.email", "test@example.com"])
        .status();
    let _ = Command::new("git")
        .arg("-C")
        .arg(canon)
        .args(["config", "user.name", "Test"])
        .status();
    true
}

fn write_test_file(root: &Path, rel: &str, body: &str) {
    let full = root.join(rel);
    if let Some(parent) = full.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(full, body).expect("write");
}

fn sample_min_tex(title: &str) -> String {
    format!(
        "\\documentclass{{article}}\n\\title{{{title}}}\n\\begin{{document}}Hi\\end{{document}}\n"
    )
}

fn test_overview_input(id: &str, canon: &Path) -> PaperOverviewInput {
    PaperOverviewInput {
        project_id: id.to_owned(),
        project_path: canon.to_path_buf(),
        project_name: id.to_owned(),
        asset_url_prefix: "/a?file=".to_owned(),
        retained_builds: Vec::new(),
        cached_review: None,
        now_ms: 1,
    }
}

fn recorded_git_invocations(canon: &Path) -> Vec<Vec<String>> {
    TEST_GIT_INVOCATIONS
        .get()
        .and_then(|m| m.lock().ok())
        .and_then(|g| g.get(canon).cloned())
        .unwrap_or_default()
}

pub(super) const CLEAN_ICML_TEX: &str = r#"\documentclass[10pt,twocolumn]{article}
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

pub(super) fn write_paper_fixture(root: &Path, rel: &str, content: impl AsRef<[u8]>) {
    let path = root.join(rel);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("mkdir");
    }
    fs::write(path, content.as_ref()).expect("write");
}

mod tests_figures_policy;
mod tests_git;
mod tests_readiness;
