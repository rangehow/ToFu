use super::*;

#[test]
fn latex_syntax_audit_catches_bare_percent_underscore_and_column_mismatch() {
    let bad =
        "Accuracy jumped 12.5% on raw_task.\n\\begin{tabular}{lcc}\nA & B \\\\\n\\end{tabular}";
    let errs = latex_syntax_audit("experiments", bad, true);
    assert!(
        errs.iter().any(|e| e.contains("unescaped \"%\"")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("unescaped \"_\"")),
        "{errs:?}"
    );
    assert!(
        errs.iter().any(|e| e.contains("declares 3 columns")),
        "{errs:?}"
    );

    let good = r"Accuracy jumped 12.5\% on \texttt{raw_task} with $x_i > 0$.
\begin{tabular}{lp{0.17\linewidth}c}
\toprule
Method & Notes & Acc \\
\midrule
Ours & Stable & 91.2 \\
\bottomrule
\end{tabular}";
    let ok = latex_syntax_audit("experiments", good, true);
    assert!(ok.is_empty(), "unexpected errors: {ok:?}");
}

#[test]
fn grouped_cross_references_report_only_the_missing_member() {
    let mut sections = serde_json::Map::new();
    sections.insert(
        "tables".into(),
        json!(r"\label{tab:a}\label{tab:b}\label{sec:a,b}"),
    );
    sections.insert("main".into(), json!(r"\cref{tab:a, tab:b} \ref{sec:a,b}"));

    assert_eq!(
        promise_table_ablation_audit(&sections, &[])["warnings"],
        json!([])
    );
    sections.insert("main".into(), json!(r"\Cref* {tab:b, tab:lost, tab:a}"));
    let warnings = promise_table_ablation_audit(&sections, &[])["warnings"].clone();
    let message = warnings[0].as_str().unwrap();
    assert!(message.contains("tab:lost") && !message.contains("tab:b"));
}

#[test]
fn promise_table_ablation_audit_checks_required_arms_and_placeholders() {
    let mut secs = serde_json::Map::new();
    secs.insert(
        "experiments".into(),
        json!(r"We compare Base and Ours\_Full on MMLU. See \ref{tab:main}."),
    );
    let res = promise_table_ablation_audit(
        &secs,
        &["Base".into(), "Ours_Full".into(), "No_Regularizer".into()],
    );
    assert_eq!(res["passed"], false);
    assert_eq!(res["missing_arms"], json!(["No_Regularizer"]));
}

#[test]
fn review_loop_convergence_routes_strictly_on_monotonic_badness() {
    let r1 = json!({
        "decision": "borderline_reject",
        "overall": 5,
        "mean_overall": 5.3,
        "mean_scores": {"novelty": 6.0, "soundness": 5.5, "clarity": 6.5, "evidence": 5.0},
        "area_chair": {"meta": {"fatal_flaws": ["Missing ablation of key regularizer"], "revision_plan": [{"section": "experiments", "action": "Add ablation", "priority": "high"}]}}
    });
    let step1 = review_loop_convergence(&[], &r1);
    assert_eq!(step1["status"], "revise_and_rerun");

    let r2 = json!({
        "decision": "accept",
        "overall": 8,
        "mean_overall": 7.7,
        "mean_scores": {"novelty": 8.0, "soundness": 7.8, "clarity": 8.0, "evidence": 7.5},
        "area_chair": {"meta": {"fatal_flaws": [], "revision_plan": []}}
    });
    let step2 = review_loop_convergence(&[r1], &r2);
    assert_eq!(step2["status"], "ccfa_accept_reached");
    assert_eq!(step2["accepted"], true);

    // When round 2 fails to strictly improve over round 1, convergence halts as `stalled_keep_best`.
    let r1_again = json!({
        "decision": "borderline_reject",
        "overall": 5,
        "mean_overall": 5.3,
        "mean_scores": {"novelty": 6.0, "soundness": 5.5, "clarity": 6.5, "evidence": 5.0},
        "area_chair": {"meta": {"fatal_flaws": ["Missing ablation"], "revision_plan": []}}
    });
    let stalled = review_loop_convergence(std::slice::from_ref(&r1_again), &r1_again);
    assert_eq!(stalled["status"], "stalled_keep_best");
    assert_eq!(stalled["strictly_improved"], false);
    assert_eq!(stalled["accepted"], false);
    assert_eq!(stalled["round"], 2);
}

#[test]
fn acl_review_numbers_belong_in_both_outer_margins() {
    let xml = r#"<doc><page width="600" height="810">
    <line><word xMin="10" yMin="80" xMax="26" yMax="90">001</word></line>
    <line><word xMin="575" yMin="100" xMax="590" yMax="110">045</word></line>
    <line><word xMin="525" yMin="120" xMax="570" yMax="130">1000</word></line>
    </page></doc>"#;
    for (is_acl_review, expected) in [(true, 1), (false, 3)] {
        let report = audit_pdf_visual_geometry(
            xml,
            PdfVisualMode::ManuscriptPage {
                two_column: true,
                margin_left_pt: 65.,
                margin_right_pt: 65.,
                is_acl_review,
            },
        );
        assert_eq!(
            report["margin_overflows"].as_array().unwrap().len(),
            expected,
            "{report}"
        );
    }
}

#[test]
fn pdf_visual_geometry_audit_detects_text_overlaps_tiny_fonts_and_margin_overflow() {
    // Synthetic pdftotext -bbox-layout XML containing two colliding words ("75" and "QA")
    // plus a tiny over-shrunk word (height 3.8pt) and a right-margin overflow word!
    let xml = r#"<!DOCTYPE html><html><body><doc>
  <page width="595.28" height="841.89">
<flow>
  <block xMin="100.0" yMin="100.0" xMax="140.0" yMax="110.0">
    <line xMin="100.0" yMin="100.0" xMax="140.0" yMax="110.0">
      <word xMin="100.0" yMin="100.0" xMax="125.0" yMax="110.0">SpecFold</word>
    </line>
  </block>
  <block xMin="110.0" yMin="102.0" xMax="135.0" yMax="112.0">
    <line xMin="110.0" yMin="102.0" xMax="135.0" yMax="112.0">
      <word xMin="110.0" yMin="102.0" xMax="135.0" yMax="112.0">64K</word>
    </line>
  </block>
  <block xMin="120.0" yMin="200.0" xMax="150.0" yMax="203.8">
    <line xMin="120.0" yMin="200.0" xMax="150.0" yMax="203.8">
      <word xMin="120.0" yMin="200.0" xMax="150.0" yMax="203.8">tinyLabel</word>
    </line>
  </block>
  <block xMin="540.0" yMin="300.0" xMax="585.0" yMax="310.0">
    <line xMin="540.0" yMin="300.0" xMax="585.0" yMax="310.0">
      <word xMin="540.0" yMin="300.0" xMax="585.0" yMax="310.0">OverflowCell</word>
    </line>
  </block>
</flow>
  </page>
</doc></body></html>"#;
    let report = audit_pdf_visual_geometry(
        xml,
        PdfVisualMode::ManuscriptPage {
            two_column: true,
            margin_left_pt: 65.0,
            margin_right_pt: 65.0,
            is_acl_review: false,
        },
    );
    assert_eq!(report["passed"], false, "{report}");
    assert!(
        report["total_text_overlaps"].as_u64().unwrap_or(0) >= 1,
        "must detect colliding SpecFold/64K boxes: {report}"
    );
    assert!(
        report["margin_overflows"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "must detect OverflowCell in right margin: {report}"
    );
    assert!(
        report["tiny_font_words"]
            .as_array()
            .is_some_and(|a| !a.is_empty()),
        "must detect tiny 3.8pt rendered word: {report}"
    );
    let blocking: Vec<&str> = report["blocking_errors"]
        .as_array()
        .expect("blocking_errors array")
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        blocking.iter().any(|e| e.starts_with("[text_overlap]")),
        "expected [text_overlap] in blocking_errors: {blocking:?}"
    );
    assert!(
        blocking.iter().any(|e| e.starts_with("[margin_overflow]")),
        "expected [margin_overflow] in blocking_errors: {blocking:?}"
    );
    assert!(
        blocking.iter().any(|e| e.starts_with("[tiny_font]")),
        "expected [tiny_font] in blocking_errors: {blocking:?}"
    );
}

#[test]
fn audit_pdf_visual_geometry_blocking_errors_match_passed_predicate() {
    let mode = PdfVisualMode::ManuscriptPage {
        two_column: false,
        margin_left_pt: 50.0,
        margin_right_pt: 50.0,
        is_acl_review: false,
    };

    // Clean single page passes with empty blocking_errors.
    let clean = r#"<doc><page width="612" height="792">
      <line><word xMin="60" yMin="100" xMax="120" yMax="110">Clean</word></line>
    </page></doc>"#;
    let clean_report = audit_pdf_visual_geometry(clean, mode);
    assert_eq!(clean_report["passed"], true, "{clean_report}");
    assert_eq!(clean_report["blocking_errors"], json!([]));

    // Single-cause text overlap.
    let overlap = r#"<doc><page width="612" height="792">
      <line><word xMin="100" yMin="100" xMax="140" yMax="110">Alpha</word></line>
      <line><word xMin="110" yMin="102" xMax="150" yMax="112">Beta</word></line>
    </page></doc>"#;
    let overlap_report = audit_pdf_visual_geometry(overlap, mode);
    assert_eq!(overlap_report["passed"], false);
    assert_eq!(
        overlap_report["blocking_errors"].as_array().unwrap().len(),
        1
    );
    assert!(overlap_report["blocking_errors"][0]
        .as_str()
        .unwrap()
        .starts_with("[text_overlap]"));

    // Single-cause margin overflow.
    let margin = r#"<doc><page width="612" height="792">
      <line><word xMin="540" yMin="100" xMax="590" yMax="110">WideToken</word></line>
    </page></doc>"#;
    let margin_report = audit_pdf_visual_geometry(margin, mode);
    assert_eq!(margin_report["passed"], false);
    assert_eq!(
        margin_report["blocking_errors"].as_array().unwrap().len(),
        1
    );
    assert!(margin_report["blocking_errors"][0]
        .as_str()
        .unwrap()
        .starts_with("[margin_overflow]"));

    // Single-cause tiny font.
    let tiny = r#"<doc><page width="612" height="792">
      <line><word xMin="100" yMin="100" xMax="140" yMax="103.5">MicroText</word></line>
    </page></doc>"#;
    let tiny_report = audit_pdf_visual_geometry(tiny, mode);
    assert_eq!(tiny_report["passed"], false);
    assert_eq!(tiny_report["blocking_errors"].as_array().unwrap().len(), 1);
    assert!(tiny_report["blocking_errors"][0]
        .as_str()
        .unwrap()
        .starts_with("[tiny_font]"));

    // Layout finding with severity == "error" (deferred_body_figures) with zero overlaps/margins/tiny words.
    let mut deferred_xml = String::from("<doc>\n<page width=\"612\" height=\"792\">\n");
    for i in 0..45 {
        let y = 70.0 + (i as f64) * 14.0;
        deferred_xml.push_str(&format!(
            "<line>\n<word xMin=\"60\" yMin=\"{y}\" xMax=\"120\" yMax=\"{y2}\">Normal</word>\n</line>\n",
            y2 = y + 9.0
        ));
    }
    deferred_xml.push_str(
        "<line>\n<word xMin=\"60\" yMin=\"710\" xMax=\"130\" yMax=\"720\">References</word>\n</line>\n</page>\n",
    );
    deferred_xml.push_str("<page width=\"612\" height=\"792\">\n");
    deferred_xml.push_str(
        "<line>\n<word xMin=\"60\" yMin=\"700\" xMax=\"95\" yMax=\"710\">Figure</word>\n<word xMin=\"100\" yMin=\"700\" xMax=\"110\" yMax=\"710\">1.</word>\n<word xMin=\"115\" yMin=\"700\" xMax=\"300\" yMax=\"710\">Deferred</word>\n</line>\n</page>\n</doc>",
    );
    let deferred_report = audit_pdf_visual_geometry(&deferred_xml, mode);
    assert_eq!(deferred_report["passed"], false, "{deferred_report}");
    assert_eq!(deferred_report["total_text_overlaps"], 0);
    assert_eq!(deferred_report["margin_overflows"], json!([]));
    assert_eq!(deferred_report["tiny_font_words"], json!([]));
    let deferred_blocking: Vec<&str> = deferred_report["blocking_errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        deferred_blocking
            .iter()
            .any(|e| e.starts_with("[deferred_body_figures]")),
        "expected [deferred_body_figures] in blocking_errors: {deferred_blocking:?}"
    );
}

#[test]
fn review_source_matches_labels_to_the_enclosing_table_only() {
    let tab = r"\begin{tabular}{lr}\toprule A&B\\\bottomrule\end{tabular}";
    let tables =
        ["one.tex", "two.tex", "three.tex", "four.tex"].map(|s| (s.to_owned(), tab.to_owned()));
    let main = r"\begin{table*}\input{./tables/one}\caption{A.}\label{tab:a}\end{table*}
        \begin{table}\input{tables/two.tex}% \label{tab:invisible}
        \end{table}
        \begin{figure}\input{tables/three}\label{fig:f}\end{figure}
        \begin{table}\input{tables/four.tex}\label{tab:b}\end{table}
        \begin{table}\input{tables/four}\end{table}";
    let audit = booktabs_table_quality_audit_in_project(&tables, [main]);
    let findings = audit["warnings"].to_string();
    assert!(!findings.contains("one.tex"), "{findings}");
    for name in ["two.tex", "three.tex", "four.tex"] {
        assert!(findings.contains(name), "{findings}");
    }
}

#[test]
fn parse_mutool_svg_graphics_extracts_image_path_rect_bboxes() {
    let svg = r#"<svg width="200pt" height="100pt" viewBox="0 0 200 100">
  <image x="10" y="20" width="50" height="30" />
  <rect x="70" y="10" width="20" height="40" />
  <path d="M 120 10 L 180 10 L 180 50 L 120 50 Z" />
</svg>"#;
    let pages = parse_mutool_svg_graphics(svg).expect("parse svg");
    assert_eq!(pages.len(), 1);
    assert_eq!(pages[0].page, 1);
    assert_eq!(pages[0].graphics.len(), 3);
    let kinds: Vec<&str> = pages[0].graphics.iter().map(|g| g.kind.as_str()).collect();
    assert!(kinds.contains(&"image"));
    assert!(kinds.contains(&"rect"));
    assert!(kinds.contains(&"path"));
    let img = pages[0]
        .graphics
        .iter()
        .find(|g| g.kind == "image")
        .unwrap();
    assert!((img.x_min - 10.0).abs() < 0.01);
    assert!((img.y_max - 50.0).abs() < 0.01);
    let path = pages[0].graphics.iter().find(|g| g.kind == "path").unwrap();
    assert!((path.x_min - 120.0).abs() < 0.01);
    assert!((path.x_max - 180.0).abs() < 0.01);
}

#[test]
fn reader_first_bracket_uses_stroke_not_empty_interior() {
    let xml = r#"<doc><page width="200" height="100"><line><word xMin="20" yMin="30" xMax="34" yMax="40">6.3</word></line></page></doc>"#;
    for (x, passes) in [(32, false), (36, true)] {
        let svg = format!(
            r##"<svg width="200pt" height="100pt"><defs><path id="font_1_1" d="M0 0 H1.4 V1 H0 Z"/></defs><use data-text="6.3" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 20 40)"/><path fill="none" stroke="red" transform="matrix(1 0 0 1 10 0)" d="M10 29 H{} V80 H10"/></svg>"##,
            x - 10
        );
        let pages = parse_mutool_svg_graphics(&svg).unwrap();
        let report = audit_pdf_graphic_overlaps(xml, &pages);
        assert_eq!(report["passed"], passes, "{report}");
    }
}

#[test]
fn reader_first_unit_belongs_in_header_not_every_estimate() {
    let tex = r"\begin{tabular}{lcccc}\toprule Method & EM & F1 & Cost & Latency \\ \midrule
A & 13.3 & 13.5 & 0.56 & $1.56\pm0.14$s \\
B & 20.7 & 22.8 & 0.76 & $2.55\pm0.21$s \\ \bottomrule\end{tabular}";
    for (source, passes) in [
        (tex.to_owned(), false),
        (
            tex.replace("$s", "$").replace("Latency", "Latency (s)"),
            true,
        ),
    ] {
        let report = booktabs_table_quality_audit(&[("results.tex".into(), source)]);
        assert_eq!(report["passed"], passes, "{report}");
    }
}

#[test]
fn audit_pdf_graphic_overlaps_detects_graphic_text_overlap_as_blocking_error() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="30" xMax="60" yMax="40">Hello</word></line>
</page></doc>"#;
    let svg = r##"<svg width="200pt" height="100pt"><defs><path id="font_1_1" d="M0 0 H0.8 V1 H0 Z"/></defs><use data-text="Hello" xlink:href="#font_1_1" transform="matrix(15 0 0 -10 20 40)"/><image x="10" y="20" width="80" height="30" /></svg>"##;
    let pages = parse_mutool_svg_graphics(svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    let errs: Vec<&str> = report["blocking_errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        errs.iter()
            .any(|e| e.starts_with("[graphic_text_overlaps]")),
        "{errs:?}"
    );
    let overlaps = report["graphic_text_overlaps"].as_array().unwrap();
    assert!(!overlaps.is_empty());
    assert_eq!(overlaps[0]["word"], "Hello");
}

#[test]
fn audit_pdf_graphic_overlaps_detects_graphic_graphic_overlap_as_blocking_error() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="150" yMin="80" xMax="170" yMax="90">FarAway</word></line>
</page></doc>"#;
    let svg = r#"<svg width="200pt" height="100pt">
  <rect x="10" y="10" width="60" height="40" />
  <image x="40" y="20" width="60" height="40" />
</svg>"#;
    let pages = parse_mutool_svg_graphics(svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    let errs: Vec<&str> = report["blocking_errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        errs.iter()
            .any(|e| e.starts_with("[graphic_graphic_overlaps]")),
        "{errs:?}"
    );
    assert!(!report["graphic_graphic_overlaps"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[test]
fn audit_pdf_graphic_overlaps_clean_separated_graphics_and_text_passes() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="10" yMin="10" xMax="40" yMax="20">Title</word></line>
  <line><word xMin="10" yMin="80" xMax="50" yMax="90">Caption</word></line>
</page></doc>"#;
    let svg = r##"<svg width="200pt" height="100pt">
  <defs><path id="font_1_1" d="M0 0 H0.8 V1 H0 Z"/></defs>
  <image x="20" y="30" width="60" height="30" />
  <rect x="120" y="30" width="50" height="30" />
  <use data-text="Title" xlink:href="#font_1_1" transform="matrix(6 0 0 -8 10 20)" />
  <use data-text="Caption" xlink:href="#font_1_1" transform="matrix(6 0 0 -8 10 90)" />
</svg>"##;
    let pages = parse_mutool_svg_graphics(svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], true, "{report}");
    assert_eq!(report["blocking_errors"], json!([]));
    assert_eq!(report["graphic_text_overlaps"], json!([]));
    assert_eq!(report["graphic_graphic_overlaps"], json!([]));
}

#[test]
fn parse_mutool_svg_ignores_defs_clippaths_white_backdrop_and_container_cards() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="22" yMin="25" xMax="68" yMax="36">Frozen</word></line>
</page></doc>"#;
    let svg = r##"<svg width="200pt" height="100pt">
  <defs>
<clipPath id="clip_1"><path d="M 0 0 H 200 V 100 H 0 Z" /></clipPath>
<g id="font_1"><path d="M 10 10 L 80 80 L 10 80 Z" /></g>
<path id="font_1_1" d="M0 0 H0.8 V1 H0 Z" />
  </defs>
  <path d="M 0 0 H 200 V 100 H 0 Z" fill="#ffffff" />
  <path d="M 15 18 H 90 V 44 H 15 Z" fill="#f0fdfa" />
  <path d="M 15 18 H 90 V 44 H 15 Z" fill="none" stroke="#14b8a6" />
  <use data-text="Frozen" xlink:href="#font_1_1" transform="matrix(8 0 0 -8 22 36)" />
</svg>"##;
    let pages = parse_mutool_svg_graphics(svg).expect("svg");
    assert_eq!(
        pages[0].graphics.len(),
        2,
        "backdrop fills stay measurable; hollow stroke frame is skipped"
    );
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], true, "{report}");
    assert_eq!(report["total_graphic_overlaps"], 0);
}

#[test]
fn parse_mutool_svg_clamps_clipped_bars_and_ignores_embox_leading_touch() {
    // Clipped Matplotlib bar drawn down to y=310 inside an axes clipPath ending at y=220
    // must not falsely overlap an x-axis tick label at y=230..240.
    let xml = r#"<doc><page width="300" height="320">
  <line><word xMin="50" yMin="230" xMax="85" yMax="240">C4L-Frz</word></line>
</page></doc>"#;
    let svg = r##"<svg width="300pt" height="320pt">
  <defs>
<clipPath id="clip_axes"><path d="M 40 20 H 280 V 220 H 40 Z" /></clipPath>
<path id="font_1_1" d="M0 0 H0.8 V1 H0 Z" />
  </defs>
  <g clip-path="url(#clip_axes)">
<path d="M 49 96 H 60 V 310 H 49 Z" fill="#1d4ed8" />
  </g>
  <use data-text="C4L-Frz" xlink:href="#font_1_1" transform="matrix(8 0 0 -8 50 240)" />
</svg>"##;
    let pages = parse_mutool_svg_graphics(svg).expect("svg");
    assert_eq!(pages[0].graphics.len(), 1);
    assert!((pages[0].graphics[0].y_max - 220.0).abs() < 0.01);
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], true, "{report}");

    // Consecutive lines with 15% OpenType em-box leading touch (1.5pt of 10pt) pass.
    let leading_xml = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="20" xMax="80" yMax="30">Monitors</word></line>
  <line><word xMin="20" yMin="28.5" xMax="80" yMax="38.5">coherence</word></line>
</page></doc>"#;
    let vis = audit_pdf_visual_geometry(
        leading_xml,
        PdfVisualMode::StandaloneFigure {
            target_width_cm: 16.0,
        },
    );
    assert_eq!(vis["total_text_overlaps"], 0, "{vis}");
}

#[test]
fn unverified_graphic_geometry_audit_is_blocking_and_not_green() {
    let report =
        unverified_graphic_geometry_audit("mutool draw -F svg failed to execute: No such file");
    assert_eq!(report["passed"], false);
    assert_eq!(report["unverified"], true);
    let errs = report["blocking_errors"].as_array().unwrap();
    assert_eq!(errs.len(), 1);
    assert!(errs[0]
        .as_str()
        .unwrap()
        .starts_with("[pdf_graphic_geometry_unverified]"));
    assert!(errs[0]
        .as_str()
        .unwrap()
        .contains("mutool draw -F svg failed to execute"));
}

#[test]
fn booktabs_table_and_figure_audits_flag_vertical_rules_inside_legends_and_dup_legend_names() {
    let bad_tab = r"\begin{table}[t]
\begin{tabular}{|l|c|c|c|c|c|}
\hline
A & B & C & D & E & F \\
\hline
\end{tabular}
\caption{Missing period}
\end{table}";
    let tab_audit = booktabs_table_quality_audit(&[("tab_bad.tex".into(), bad_tab.into())]);
    assert_eq!(tab_audit["passed"], false, "{tab_audit}");
    let tab_all = format!("{tab_audit}");
    assert!(
        tab_all.contains("vertical")
            && tab_all.contains("booktabs")
            && tab_all.contains("adjustbox"),
        "{tab_audit}"
    );

    let fig_a = "\\begin{tikzpicture}\n\\begin{axis}[xlabel={X}, ylabel={Y}, axis x line*=bottom, legend pos=north east, legend to name=sharedLeg]\n\\addplot[tofuPrimary] coordinates {(0,1)};\n\\end{axis}\n\\end{tikzpicture}";
    let fig_b = "\\begin{tikzpicture}\n\\begin{axis}[xlabel={X}, ylabel={Y}, axis x line*=bottom, legend to name=sharedLeg]\n\\addplot[tofuPrimary] coordinates {(0,1)};\n\\end{axis}\n\\end{tikzpicture}";
    let fig_audit = pgfplots_figure_quality_audit(&[
        ("fig_a.tex".into(), fig_a.into()),
        ("fig_b.tex".into(), fig_b.into()),
    ]);
    let fig_str = format!("{fig_audit}");
    assert!(
        fig_str.contains("legend pos") || fig_str.contains("occlud"),
        "{fig_audit}"
    );
    assert!(
        fig_str.contains("duplicate") && fig_str.contains("sharedLeg"),
        "{fig_audit}"
    );
}

#[test]
fn booktabs_table_audit_blocks_gratuitous_four_decimal_spam_and_allows_ties() {
    let dizzy_tab = r"\begin{table}[t]
\caption{Excessive four-decimal table.}
\label{tab:dizzy}
\begin{tabular}{lccc}
\toprule
Method & R@1 & F1 & Acc \\
\midrule
Baseline A & .3786 & .4119 & .6238 \\
Baseline B & .5310 & .5714 & .7048 \\
Ours       & .8357 & .8119 & .9143 \\
\bottomrule
\end{tabular}
\end{table}";
    let audit_bad = booktabs_table_quality_audit(&[("tab_dizzy.tex".into(), dizzy_tab.into())]);
    assert_eq!(audit_bad["passed"], false, "{audit_bad}");
    assert!(
        format!("{audit_bad}").contains("table_excessive_decimal_precision"),
        "{audit_bad}"
    );

    let clean_tab = r"\begin{table}[t]
\caption{Clean two-decimal table.}
\label{tab:clean}
\begin{tabular}{lccc}
\toprule
Method & R@1 & F1 & Acc \\
\midrule
Baseline A & .38 & .41 & .62 \\
Baseline B & .53 & .57 & .70 \\
Ours       & .84 & .81 & .91 \\
\bottomrule
\end{tabular}
\end{table}";
    let audit_ok = booktabs_table_quality_audit(&[("tab_clean.tex".into(), clean_tab.into())]);
    assert_eq!(audit_ok["passed"], true, "{audit_ok}");

    // Genuine 2-decimal tie-breaker (.9442 vs .9418) + tiny values (.0019 vs .0020) are allowed.
    let tie_tab = r"\begin{table}[t]
\caption{Justified precision for ties and tiny values.}
\label{tab:tie}
\begin{tabular}{lcc}
\toprule
Method & Drift & Score \\
\midrule
A & .0019 & .9418 \\
B & .0020 & .9442 \\
C & .0070 & .9431 \\
\bottomrule
\end{tabular}
\end{table}";
    let audit_tie = booktabs_table_quality_audit(&[("tab_tie.tex".into(), tie_tab.into())]);
    assert_eq!(audit_tie["passed"], true, "{audit_tie}");
}

#[test]
fn stroke_audit_uses_visible_ink_width_paint_order_clip_and_non_numeric_labels() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="30" xMax="34" yMax="40">Note</word></line>
</page></doc>"#;
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1.4 V1 H0 Z"/></defs>"#;
    let note =
        r##"<use data-text="Note" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 20 40)"/>"##;
    // Horizontal non-numeric stroke crossing the label ink is detected.
    let h_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 0 35 H 80" fill="none" stroke="#111" stroke-width="0.4"/>{note}</svg>"##
    );
    let pages = parse_mutool_svg_graphics(&h_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    assert!(
        report["graphic_text_overlaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|it| it["word"] == "Note" && it["graphic_kind"] == "horizontal_stroke"),
        "{report}"
    );

    // Vertical stroke crossing the label is detected as well.
    let v_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 27 0 V 80" fill="none" stroke="#111" stroke-width="0.4"/>{note}</svg>"##
    );
    let pages = parse_mutool_svg_graphics(&v_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    assert!(report["graphic_text_overlaps"]
        .as_array()
        .unwrap()
        .iter()
        .any(|it| it["word"] == "Note" && it["graphic_kind"] == "vertical_stroke"));

    // A later opaque white patch painted after the stroke but BEFORE the label hides the stroke's
    // ink, so no visible stroke/text collision remains.
    let masked_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 27 0 V 80" fill="none" stroke="#111" stroke-width="0.4"/><path d="M 10 20 H 60 V 60 H 10 Z" fill="#ffffff"/>{note}</svg>"##
    );
    let pages = parse_mutool_svg_graphics(&masked_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert!(
        !report["graphic_text_overlaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|it| it["word"] == "Note" && it["graphic_kind"] == "vertical_stroke"),
        "white backing patch painted after stroke must hide its visible ink: {report}"
    );

    // Clip the stroke away from the label: visible stroke ink no longer reaches the glyph.
    let clipped_svg = r##"<svg width="200pt" height="100pt"><defs><clipPath id="clip_l"><path d="M 0 0 H 10 V 80 H 0 Z"/></clipPath><path id="font_1_1" d="M0 0 H1.4 V1 H0 Z"/></defs><g clip-path="url(#clip_l)"><path d="M 27 0 V 80" fill="none" stroke="#111" stroke-width="0.4"/></g><use data-text="Note" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 20 40)"/></svg>"##.to_string();
    let pages = parse_mutool_svg_graphics(&clipped_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(
        report["passed"], true,
        "clipped-away stroke must not collide: {report}"
    );

    // Line width matters: a wide stroke whose centerline misses the glyph still covers its ink
    // (and its centroid), so it is detected.
    let wide_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 36 0 V 80" fill="none" stroke="#111" stroke-width="20"/>{note}</svg>"##
    );
    let pages = parse_mutool_svg_graphics(&wide_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(
        report["passed"], false,
        "wide stroke covers glyph ink: {report}"
    );
}

#[test]
fn text_text_tiny_ink_overlap_is_blocking_but_positive_gap_is_near_neighbor() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="10" yMin="30" xMax="20" yMax="40">AB</word><word xMin="20" yMin="30" xMax="30" yMax="40">CD</word></line>
</page></doc>"#;
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>"#;
    let ws = r##"<use data-text=" " xlink:href="#font_1_1" transform="matrix(1 0 0 -1 100 90)"/>"##;
    // 0.02pt x 10pt = 0.2pt^2 overlap (< old 0.5 threshold): must be blocking.
    let overlap_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<use data-text="AB" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 10 40)"/>{ws}<use data-text="CD" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 19.98 40)"/></svg>"##
    );
    let pages = parse_mutool_svg_graphics(&overlap_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    let tt = report["text_text_overlaps"].as_array().unwrap();
    assert_eq!(tt.len(), 1, "{report}");
    let area = tt[0]["overlap_area_pt2"].as_f64().unwrap();
    assert!(area > 0.0 && area < 0.5, "area={area} report={report}");

    // 0.072pt positive gap: near-neighbor, not an overlap.
    let gap_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<use data-text="AB" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 10 40)"/>{ws}<use data-text="CD" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 20.072 40)"/></svg>"##
    );
    let pages = parse_mutool_svg_graphics(&gap_svg).expect("svg");
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(
        report["passed"], true,
        "positive gap must not collide: {report}"
    );
    assert_eq!(report["text_text_overlaps"], json!([]));
}

#[test]
fn strip_verb_spans_handles_non_ascii_delimiters_without_panicking() {
    for sample in [
        r"Use \verb§raw_under_score§ in prose.",
        "Use \\verb\u{201c}foo_bar\u{201c} in prose.",
        "Use \\verb中raw_var_name中 and \\verb*§a_b§ cleanly.",
        "Unclosed \\verb§raw_text",
    ] {
        let stripped = strip_verb_spans(sample);
        if !sample.starts_with("Unclosed") {
            assert!(
                !stripped.contains("raw_"),
                "verb span not stripped for {sample:?}: {stripped:?}"
            );
            let errs = latex_syntax_audit("method", sample, true);
            assert!(
                errs.is_empty(),
                "unexpected syntax errors for {sample:?}: {errs:?}"
            );
        }
    }
}

#[test]
fn booktabs_table_audit_does_not_truncate_rows_on_escaped_percent() {
    // Cells after `12.5\%` carry gratuitous 4-decimal numbers and must still be audited,
    // whereas `\\%` starts a real LaTeX comment that must be stripped.
    let tex = r"\begin{tabular}{lccc}
\toprule
Method & Delta & ScoreA & ScoreB \\
\midrule
Base & 12.5\% & 0.8123 & 0.7234 \\% comment 0.9999 / 0.8888
Ours & 14.2\% & 0.8567 & 0.7891 \\% comment 0.1111 / 0.2222
\bottomrule
\end{tabular}";
    let report = booktabs_table_quality_audit(&[("t1".into(), tex.into())]);
    let errs = report["errors"].as_array().unwrap();
    assert!(
        errs.iter().any(|e| e
            .as_str()
            .unwrap_or("")
            .contains("table_excessive_decimal_precision")),
        "expected decimal-precision audit to inspect cells after escaped \\%: {report}"
    );
    assert!(
        !errs
            .iter()
            .any(|e| e.as_str().unwrap_or("").contains("table_slash_cramming")),
        "comment after \\\\% must be stripped: {report}"
    );
}

#[test]
fn stroked_rect_with_fill_none_participates_in_occlusion_checks() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="10" yMin="30" xMax="30" yMax="40">Label</word></line>
</page></doc>"#;
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>"#;
    let label =
        r##"<use data-text="Label" xlink:href="#font_1_1" transform="matrix(20 0 0 -10 10 40)"/>"##;
    // Left vertical edge of `<rect fill="none" stroke="#000" stroke-width="2"/>` at x=20 crosses Label [10,30]x[30,40].
    let svg = format!(
        r##"<svg width="200pt" height="100pt">{font}{label}<rect x="20" y="10" width="80" height="60" fill="none" stroke="#000000" stroke-width="2"/></svg>"##
    );
    let pages = parse_mutool_svg_graphics(&svg).expect("parse svg");
    assert_eq!(
        pages[0].strokes.len(),
        4,
        "all 4 sides of stroked rect should be extracted: {:?}",
        pages[0].strokes
    );
    let report = audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(
        report["passed"], false,
        "stroked <rect fill=\"none\"/> crossing text must fail occlusion audit: {report}"
    );
    assert!(
        !report["graphic_text_overlaps"]
            .as_array()
            .unwrap()
            .is_empty(),
        "{report}"
    );
}

#[test]
fn parse_mutool_svg_graphics_handles_nested_svg_without_truncation() {
    let svg = r##"<svg width="200pt" height="100pt">
  <defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>
  <svg x="10" y="10" width="80pt" height="40pt">
    <rect x="0" y="0" width="20" height="10" fill="#2563eb"/>
  </svg>
  <rect x="120" y="20" width="30" height="15" fill="#dc2626"/>
</svg>"##;
    let pages = parse_mutool_svg_graphics(svg).expect("parse nested svg");
    assert_eq!(pages.len(), 1);
    assert!(
        pages[0].unverified_reason.is_none(),
        "nested svg must parse cleanly: {:?}",
        pages[0].unverified_reason
    );
    assert_eq!(
        pages[0].graphics.len(),
        2,
        "both inner nested-svg rect and trailing outer rect must be parsed: {:?}",
        pages[0].graphics
    );
    // Inner rect translated by nested <svg x="10" y="10">.
    assert!((pages[0].graphics[0].x_min - 10.0).abs() < 1e-6);
    assert!((pages[0].graphics[0].y_min - 10.0).abs() < 1e-6);
    // Trailing rect after inner </svg> must not be truncated away.
    assert!((pages[0].graphics[1].x_min - 120.0).abs() < 1e-6);
}

#[test]
fn audit_pdf_visual_geometry_reports_true_total_text_overlaps_past_display_cap() {
    let mut xml = String::from(r#"<doc><page width="612" height="792">"#);
    // Emit 30 distinct colliding word pairs (> 24 display sample limit).
    for i in 0..30 {
        let y0 = 80.0 + (i as f64) * 20.0;
        let y1 = y0 + 12.0;
        xml.push_str(&format!(
            r#"<line><word xMin="100" yMin="{y0}" xMax="140" yMax="{y1}">A{i}</word></line>"#
        ));
        xml.push_str(&format!(
            r#"<line><word xMin="105" yMin="{y0}" xMax="145" yMax="{y1}">B{i}</word></line>"#
        ));
    }
    xml.push_str("</page></doc>");
    let report = audit_pdf_visual_geometry(
        &xml,
        PdfVisualMode::ManuscriptPage {
            two_column: false,
            margin_left_pt: 50.0,
            margin_right_pt: 50.0,
            is_acl_review: false,
        },
    );
    assert_eq!(report["passed"], false);
    assert_eq!(report["total_text_overlaps"], 30, "{report}");
    assert_eq!(report["text_overlaps"].as_array().unwrap().len(), 24);
}

#[test]
fn table_previous_work_requires_a_printed_cite_in_the_same_tex_row() {
    let tex = r"\caption{Comparison \cite{caption}.}
\begin{tabularx}{\linewidth}{Xr}
\toprule Method & Score \\ \midrule
Prior Method (ACL~2023) & 42% \cite{comment}
\\ Beta (EMNLP'24) & \citep[see][p. 2]{beta} 43 \\
Gamma & NeurIPS 2022 \nocite{gamma} \tabularnewline
Delta (ICLR’23) & \cite{} \\ Epsilon (CVPR 2020)
& \textcite{epsilon} \\
\bottomrule\end{tabularx}";
    let audit = booktabs_table_quality_audit(&[("inline".into(), tex.into())]);
    let missing = table_missing_citations(&audit);
    assert_eq!(missing.len(), 3, "{audit}");
    for stamp in ["ACL~2023", "NeurIPS 2022", "ICLR’23"] {
        assert!(missing.iter().any(|msg| msg.contains(stamp)), "{audit}");
    }
}

fn table_missing_citations(audit: &Value) -> Vec<&str> {
    audit["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .filter(|msg| msg.contains("[table_missing_row_citation]"))
        .collect()
}

#[test]
fn table_citation_field_renders_a_key_but_free_text_is_not_a_cite() {
    use tofu_research::research::figures::{render_booktabs_table_tex, TableSpec};
    let spec: TableSpec = serde_json::from_value(json!({
        "caption":"Comparison.", "columns":["Score"], "rows":[
            {"method":"Alpha (ICML 2022)", "citation":"alpha22", "cells":[1]},
            {"method":"Beta", "citation":"ECCV 2024", "cells":[2]},
            {"method":"Gamma (ACL 2024)", "is_ours":true, "cells":[3]}
        ]
    }))
    .unwrap();
    let tex = render_booktabs_table_tex(&spec);
    let audit = booktabs_table_quality_audit(&[("generated.tex".into(), tex)]);
    let missing = table_missing_citations(&audit);
    assert_eq!(missing.len(), 1, "{audit}");
    assert!(missing[0].contains("ECCV 2024"));
}

#[test]
fn table_row_citation_ignores_headings_versions_and_own_results() {
    let tex = r"\begin{tabular*}{\linewidth}{lrr}
\toprule Method & ACL 2023 & ACL 2024 \\
\multicolumn{3}{c}{ICML 2023} \\
% Old (ICLR 2021) & 4 & 5 \\
BERT (2019) & 1 & 2 \\
CoNLL-2003 & 3 & 4 \\
WMT 2020 & 3 & 4 \\
Ours (ACL 2025) & 4 & 5 \\
\bottomrule\end{tabular*}";
    let audit = booktabs_table_quality_audit(&[("table.tex".into(), tex.into())]);
    assert!(table_missing_citations(&audit).is_empty(), "{audit}");
}
