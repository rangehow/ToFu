use super::*;

#[test]
fn badboxes_tracks_files_and_skips_box_text() {
    let log = "(./main.tex (./sec1.tex\nOverfull \\hbox (12.5pt too wide) in paragraph at lines 10--14\n[]\\OT1/cmr/m/n/10 (unbalanced parens here\n\nOverfull \\vbox (3.2pt too high) has occurred while \\output is active\n";
    let boxes = overfull_boxes(log);
    assert_eq!(boxes.len(), 2);
    assert_eq!(boxes[0]["file"], "./sec1.tex");
    assert_eq!(boxes[0]["lines"], json!([10, 14]));
    assert_eq!(boxes[1]["where"], "output");
}

#[test]
fn records_rejects_windows_reserved_and_dir_conflict() {
    let err = validate_source_records(&[json!({"path": "CON.tex", "content": "hi"})], "CON.tex")
        .unwrap_err();
    assert_eq!(err.code(), Some("source_path"));

    let err2 = validate_source_records(
        &[
            json!({"path": "a", "content": "x"}),
            json!({"path": "a/b.tex", "content": "y"}),
        ],
        "a/b.tex",
    )
    .unwrap_err();
    assert_eq!(err2.code(), Some("source_path"));
}

#[test]
fn pdf_pages_mediabox_and_size_row() {
    assert_eq!(
        pages_from_pdf_bytes(&json!({"text": "/Type /Pages /Type /Page /Type/Page"})).unwrap(),
        2
    );
    assert_eq!(
        parse_mediabox_height_text(&json!({"text": "/MediaBox [0 0 612 792]"})).unwrap(),
        792.0
    );
    let row = build_pdf_size_page_row(&json!({
        "receipt": {"artifacts": [{"name": "document.pdf", "size_bytes": 1048576}]},
        "data_len": 10,
        "pages": 8,
        "build_id": "abcdef0123456789",
    }))
    .unwrap();
    assert_eq!(row["message"], "PDF 1.00 MiB, 8 pages (build abcdef012345)");
}

#[test]
fn build_pdf_size_page_row_accepts_data_len_and_size_bytes_with_precedence() {
    let from_size_bytes = build_pdf_size_page_row(&json!({
        "size_bytes": 1_572_864,
        "pages": 4,
        "build_id": "1234567890ab",
    }))
    .expect("build row from size_bytes");
    assert_eq!(from_size_bytes["code"], "pdf_size_pages");
    assert_eq!(
        from_size_bytes["message"],
        "PDF 1.50 MiB, 4 pages (build 1234567890ab)"
    );

    let from_data_len = build_pdf_size_page_row(&json!({
        "data_len": 2_621_440,
        "pages": 6,
        "build_id": "fedcba987654",
    }))
    .expect("build row from data_len");
    assert_eq!(
        from_data_len["message"],
        "PDF 2.50 MiB, 6 pages (build fedcba987654)"
    );

    let both_present = build_pdf_size_page_row(&json!({
        "data_len": 2_097_152,
        "size_bytes": 5_242_880,
        "pages": 10,
        "build_id": "aaaa",
    }))
    .expect("build row with data_len precedence");
    assert_eq!(
        both_present["message"],
        "PDF 2.00 MiB, 10 pages (build aaaa)"
    );

    let explicit_zero_data_len = build_pdf_size_page_row(&json!({
        "data_len": 0,
        "size_bytes": 524_288,
        "pages": 1,
        "build_id": "dddd",
    }))
    .expect("build row with explicit zero data_len");
    assert_eq!(
        explicit_zero_data_len["message"],
        "PDF 0.00 MiB, 1 pages (build dddd)"
    );

    let null_data_len_falls_back = build_pdf_size_page_row(&json!({
        "data_len": Value::Null,
        "size_bytes": 524_288,
        "pages": 1,
        "build_id": "bbbb",
    }))
    .expect("build row when data_len is null");
    assert_eq!(
        null_data_len_falls_back["message"],
        "PDF 0.50 MiB, 1 pages (build bbbb)"
    );

    let receipt_still_wins = build_pdf_size_page_row(&json!({
        "receipt": {"artifacts": [{"name": "document.pdf", "size_bytes": 3_145_728}]},
        "size_bytes": 524_288,
        "pages": 3,
        "build_id": "cccc",
    }))
    .expect("build row when receipt is present");
    assert_eq!(
        receipt_still_wins["message"],
        "PDF 3.00 MiB, 3 pages (build cccc)"
    );
}

#[test]
fn pages_from_pdf_bytes_rejects_symlink_dir_and_oversized_and_scans_raw_bytes() {
    use std::io::Write;

    let dir = tempfile::tempdir().expect("tempdir");
    let pdf_bytes: &[u8] =
        b"%PDF-1.4\n\xff\xfe\x80\x00/Type /Pages /Type /Page\x81/Type\n/Page\x99/MediaBox [0 0 612 792]\n%%EOF";
    let pdf_path = dir.path().join("sample.pdf");
    std::fs::write(&pdf_path, pdf_bytes).expect("write pdf");

    assert_eq!(
        pages_from_pdf_bytes(&json!({"pdf_path": pdf_path.to_string_lossy()})).unwrap(),
        2
    );
    let b64 = {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD.encode(pdf_bytes)
    };
    assert_eq!(pages_from_pdf_bytes(&json!({"data_b64": b64})).unwrap(), 2);
    assert_eq!(
        parse_mediabox_height_text(&json!({"pdf_path": pdf_path.to_string_lossy()})).unwrap(),
        792.0
    );
    // Valid PDF containing only `/Type /Pages` (no individual `/Type /Page`) returns null.
    assert_eq!(
        pages_from_pdf_bytes(&json!({"text": "%PDF-1.4 /Type /Pages %%EOF"})).unwrap(),
        Value::Null
    );
    assert_eq!(
        pages_from_pdf_bytes(&json!({"text": "/Type\t/Page/Type\r\n/Page"})).unwrap(),
        2
    );

    // Directory is not a regular file.
    let dir_err =
        pages_from_pdf_bytes(&json!({"pdf_path": dir.path().to_string_lossy()})).unwrap_err();
    assert_eq!(dir_err.code(), Some("pdf_path"));

    #[cfg(unix)]
    {
        let link_path = dir.path().join("link.pdf");
        std::os::unix::fs::symlink(&pdf_path, &link_path).expect("symlink pdf");
        let link_err =
            pages_from_pdf_bytes(&json!({"pdf_path": link_path.to_string_lossy()})).unwrap_err();
        assert_eq!(link_err.code(), Some("pdf_path"));
        assert_eq!(
            parse_mediabox_height_text(&json!({"pdf_path": link_path.to_string_lossy()})).unwrap(),
            Value::Null
        );
    }

    // Oversized sparse PDF is rejected without allocating/reading unbounded data.
    let big_path = dir.path().join("oversized.pdf");
    {
        let mut file = std::fs::File::create(&big_path).expect("create sparse pdf");
        file.write_all(b"%PDF-1.4\n/Type /Page\n")
            .expect("write pdf header");
        file.set_len((crate::project_overview::MAX_SYNCTEX_DECOMPRESSED_BYTES + 1) as u64)
            .expect("extend sparse pdf");
    }
    let big_err =
        pages_from_pdf_bytes(&json!({"pdf_path": big_path.to_string_lossy()})).unwrap_err();
    assert_eq!(big_err.code(), Some("pdf_limit"));
    assert_eq!(
        parse_mediabox_height_text(&json!({"pdf_path": big_path.to_string_lossy()})).unwrap(),
        Value::Null
    );
}

#[test]
fn tex_diagnostics_overfull_fonts_images_and_quality_report() {
    let log = "./main.tex:8: LaTeX Error: File `foo.sty' not found.\n\
               ./main.tex:8: LaTeX Error: File `foo.sty' not found.\n\
               LaTeX Warning: Citation `bar2025' on page 1 undefined on input line 14.\n\
               LaTeX Warning: Reference `fig:arch' on page 2 undefined on input line 22.\n\
               ! Undefined control sequence.\nl.31 \\bogus\n";
    let diags = parse_tex_diagnostics(log, None, None, 10);
    assert_eq!(diags.len(), 4);
    assert_eq!(diags[0]["code"], "missing_package");
    assert_eq!(diags[0]["line"], 8);
    assert_eq!(diags[1]["code"], "undefined_citation");
    assert_eq!(diags[1]["line"], 14);
    assert_eq!(diags[2]["code"], "undefined_reference");
    assert_eq!(diags[2]["line"], 22);
    assert_eq!(diags[3]["code"], "tex_error");
    assert_eq!(diags[3]["line"], 31);

    let ov = overfull_diagnostics(
        "(./main.tex\nOverfull \\hbox (15.2pt too wide) in paragraph at lines 40--44\n",
        None,
        None,
    );
    assert_eq!(ov.len(), 1);
    assert_eq!(ov[0]["code"], "overfull_hbox");
    assert_eq!(ov[0]["file"], "main.tex");
    assert_eq!(ov[0]["line"], 40);

    let pdffonts_out = "\
name                                 type              encoding         emb sub uni object ID\n\
------------------------------------ ----------------- ---------------- --- --- --- ---------\n\
ABCDEF+CMR10                         Type 1            Builtin          yes yes no       4  0\n\
Helvetica                            Type 1            Standard         no  no  no       7  0\n";
    let font_rows = fonts_rows(Some(pdffonts_out));
    assert_eq!(font_rows.len(), 1);
    assert_eq!(font_rows[0]["severity"], "error");
    assert!(font_rows[0]["message"]
        .as_str()
        .unwrap()
        .contains("Helvetica"));
    assert_eq!(fonts_rows(None)[0]["code"], "fonts_check_failed");

    let pdfimages_out = "\
page   num  type   width height color comp bpc  enc interp  object ID x-ppi y-ppi size ratio\n\
   1     0  image    400    300  rgb     3   8  dct no            9  0    96    96  12K  3.4%\n\
   2     1  image    800    600  rgb     3   8  dct no           10  0   150   150  48K  3.4%\n\
   3     2  image   1600   1200  rgb     3   8  dct no           11  0   300   300  96K  3.4%\n";
    let img_rows = image_dpi_rows(Some(pdfimages_out));
    assert_eq!(img_rows.len(), 2);
    assert_eq!(img_rows[0]["severity"], "error");
    assert!(img_rows[0]["message"].as_str().unwrap().contains("96 DPI"));
    assert_eq!(img_rows[1]["severity"], "warning");
    assert!(img_rows[1]["message"].as_str().unwrap().contains("150 DPI"));

    let report = format_quality_report(&diags[..1], &font_rows);
    assert!(report.contains("Helvetica"));
}

#[test]
fn synctex_forward_inverse_and_geometry_mapping_roundtrip() {
    // 1 bp = 65781.76 sp roughly; use 6578176 sp (~100 bp) for clean coordinates.
    let synctex = "\
SyncTeX Version:1\n\
Input:1:./main.tex\n\
Input:2:@toolchain/latex.ltx\n\
{1\n\
h1,10:6578176,13156352:13156352,657818,0\n\
h1,25:6578176,26312704:13156352,657818,0\n\
h2,5:6578176,26312704:13156352,657818,0\n\
}\n";
    let fwd = synctex_locate(synctex, "b-1", "main.tex", 11);
    assert_eq!(fwd["page"], 1);
    assert_eq!(fwd["rects"].as_array().unwrap().len(), 1);
    let rect = &fwd["rects"][0];
    let h = rect["h"].as_f64().unwrap();
    let v = rect["v"].as_f64().unwrap() + rect["height"].as_f64().unwrap() * 0.5;

    // Inverse lookup at those coordinates resolves back to `main.tex` line 10 (never `@toolchain/`).
    let inv = synctex_inverse(synctex, "b-1", 1, h + 1.0, v);
    assert_eq!(inv["file"], "./main.tex");
    assert_eq!(inv["line"], 10);

    // Missing file in forward lookup returns null page & empty rects.
    let missing = synctex_locate(synctex, "b-1", "other.tex", 1);
    assert!(missing["page"].is_null());
    assert!(missing["rects"].as_array().unwrap().is_empty());

    let sections = iter_section_headings("\\section{Intro}\nBody\n\\subsection*{Details}\n");
    assert_eq!(sections.len(), 2);
    assert_eq!(sections[0], (1, "section".into(), "Intro".into()));
    assert_eq!(sections[1], (3, "subsection".into(), "Details".into()));

    assert!(has_pdf_cross_reference(
        b"%PDF-1.4\nxref\n0 1\n0000000000 65535 f \ntrailer\n<< /Root 1 0 R >>\nstartxref\n9\n%%EOF\n"
    ));
    assert!(!has_pdf_cross_reference(b"%PDF-1.4\nxref\n0 1\n%%EOF"));
    assert!(!has_pdf_cross_reference(b"plain text without xref"));
}

#[test]
fn source_checks_expand_inputs_and_resolve_declared_bibliography() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("sections")).unwrap();
    std::fs::write(
        dir.path().join("main.tex"),
        r"\documentclass[11pt]{article}
\begin{document}
\input{sections/body}
\bibliography{references}
\end{document}",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("sections/body.tex"),
        "\\section{Conclusion}Known \\citep{alpha2024} and missing \\citep{ghost2025}.\n\\input{sections/body}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("references.bib"),
        "@inproceedings{alpha2024,\n  title={Alpha},\n  author={A. Author},\n  year={2024}\n}\n",
    )
    .unwrap();

    let scanned = scan_tex_sources_dir(&json!({
        "root": dir.path(),
        "main_file": "main.tex",
    }))
    .unwrap();
    let tex_paths: Vec<String> = scanned["tex"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["path"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(
        tex_paths,
        vec!["main.tex", "sections/body.tex"],
        "{scanned}"
    );
    let bib_paths: Vec<String> = scanned["bibs"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r["path"].as_str().map(str::to_owned))
        .collect();
    assert_eq!(bib_paths, vec!["references.bib"], "{scanned}");

    let rows = run_source_checks_dir(&json!({
        "root": dir.path(),
        "main_file": "main.tex",
    }))
    .unwrap();
    let rows = rows.as_array().unwrap();
    let undef: Vec<String> = rows
        .iter()
        .filter(|r| r["code"] == "undefined_citation")
        .map(|r| r["message"].as_str().unwrap_or("").to_owned())
        .collect();
    assert!(
        undef.iter().any(|m| m.contains("ghost2025")),
        "missing citation must be reported: {rows:?}"
    );
    assert!(
        !undef.iter().any(|m| m.contains("alpha2024")),
        "references.bib must resolve declared \\bibliography key: {rows:?}"
    );
    assert!(
        !rows.iter().any(|r| r["code"] == "missing_bibliography"),
        "declared references.bib must be discovered: {rows:?}"
    );
}

#[test]
fn validate_source_records_enforces_path_confinement_and_main_presence() {
    for bad_path in [
        "../escape.tex",
        "/abs/main.tex",
        "a\\b.tex",
        "a:b.tex",
        "a\0b.tex",
    ] {
        let err = validate_source_records(&[json!({"path": bad_path, "content": "hi"})], bad_path)
            .unwrap_err();
        assert_eq!(err.code(), Some("source_path"), "path={bad_path:?}");
    }
    let empty = validate_source_records(&[], "main.tex").unwrap_err();
    assert_eq!(empty.code(), Some("source_limit"));

    let missing_main =
        validate_source_records(&[json!({"path": "sec.tex", "content": "x"})], "main.tex")
            .unwrap_err();
    assert_eq!(missing_main.code(), Some("main_file"));

    let ok = validate_source_records(
        &[
            json!({"path": "sections/b.tex", "content": "B"}),
            json!({"path": "main.tex", "content": "M"}),
        ],
        "main.tex",
    )
    .unwrap();
    assert_eq!(ok["files"][0][0], "main.tex");
    assert_eq!(ok["files"][1][0], "sections/b.tex");
    assert_eq!(ok["manifest_digest"].as_str().unwrap().len(), 64);

    let merged = merge_and_cap_check_rows(&json!({
        "row_groups": [
            [{"severity": "info", "file": "b.tex", "line": 2}],
            [{"severity": "error", "file": "a.tex", "line": 5}, {"severity": "warning", "file": "a.tex", "line": 1}]
        ],
        "max_rows": 2,
        "sort": true,
    }))
    .unwrap();
    let arr = merged.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["severity"], "error");
    assert_eq!(arr[1]["severity"], "warning");
}

#[test]
fn layout_quality_flags_zero_main_figures_and_appendix_dump() {
    let zero_main = r#"
\documentclass{article}
\begin{document}
\section{Intro} Only prose here.
% \includegraphics{commented_out.pdf}
\appendix
\begin{figure}\includegraphics{figs/a.pdf}\end{figure}
\end{document}
"#;
    let rows = layout_quality_rows(&[("main.tex".into(), zero_main.into())]);
    assert!(
        rows.iter()
            .any(|r| r["code"] == "main_body_zero_figures" && r["severity"] == "error"),
        "expected main_body_zero_figures error, got {rows:?}"
    );

    let long_no_fig = format!(
        "\\documentclass{{article}}\\begin{{document}}\\section{{Intro}} {} \\end{{document}}",
        "word ".repeat(1400)
    );
    let rows_long = layout_quality_rows(&[("main.tex".into(), long_no_fig)]);
    assert!(
        rows_long
            .iter()
            .any(|r| r["code"] == "main_body_zero_figures" && r["severity"] == "error"),
        "expected main_body_zero_figures on substantial body, got {rows_long:?}"
    );

    let dump = r#"
\documentclass{article}
\begin{document}
\section{Intro}
\begin{figure}\includegraphics{figs/f1.pdf}\end{figure}
\label{tofu-pipeline-body-end}
\begin{figure}\includegraphics{figs/a1.pdf}\end{figure}
\begin{figure}\begin{tikzpicture}\draw (0,0)--(1,1);\end{tikzpicture}\end{figure}
\begin{figure}\includegraphics{figs/a3.pdf}\end{figure}
\end{document}
"#;
    let rows_dump = layout_quality_rows(&[("main.tex".into(), dump.into())]);
    assert!(
        rows_dump
            .iter()
            .any(|r| r["code"] == "appendix_figure_dump" && r["severity"] == "warning"),
        "expected appendix_figure_dump warning, got {rows_dump:?}"
    );
    assert!(!rows_dump
        .iter()
        .any(|r| r["code"] == "main_body_zero_figures"));

    // Standalone figure `.tex` passed alongside `main.tex` must be ignored.
    let standalone = "\\documentclass{standalone}\\begin{document}\\begin{tikzpicture}\\end{tikzpicture}\\end{document}";
    let rows_with_sa = layout_quality_rows(&[
        ("figures/f1.tex".into(), standalone.into()),
        ("main.tex".into(), zero_main.into()),
    ]);
    assert!(rows_with_sa
        .iter()
        .any(|r| r["code"] == "main_body_zero_figures"));
}

#[test]
fn layout_quality_flags_skinny_and_consecutive_tables_and_exempts_wide_or_paired() {
    let main = r#"
\documentclass{article}
\usepackage{icml2027}
\begin{document}
\twocolumn[\icmltitle{T}]
\begin{figure}\includegraphics{ok.pdf}\end{figure}

% Single-column narrow table in two-column body -> NOT skinny.
\begin{table}[t]\label{tab:single_ok}\begin{tabular}{lccc}\toprule a&b&c&d\\\bottomrule\end{tabular}\end{table}

This is a substantial intervening paragraph explaining the results in full detail across multiple sentences so the next table is clearly separated from the previous table and never considered consecutive by the bridge rule.

% Full-width table* with 3 narrow cols -> SKINNY.
\begin{table*}[t]\label{tab:skinny_star}\begin{tabular}{@{}lcc@{}}\toprule a&b&c\\\bottomrule\end{tabular}\end{table*}

This is another substantial intervening paragraph separating the skinny table from the exempted tables below so each rule is verified independently without triggering a consecutive warning.

% Exempt: wide p{} column, tabularx{\textwidth}, \resizebox{\textwidth}, \extracolsep{\fill}, 2 minipages, 5 cols.
\begin{table*}[t]\begin{tabular}{lrp{5cm}}\toprule a&b&c\\\bottomrule\end{tabular}\end{table*}
This separates the first exempt table with enough words to stay well above the twenty-five word median sentence bridge threshold used for consecutive narrow table grouping.
\begin{table*}[t]\begin{tabularx}{\textwidth}{lXX}\toprule a&b&c\\\bottomrule\end{tabularx}\end{table*}
\begin{table*}[t]\resizebox{\textwidth}{!}{\begin{tabular}{lcc}\toprule a&b&c\\\bottomrule\end{tabular}}\end{table*}
\begin{table*}[t]\begin{tabular*}{\textwidth}{@{\extracolsep{\fill}}lcc}\toprule a&b&c\\\bottomrule\end{tabular*}\end{table*}
\begin{table*}[t]\begin{minipage}{0.48\textwidth}\begin{tabular}{lc}a&b\end{tabular}\end{minipage}\begin{minipage}{0.48\textwidth}\begin{tabular}{lc}c&d\end{tabular}\end{minipage}\end{table*}
\begin{table*}[t]\begin{tabular}{lcccc}\toprule a&b&c&d&e\\\bottomrule\end{tabular}\end{table*}

% Consecutive narrow tables with short bridge -> CONSECUTIVE.
\begin{table}[t]\label{tab:c1}\begin{tabular}{lcr}\toprule a&b&c\\\bottomrule\end{tabular}\end{table}
Short bridge sentence between the two narrow tables.
\begin{table}[t]\label{tab:c2}\begin{tabular}{lcr}\toprule d&e&f\\\bottomrule\end{tabular}\end{table}

\appendix
\onecolumn
\begin{table}[h]\label{tab:app_skinny}\input{tables/app_small}\end{table}
\end{document}
"#;
    let app_small = "\\begin{tabular}{@{}rrrr@{}}\\toprule 1&2&3&4\\\\\\bottomrule\\end{tabular}";
    let rows = layout_quality_rows(&[
        ("main.tex".into(), main.into()),
        ("tables/app_small.tex".into(), app_small.into()),
    ]);
    let skinny: Vec<&Value> = rows
        .iter()
        .filter(|r| r["code"] == "skinny_table_layout")
        .collect();
    assert_eq!(skinny.len(), 2, "expected 2 skinny tables, got {skinny:?}");
    assert!(skinny[0]["message"]
        .as_str()
        .unwrap()
        .contains("tab:skinny_star"));
    assert!(skinny[1]["message"]
        .as_str()
        .unwrap()
        .contains("tab:app_skinny"));

    let consec: Vec<&Value> = rows
        .iter()
        .filter(|r| r["code"] == "consecutive_skinny_tables")
        .collect();
    assert_eq!(
        consec.len(),
        1,
        "expected 1 consecutive pair, got {consec:?}"
    );
    assert!(consec[0]["message"].as_str().unwrap().contains("tab:c1"));
    assert!(consec[0]["message"].as_str().unwrap().contains("tab:c2"));

    // Verify `document_engine::booktabs_table_quality_audit` blocks skinny full-width `table*`.
    let bt = crate::document_engine::booktabs_table_quality_audit(&[(
        "tab_skinny.tex".into(),
        "\\begin{table*}\\label{tab:s}\\caption{Short.}\\begin{tabular}{lcc}\\toprule a&b&c\\\\\\bottomrule\\end{tabular}\\end{table*}".into(),
    )]);
    assert_eq!(bt["passed"], false, "{bt}");
    assert!(
        bt["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap_or("").contains("skinny_table_layout")),
        "expected delegated skinny_table_layout error, got {bt}"
    );

    // Verify oversized `figure*[t]` (explicit height > \dbltopfraction) & PDF MediaBox height check.
    let oversized_tex = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\begin{figure*}[t]\\includegraphics[height=0.72\\textheight]{tall.pdf}\\caption{Tall.}\\end{figure*}\n\\end{document}\n";
    let ov_rows = layout_quality_rows(&[("main.tex".into(), oversized_tex.into())]);
    assert!(
        ov_rows
            .iter()
            .any(|r| r["code"] == "oversized_double_column_float" && r["severity"] == "error"),
        "expected oversized_double_column_float error, got {ov_rows:?}"
    );
    // Same figure WITH `[tp]` or `\renewcommand{\dbltopfraction}{0.9}` passes.
    let ok_dbl = "\\documentclass{article}\n\\usepackage{icml2027}\n\\renewcommand{\\dbltopfraction}{0.9}\n\\begin{document}\n\\begin{figure*}[t]\\includegraphics[height=0.72\\textheight]{tall.pdf}\\caption{Tall.}\\end{figure*}\n\\end{document}\n";
    assert!(!layout_quality_rows(&[("main.tex".into(), ok_dbl.into())])
        .iter()
        .any(|r| r["code"] == "oversized_double_column_float"));

    // Verify PDF MediaBox aspect-ratio detection on a 6.77x6.64 in figure (exact `fig_curves` geometry).
    let tmp = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(tmp.path().join("figs")).expect("mkdir");
    std::fs::write(
        tmp.path().join("figs/tall_curve.pdf"),
        b"%PDF-1.4\n1 0 obj <</Type /Page /MediaBox [ 0 0 487.22 478.40 ]>> endobj\n%%EOF\n",
    )
    .expect("write pdf");
    let main_pdf_tex = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\n\\begin{figure*}[t]\\includegraphics[width=0.86\\textwidth]{figs/tall_curve}\\caption{Four-line observed recall caption describing six curves across annotation fractions and seeds with exact token interpolation and pre-registered crossover threshold markers and ceiling reference lines.}\\end{figure*}\n\\end{document}\n";
    let pdf_rows = check_wide_figure_pdf_heights(
        tmp.path(),
        &[("main.tex".into(), main_pdf_tex.into())],
        &[tmp.path().to_path_buf()],
    );
    assert!(
        pdf_rows
            .iter()
            .any(|r| r["code"] == "oversized_double_column_float" && r["severity"] == "error"),
        "expected PDF MediaBox oversized_double_column_float error, got {pdf_rows:?}"
    );
}

#[test]
fn pdf_layout_bbox_flags_lonely_float_skinny_table_and_deferred_figures() {
    let mut xml = String::from("<doc>\n");
    // Page 1: normal dense one-column prose page ending with References heading.
    xml.push_str("<page width=\"612\" height=\"792\">\n");
    for i in 0..45 {
        let y = 70.0 + (i as f64) * 14.0;
        xml.push_str(&format!(
            "<line>\n\
             <word xMin=\"55\" yMin=\"{y}\" xMax=\"120\" yMax=\"{y2}\">Normal</word>\n\
             <word xMin=\"125\" yMin=\"{y}\" xMax=\"200\" yMax=\"{y2}\">academic</word>\n\
             <word xMin=\"205\" yMin=\"{y}\" xMax=\"280\" yMax=\"{y2}\">paragraph</word>\n\
             <word xMin=\"285\" yMin=\"{y}\" xMax=\"350\" yMax=\"{y2}\">sentence</word>\n\
             <word xMin=\"355\" yMin=\"{y}\" xMax=\"420\" yMax=\"{y2}\">explaining</word>\n\
             <word xMin=\"425\" yMin=\"{y}\" xMax=\"480\" yMax=\"{y2}\">results</word>\n\
             <word xMin=\"485\" yMin=\"{y}\" xMax=\"542\" yMax=\"{y2}\">clearly</word>\n\
             </line>\n",
            y2 = y + 9.0
        ));
    }
    xml.push_str("<line>\n<word xMin=\"55\" yMin=\"710\" xMax=\"120\" yMax=\"722\">References</word>\n</line>\n</page>\n");

    // Page 2: lonely single-float page (Figure 1 centered at y=270..515, ~38% fill)
    // WITH 20 ICML monotonic review line numbers in left margin.
    xml.push_str("<page width=\"612\" height=\"792\">\n");
    xml.push_str("<line>\n<word xMin=\"188\" yMin=\"48\" xMax=\"409\" yMax=\"56\">RunningHeader</word>\n</line>\n");
    for i in 0..20 {
        let y = 70.0 + (i as f64) * 32.0;
        let n = 100 + i;
        xml.push_str(&format!(
            "<line>\n<word xMin=\"32\" yMin=\"{y}\" xMax=\"46\" yMax=\"{y2}\">{n}</word>\n</line>\n",
            y2 = y + 8.0
        ));
    }
    xml.push_str("<line>\n<word xMin=\"180\" yMin=\"270\" xMax=\"360\" yMax=\"279\">Panel title</word>\n</line>\n");
    xml.push_str("<line>\n<word xMin=\"55\" yMin=\"490\" xMax=\"90\" yMax=\"499\">Figure</word>\n<word xMin=\"94\" yMin=\"490\" xMax=\"104\" yMax=\"499\">1.</word>\n<word xMin=\"108\" yMin=\"490\" xMax=\"540\" yMax=\"499\">Deferred lonely figure caption.</word>\n</line>\n");
    xml.push_str("<line>\n<word xMin=\"295\" yMin=\"740\" xMax=\"305\" yMax=\"749\">2</word>\n</line>\n</page>\n");

    // Page 3: Appendix page with a centered skinny full-width Table 10 (x=210..390 -> 37% of 487pt).
    xml.push_str("<page width=\"612\" height=\"792\">\n");
    xml.push_str("<line>\n<word xMin=\"55\" yMin=\"72\" xMax=\"68\" yMax=\"82\">A.</word>\n<word xMin=\"72\" yMin=\"72\" xMax=\"160\" yMax=\"82\">Appendix</word>\n</line>\n");
    xml.push_str("<line>\n<word xMin=\"55\" yMin=\"120\" xMax=\"88\" yMax=\"129\">Table</word>\n<word xMin=\"92\" yMin=\"120\" xMax=\"106\" yMax=\"129\">10.</word>\n<word xMin=\"110\" yMin=\"120\" xMax=\"542\" yMax=\"129\">Wide caption spanning the entire one-column text block.</word>\n</line>\n");
    for r in 0..5 {
        let y = 140.0 + (r as f64) * 11.0;
        xml.push_str(&format!(
            "<line>\n<word xMin=\"210\" yMin=\"{y}\" xMax=\"240\" yMax=\"{y2}\">0.1</word>\n\
             <word xMin=\"350\" yMin=\"{y}\" xMax=\"390\" yMax=\"{y2}\">0.95</word>\n</line>\n",
            y2 = y + 8.0
        ));
    }
    xml.push_str("</page>\n");

    // Page 4: full-page textless raster figure (caption at very bottom y=700..712) -> NOT lonely.
    xml.push_str("<page width=\"612\" height=\"792\">\n");
    xml.push_str("<line>\n<word xMin=\"55\" yMin=\"700\" xMax=\"90\" yMax=\"710\">Figure</word>\n<word xMin=\"94\" yMin=\"700\" xMax=\"104\" yMax=\"710\">2.</word>\n<word xMin=\"108\" yMin=\"700\" xMax=\"540\" yMax=\"710\">Full-page raster visual.</word>\n</line>\n");
    xml.push_str("</page>\n</doc>\n");

    let rows = audit_pdf_layout_from_bbox_xml(&xml);
    assert!(
        rows.iter()
            .any(|r| r["code"] == "lonely_float_page" && r["line"] == 2),
        "expected lonely_float_page on page 2, got {rows:?}"
    );
    assert!(!rows
        .iter()
        .any(|r| r["code"] == "lonely_float_page" && r["line"] == 4));
    assert!(
        rows.iter()
            .any(|r| r["code"] == "skinny_rendered_table" && r["line"] == 3),
        "expected skinny_rendered_table on page 3, got {rows:?}"
    );
    assert!(
        rows.iter()
            .any(|r| r["code"] == "deferred_body_figures" && r["severity"] == "error"),
        "expected deferred_body_figures error, got {rows:?}"
    );
    assert_eq!(
        lonely_float_page_rows(None)[0]["code"],
        "pdf_layout_check_failed"
    );

    // Verify `document_engine::audit_pdf_visual_geometry` delegates cleanly.
    let vga = crate::document_engine::audit_pdf_visual_geometry(
        &xml,
        crate::document_engine::PdfVisualMode::ManuscriptPage {
            two_column: false,
            margin_left_pt: 50.0,
            margin_right_pt: 50.0,
            is_acl_review: false,
        },
    );
    assert_eq!(vga["passed"], false);
    assert!(vga["layout_findings"].as_array().unwrap().len() >= 3);
}

#[cfg(unix)]
#[test]
fn section_page_map_and_scans_enforce_containment_and_nofollow() {
    use std::sync::mpsc;
    use std::time::Duration;

    fn finish_within<T: Send + 'static>(label: &str, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        let value = rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| panic!("{label} blocked past 2s timeout"));
        let _ = handle.join();
        value
    }

    fn mkfifo(path: &Path) {
        let status = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .expect("spawn mkfifo");
        assert!(status.success(), "mkfifo failed for {}", path.display());
    }

    let outer = tempfile::tempdir().expect("tempdir");
    let wd = outer.path().join("paper");
    std::fs::create_dir(&wd).expect("mkdir paper");
    let wd_str = wd.to_string_lossy().into_owned();

    let escape = outer.path().join("escape.tex");
    std::fs::write(&escape, "\\section{Secret}\n").expect("write escape.tex");
    let main_tex = wd.join("main.tex");
    std::fs::write(
        &main_tex,
        "\\documentclass{article}\n\\begin{document}\n\\section{Intro}\n\\end{document}\n",
    )
    .expect("write main.tex");

    // Reject traversal and absolute escape in both `root` and `file`.
    for bad in ["../escape.tex", "/etc/passwd"] {
        let root_err = section_page_map_from_dir(&json!({
            "workdir": wd_str,
            "root": bad,
            "synctex_raw": "",
        }))
        .expect_err(&format!("root={bad} must be rejected"));
        assert_eq!(root_err.code(), Some("source_path"));

        let file_err = section_page_map_from_dir(&json!({
            "workdir": wd_str,
            "root": "main.tex",
            "file": bad,
            "synctex_raw": "",
        }))
        .expect_err(&format!("file={bad} must be rejected"));
        assert_eq!(file_err.code(), Some("source_path"));
    }

    // Reject in-root and out-of-root symlinks and FIFO for `.tex`.
    let in_link = wd.join("in_link.tex");
    std::os::unix::fs::symlink(&main_tex, &in_link).expect("symlink in_link");
    let out_link = wd.join("out_link.tex");
    std::os::unix::fs::symlink(&escape, &out_link).expect("symlink out_link");
    for sym in ["in_link.tex", "out_link.tex"] {
        let root_err = section_page_map_from_dir(&json!({
            "workdir": wd_str,
            "root": sym,
            "synctex_raw": "",
        }))
        .expect_err(&format!("root symlink {sym} must be rejected"));
        assert_eq!(root_err.code(), Some("source_path"));

        let file_err = section_page_map_from_dir(&json!({
            "workdir": wd_str,
            "root": "main.tex",
            "file": sym,
            "synctex_raw": "",
        }))
        .expect_err(&format!("file symlink {sym} must be rejected"));
        assert_eq!(file_err.code(), Some("source_path"));
    }

    let fifo_tex = wd.join("fifo.tex");
    mkfifo(&fifo_tex);
    let wd_clone = wd_str.clone();
    let fifo_root_err = finish_within("section_page_map root=fifo.tex", move || {
        section_page_map_from_dir(&json!({
            "workdir": wd_clone,
            "root": "fifo.tex",
            "synctex_raw": "",
        }))
    })
    .expect_err("root fifo.tex must be rejected");
    assert_eq!(fifo_root_err.code(), Some("source_path"));

    let wd_clone = wd_str.clone();
    let fifo_file_err = finish_within("section_page_map file=fifo.tex", move || {
        section_page_map_from_dir(&json!({
            "workdir": wd_clone,
            "root": "main.tex",
            "file": "fifo.tex",
            "synctex_raw": "",
        }))
    })
    .expect_err("file fifo.tex must be rejected");
    assert_eq!(fifo_file_err.code(), Some("source_path"));

    // Symlink `.log` must not be read (page count stays null, not 42).
    let secret_log = outer.path().join("secret.log");
    std::fs::write(
        &secret_log,
        "Output written on main.pdf (42 pages, 12345 bytes).\n",
    )
    .expect("write secret.log");
    let main_log = wd.join("main.log");
    std::os::unix::fs::symlink(&secret_log, &main_log).expect("symlink main.log");
    let res_sym_log = section_page_map_from_dir(&json!({
        "workdir": wd_str,
        "root": "main.tex",
        "synctex_raw": "",
    }))
    .expect("valid main.tex with symlink main.log succeeds without reading symlink");
    assert_eq!(res_sym_log["report"]["pages"], Value::Null);
    assert_eq!(res_sym_log["report"]["sections"][0]["title"], "Intro");

    // FIFO `.log` must not block and yields null pages.
    std::fs::remove_file(&main_log).expect("rm main.log");
    mkfifo(&main_log);
    let wd_clone = wd_str.clone();
    let res_fifo_log = finish_within("section_page_map main.log=fifo", move || {
        section_page_map_from_dir(&json!({
            "workdir": wd_clone,
            "root": "main.tex",
            "synctex_raw": "",
        }))
    })
    .expect("valid main.tex with FIFO main.log succeeds without blocking");
    assert_eq!(res_fifo_log["report"]["pages"], Value::Null);

    // Regular `.log` works as expected.
    std::fs::remove_file(&main_log).expect("rm fifo main.log");
    std::fs::write(
        &main_log,
        "Output written on main.pdf (7 pages, 9999 bytes).\n",
    )
    .expect("write main.log");
    let res_ok = section_page_map_from_dir(&json!({
        "workdir": wd_str,
        "root": "main.tex",
        "synctex_raw": "",
    }))
    .expect("valid regular main.tex + main.log");
    assert_eq!(res_ok["report"]["pages"], 7);

    // scan_tex_sources_dir_inner skips FIFO without blocking.
    let wd_path = wd.clone();
    let (scanned_tex, _) = finish_within("scan_tex_sources_dir_inner(fifo)", move || {
        scan_tex_sources_dir_inner(&wd_path, 1024 * 1024)
    })
    .expect("scan succeeds");
    assert_eq!(scanned_tex.len(), 1);
    assert_eq!(scanned_tex[0].0, "main.tex");

    // find_compile_root_in_dir ignores symlink-only root.
    let sym_only = outer.path().join("sym_only");
    std::fs::create_dir(&sym_only).expect("mkdir sym_only");
    std::os::unix::fs::symlink(&main_tex, sym_only.join("main.tex")).expect("symlink main");
    let found = find_compile_root_in_dir(&sym_only.to_string_lossy()).expect("find_compile_root");
    assert_eq!(found["found"], false);

    // read_pdf_mediabox_pt rejects symlink and FIFO PDF without blocking.
    let real_pdf = outer.path().join("fig.pdf");
    std::fs::write(&real_pdf, b"%PDF-1.4\n/MediaBox [0 0 200 100]\n%%EOF\n")
        .expect("write fig.pdf");
    assert_eq!(read_pdf_mediabox_pt(&real_pdf), Some((200.0, 100.0)));
    let link_pdf = wd.join("fig_link.pdf");
    std::os::unix::fs::symlink(&real_pdf, &link_pdf).expect("symlink fig.pdf");
    assert_eq!(read_pdf_mediabox_pt(&link_pdf), None);
    let fifo_pdf = wd.join("fig_fifo.pdf");
    mkfifo(&fifo_pdf);
    let fifo_pdf_clone = fifo_pdf.clone();
    assert_eq!(
        finish_within("read_pdf_mediabox_pt(fifo)", move || {
            read_pdf_mediabox_pt(&fifo_pdf_clone)
        }),
        None
    );
}

#[test]
#[ignore = "opt-in read-only check when TOFU_PAPER_BBOX_PDF is set"]
fn inspect_local_pdf_layout() {
    let pdf = std::env::var("TOFU_PAPER_BBOX_PDF").expect("TOFU_PAPER_BBOX_PDF");
    let out = std::process::Command::new("pdftotext")
        .args(["-bbox-layout", &pdf, "-"])
        .output()
        .expect("pdftotext");
    let xml = String::from_utf8_lossy(&out.stdout);
    let rows = audit_pdf_layout_from_bbox_xml(&xml);
    eprintln!("PDF LAYOUT {} -> {} findings:", pdf, rows.len());
    for r in &rows {
        eprintln!("  - {}", r);
    }
}

#[cfg(unix)]
#[test]
fn graphics_resolvable_enforces_workspace_root_confinement() {
    use std::os::unix::fs::symlink;

    let outer = tempfile::tempdir().expect("outer");
    let root = outer.path().join("workspace");
    let sub = root.join("paper");
    let figs = root.join("figs");
    std::fs::create_dir_all(&sub).expect("mkdir sub");
    std::fs::create_dir_all(&figs).expect("mkdir figs");

    let secret = outer.path().join("secret.pdf");
    std::fs::write(&secret, b"%PDF-1.4\n%%EOF\n").expect("write secret");
    let inside_fig = figs.join("plot.pdf");
    std::fs::write(&inside_fig, b"%PDF-1.4\n%%EOF\n").expect("write plot");
    let symlink_fig = figs.join("escape.pdf");
    symlink(&secret, &symlink_fig).expect("symlink escape");

    let canon_root = std::fs::canonicalize(&root).expect("canon root");
    let canon_sub = std::fs::canonicalize(&sub).expect("canon sub");
    let dirs = vec![canon_sub, canon_root.clone()];

    // Legitimate in-workspace relative path works.
    assert!(graphics_resolvable(&canon_root, &dirs, "../figs/plot"));
    assert!(graphics_resolvable(&canon_root, &dirs, "figs/plot.pdf"));

    // Absolute path, parent traversal outside root, and symlink escaping root must all fail closed.
    assert!(
        !graphics_resolvable(&canon_root, &dirs, secret.to_str().unwrap()),
        "absolute path outside root must be rejected"
    );
    assert!(
        !graphics_resolvable(&canon_root, &dirs, "../../secret.pdf"),
        "relative escape outside root must be rejected"
    );
    assert!(
        !graphics_resolvable(&canon_root, &dirs, "../secret"),
        "traversal out of root must be rejected"
    );
    assert!(
        !graphics_resolvable(&canon_root, &dirs, "figs/escape.pdf"),
        "symlink pointing outside root must be rejected"
    );
}
