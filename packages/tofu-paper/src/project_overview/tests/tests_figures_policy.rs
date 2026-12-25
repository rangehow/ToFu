use super::*;
use tofu_research::research::figure_depth_audit::{FigureRole, PanelAlignment};
use tofu_research::research::figures::PalettePreset;

const BROKEN_SIBLING_BODY: &str = r#"
\label{sec:dup}
\label{sec:dup}
\begin{figure}\includegraphics{figures/missing_sibling_figure.pdf}\caption{Broken.}\label{fig:missing}\end{figure}
\todo{broken sibling copy must not contribute}
"#;

fn broken_copy_tex() -> String {
    CLEAN_ICML_TEX.replace("\\end{document}", "").to_owned()
        + BROKEN_SIBLING_BODY
        + "\\end{document}\n"
}

#[test]
fn declared_green_entry_stays_green_with_bad_sibling_and_mirror_copies() {
    let tmp = TempDir::new().expect("tempdir");
    let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"paper/acl2027/main.tex"}"#;
    write_paper_fixture(tmp.path(), ".tofu_paper_meta.json", meta);
    write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", CLEAN_ICML_TEX);
    write_paper_fixture(tmp.path(), "paper/acl2027/refs.bib", "");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let base = analyze_paper_project(&test_overview_input("declared-base", &canon));
    let base_ms = base
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper/acl2027/main.tex"))
        .expect("declared manuscript");
    assert_eq!(base_ms.submission_readiness.verdict, "green");
    assert_eq!(base_ms.check_health.open_blocker_count, 0);
    assert_eq!(base_ms.check_health.warning_count, 0);
    assert_eq!(
        base.primary_manuscript_id.as_deref(),
        Some(base_ms.id.as_str())
    );

    let broken = broken_copy_tex();
    write_paper_fixture(tmp.path(), "paper/main.tex", &broken);
    write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(4));
    write_paper_fixture(tmp.path(), "paper/anonymous_submission/main.tex", &broken);
    write_paper_fixture(
        tmp.path(),
        "paper/anonymous_submission/appendix.tex",
        "\\label{sec:dup}\n\\label{app:dup}\n\\label{app:dup}\n",
    );
    write_paper_fixture(tmp.path(), "paper/legacy/main.tex", &broken);
    write_paper_fixture(
        tmp.path(),
        "paper/acl2027/sections/orphan_copy.tex",
        "\\label{sec:dup}\n\\label{sec:orphan}\n\\label{sec:orphan}\n",
    );

    let with_copies = analyze_paper_project(&test_overview_input("declared-copies", &canon));
    let ms = with_copies
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper/acl2027/main.tex"))
        .expect("declared manuscript survives copies");
    let issue_key = |m: &PaperManuscriptOverview| -> Vec<(String, String, String)> {
        m.check_health
            .issues
            .iter()
            .map(|i| (i.severity.clone(), i.code.clone(), i.source_file.clone()))
            .collect()
    };
    assert_eq!(issue_key(ms), issue_key(base_ms));
    assert_eq!(ms.submission_readiness.verdict, "green");
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert_eq!(ms.check_health.warning_count, 0);
    assert!(
        ms.check_health.issues.is_empty(),
        "{:?}",
        ms.check_health.issues
    );
    assert!(ms
        .source_files
        .iter()
        .all(|f| f.path.starts_with("paper/acl2027/")));
    assert_eq!(
        with_copies.primary_manuscript_id.as_deref(),
        Some(ms.id.as_str())
    );
    let summary = analyze_paper_project_summary(&test_overview_input("declared-summary", &canon))
        .expect("summary");
    assert_eq!(summary.manuscript_id, ms.id);
    assert_eq!(summary.verdict, "green");
}
#[test]
fn declared_broken_entry_is_red_even_when_sibling_copy_is_clean() {
    let tmp = TempDir::new().expect("tempdir");
    let meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"paper/acl2027/main.tex"}"#;
    write_paper_fixture(tmp.path(), ".tofu_paper_meta.json", meta);
    let broken = CLEAN_ICML_TEX
        .replace(
            "\\section{Introduction}",
            "\\section{Introduction}\n\\label{sec:dup}\n\\label{sec:dup}",
        )
        .replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}");
    write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", &broken);
    write_paper_fixture(tmp.path(), "paper/acl2027/refs.bib", "");
    write_paper_fixture(tmp.path(), "paper/main.tex", CLEAN_ICML_TEX);
    write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(4));
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let overview = analyze_paper_project(&test_overview_input("declared-red", &canon));
    let ms = overview
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper/acl2027/main.tex"))
        .expect("declared manuscript");
    assert_eq!(
        ms.submission_readiness.verdict, "red",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(ms.check_health.open_blocker_count > 0);
    assert!(ms
        .submission_readiness
        .reasons
        .iter()
        .any(|r| r.contains("venue policy failed")));
}

#[test]
fn multi_paper_project_lists_distinct_declared_and_undeclared_targets() {
    let tmp = TempDir::new().expect("tempdir");
    let meta =
        r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
    write_paper_fixture(tmp.path(), "paper/acl2027/.tofu_paper_meta.json", meta);
    write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", CLEAN_ICML_TEX);
    write_paper_fixture(tmp.path(), "paper/acl2027/refs.bib", "");
    write_paper_fixture(tmp.path(), "paper3/.tofu_paper_meta.json", meta);
    let second = CLEAN_ICML_TEX.replace(
        "Deterministic Submission Readiness",
        "Second Distinct Paper Title",
    );
    write_paper_fixture(tmp.path(), "paper3/main.tex", &second);
    write_paper_fixture(tmp.path(), "paper3/refs.bib", "");
    let third = CLEAN_ICML_TEX.replace(
        "Deterministic Submission Readiness",
        "Third Distinct Paper Title",
    );
    write_paper_fixture(tmp.path(), "c4l/paper/main.tex", &third);
    write_paper_fixture(tmp.path(), "c4l/paper/refs.bib", "");
    write_paper_fixture(tmp.path(), "paper/main.tex", CLEAN_ICML_TEX);
    write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(5));
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let overview = analyze_paper_project(&test_overview_input("multi-declared", &canon));
    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from([
            "paper/acl2027/main.tex",
            "paper3/main.tex",
            "c4l/paper/main.tex",
        ]),
        "{:?}",
        overview
            .manuscripts
            .iter()
            .map(|m| (
                m.main_tex_path.as_deref(),
                m.submission_readiness.verdict.as_str()
            ))
            .collect::<Vec<_>>()
    );
    let primary = overview
        .manuscripts
        .iter()
        .find(|m| Some(m.id.as_str()) == overview.primary_manuscript_id.as_deref())
        .expect("primary");
    assert!(
        primary.main_tex_path.as_deref() == Some("paper/acl2027/main.tex")
            || primary.main_tex_path.as_deref() == Some("paper3/main.tex"),
        "declared entry must be primary: {:?}",
        primary.main_tex_path
    );
    let summary =
        analyze_paper_project_summary(&test_overview_input("multi-declared-summary", &canon))
            .expect("summary");
    assert_eq!(summary.manuscript_count, 3);
    assert_eq!(summary.papers.len(), 3);
}

#[test]
fn entry_tex_declaration_rejects_unsafe_paths() {
    assert_eq!(
        crate::tex_diagnostics::normalize_entry_tex_rel("paper/acl2027/main.tex").as_deref(),
        Some("paper/acl2027/main.tex")
    );
    for bad in [
        "",
        "../escape/main.tex",
        "/abs/main.tex",
        "paper/./main.tex",
        "paper\\main.tex",
        "paper/main",
        "paper/../other/main.tex",
    ] {
        assert!(
            crate::tex_diagnostics::normalize_entry_tex_rel(bad).is_none(),
            "unsafe entry_tex accepted: {bad:?}"
        );
    }
}
#[test]
fn pdf_figure_measurement_sidecar_verifies_and_fails_closed() {
    let tmp = TempDir::new().expect("tempdir");
    let meta =
        r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
    let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
        "\\section{Introduction}",
        "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
    );
    let write_file = |rel: &str, content: &[u8]| {
        let path = tmp.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&path, content).expect("write");
    };
    write_file("paper/.tofu_paper_meta.json", meta.as_bytes());
    write_file("paper/main.tex", tex_with_ext_fig.as_bytes());
    write_file("paper/refs.bib", b"");
    write_file("paper/main.pdf", &sample_pdf_bytes(6));
    let fig_pdf = sample_pdf_bytes(1);
    write_file("paper/figs/result_curve.pdf", &fig_pdf);
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let fig_sha =
        crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/figs/result_curve.pdf"))
            .expect("figure sha");

    let base_row = || {
        serde_json::json!({
            "figure_label": "fig:result",
            "source_pdf": "paper/figs/result_curve.pdf",
            "source_pdf_sha256": fig_sha.clone(),
            "measurement_tool": "pymupdf",
            "measurement_tool_version": "1.24.10",
            "measurement_method": "pymupdf-drawings-and-text-spans",
            "measured_at": "2026-12-20T00:00:00Z",
            "metrics": {
                "prose_chars": 88,
                "caption_dependent": false,
                "panel_width_fraction": 0.904,
                "panel_gutter_cm": 0.0,
                "panel_vertical_alignment": "center",
                "font_size_pt": 7.5,
                "palette": "editorial"
            }
        })
    };
    let finalize = |mut row: Value| -> Value {
        let checksum =
            crate::figure_measurements::canonical_row_checksum(&row).expect("canonical checksum");
        row["checksum_sha256"] = serde_json::json!(checksum);
        row
    };
    let write_sidecar = |rel: &str, manuscript: &str, row: Value| {
        let file = serde_json::json!({
            "schema": crate::figure_measurements::FIGURE_MEASUREMENTS_SCHEMA,
            "manuscript": manuscript,
            "figures": [row],
        });
        write_file(
            rel,
            serde_json::to_string_pretty(&file)
                .expect("json")
                .as_bytes(),
        );
    };
    let audit_state = |id: &str| -> (bool, String, Vec<String>, String) {
        let overview = analyze_paper_project(&test_overview_input(id, &canon));
        let ms = overview
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
            .expect("manuscript");
        let fa = &ms.submission_readiness.figure_audit;
        (
            fa.verified,
            fa.status.clone(),
            fa.blocking_errors.clone(),
            ms.submission_readiness.verdict.clone(),
        )
    };

    let (verified, status, blockers, verdict) = audit_state("meas-missing");
    assert!(!verified);
    assert_eq!(status, "unverified");
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "red");

    write_sidecar(
        "paper/reports/figure_measurements.json",
        "paper/main.tex",
        finalize(base_row()),
    );
    let (verified, status, blockers, verdict) = audit_state("meas-valid");
    assert!(verified, "{blockers:#?}");
    assert_eq!(status, "passed", "{blockers:#?}");
    assert!(!blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "green", "{blockers:#?}");

    // Validated sidecar takes precedence over a receipt (even a defect-bearing one).
    let defective_receipt = serde_json::json!({
        "schema": crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_SCHEMA,
        "entries": {
            "figs/result_curve.pdf": {
                "asset_rel_path": "figs/result_curve.pdf",
                "asset_sha256": fig_sha.clone(),
                "figure_label": "fig:result",
                "role": "result_chart",
                "printed_width_mm": 82.0,
                "native_width_pt": 240.0,
                "native_height_pt": 150.0,
                "box_count": null,
                "concrete_examples": null,
                "has_quantitative_values": true,
                "labels": ["Accuracy"],
                "label_budget_chars": null,
                "is_decorative_only": false,
                "prose_chars": 88,
                "caption_dependent": false,
                "panel_width_fraction": 0.904,
                "panel_gutter_cm": 0.353,
                "panel_vertical_alignment": "center",
                "font_size_pt": 7.5,
                "palette": "editorial",
                "text_overlaps": 9,
                "graphic_overlaps": 9,
                "edge_clipped": true,
                "t2i_assisted": true,
                "measured_at_ms": 1_700_000_000_000_i64
            }
        }
    });
    write_file(
        "paper/.tofu/figure_audits.json",
        &serde_json::to_vec(&defective_receipt).expect("json"),
    );
    let (verified, status, blockers, verdict) = audit_state("meas-sidecar-priority");
    assert!(verified, "{blockers:#?}");
    assert_eq!(status, "passed", "{blockers:#?}");
    assert_eq!(verdict, "green", "{blockers:#?}");
    fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove receipt");

    // Both figure and figure* floats are accepted; multi-graphic binds primary.
    let star_tex = tex_with_ext_fig
        .replace("\\begin{figure}[t]", "\\begin{figure*}[t]")
        .replace("\\end{figure}", "\\end{figure*}");
    write_file("paper/main.tex", star_tex.as_bytes());
    let (verified, _, blockers, _) = audit_state("meas-figure-star");
    assert!(verified, "figure* must be accepted: {blockers:#?}");
    write_file("paper/figs/second.pdf", &sample_pdf_bytes(2));
    let multi_tex = star_tex.replace(
        "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}",
        "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\includegraphics[width=0.4\\linewidth]{figs/second.pdf}",
    );
    write_file("paper/main.tex", multi_tex.as_bytes());
    let (verified, _, blockers, _) = audit_state("meas-multi-graphic");
    assert!(
        verified,
        "multi-graphic float must bind primary graphic: {blockers:#?}"
    );
    write_file("paper/main.tex", tex_with_ext_fig.as_bytes());

    // Repo-root reports/figure_measurements.json is NOT a fallback path.
    fs::remove_file(canon.join("paper/reports/figure_measurements.json")).expect("remove");
    write_sidecar(
        "reports/figure_measurements.json",
        "paper/main.tex",
        finalize(base_row()),
    );
    let (verified, _, blockers, verdict) = audit_state("meas-root-path");
    assert!(!verified, "repo-root sidecar must be ignored");
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "red");

    // source_pdf must be repo-root-relative, not main_dir-relative.
    let mut main_rel_source = base_row();
    main_rel_source["source_pdf"] = serde_json::json!("figs/result_curve.pdf");
    write_sidecar(
        "paper/reports/figure_measurements.json",
        "paper/main.tex",
        finalize(main_rel_source),
    );
    let (verified, _, blockers, _) = audit_state("meas-main-rel-source");
    assert!(!verified);
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));

    let mut bad_hash = base_row();
    bad_hash["source_pdf_sha256"] = serde_json::json!("0".repeat(64));
    write_sidecar(
        "paper/reports/figure_measurements.json",
        "paper/main.tex",
        finalize(bad_hash),
    );
    let (verified, _, blockers, _) = audit_state("meas-bad-hash");
    assert!(!verified);
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));

    let mut bad_checksum = base_row();
    bad_checksum["checksum_sha256"] = serde_json::json!("0".repeat(64));
    write_sidecar(
        "paper/reports/figure_measurements.json",
        "paper/main.tex",
        bad_checksum,
    );
    let (verified, _, _, _) = audit_state("meas-bad-checksum");
    assert!(!verified);

    write_sidecar(
        "paper/reports/figure_measurements.json",
        "other/main.tex",
        finalize(base_row()),
    );
    let (verified, _, _, _) = audit_state("meas-wrong-manuscript");
    assert!(!verified);

    let mut verdict_row = base_row();
    verdict_row["verdict"] = serde_json::json!("passed");
    write_sidecar(
        "paper/reports/figure_measurements.json",
        "paper/main.tex",
        finalize(verdict_row),
    );
    let (verified, _, _, _) = audit_state("meas-self-verdict");
    assert!(!verified);

    write_sidecar(
        "paper/reports/figure_measurements.json",
        "paper/main.tex",
        finalize(base_row()),
    );
    let mut mutated = fig_pdf.clone();
    mutated.extend_from_slice(b"\n% modified\n");
    write_file("paper/figs/result_curve.pdf", &mutated);
    let (verified, _, blockers, verdict) = audit_state("meas-stale-pdf");
    assert!(
        !verified,
        "mutated PDF must invalidate source_pdf_sha256 binding"
    );
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "red");
}

#[test]
fn tofu_figure_audit_receipt_is_primary_and_fails_closed_on_mutation() {
    let tmp = TempDir::new().expect("tempdir");
    let meta =
        r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
    let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
        "\\section{Introduction}",
        "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
    );
    let write_file = |rel: &str, content: &[u8]| {
        let path = tmp.path().join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("mkdir");
        }
        fs::write(&path, content).expect("write");
    };
    write_file("paper/.tofu_paper_meta.json", meta.as_bytes());
    write_file("paper/main.tex", tex_with_ext_fig.as_bytes());
    write_file("paper/refs.bib", b"");
    write_file("paper/main.pdf", &sample_pdf_bytes(6));
    let fig_pdf = sample_pdf_bytes(1);
    write_file("paper/figs/result_curve.pdf", &fig_pdf);
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let fig_sha =
        crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/figs/result_curve.pdf"))
            .expect("figure sha");
    let audit_state = |id: &str| -> (bool, String, Vec<String>, String) {
        let overview = analyze_paper_project(&test_overview_input(id, &canon));
        let ms = overview
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
            .expect("manuscript");
        let fa = &ms.submission_readiness.figure_audit;
        (
            fa.verified,
            fa.status.clone(),
            fa.blocking_errors.clone(),
            ms.submission_readiness.verdict.clone(),
        )
    };
    let make_entry = |asset_rel_path: &str| crate::figure_audit_receipt::FigureAuditReceiptEntry {
        asset_rel_path: asset_rel_path.to_string(),
        asset_sha256: fig_sha.clone(),
        figure_label: Some("fig:result".to_string()),
        role: FigureRole::ResultChart,
        printed_width_mm: Some(82.0),
        native_width_pt: Some(240.0),
        native_height_pt: Some(150.0),
        box_count: None,
        concrete_examples: None,
        has_quantitative_values: Some(true),
        labels: vec!["Accuracy".to_string()],
        label_budget_chars: None,
        is_decorative_only: false,
        prose_chars: 88,
        caption_dependent: false,
        panel_width_fraction: 0.904,
        panel_gutter_cm: 0.353,
        panel_vertical_alignment: PanelAlignment::Center,
        font_size_pt: 7.5,
        palette: PalettePreset::Editorial,
        text_overlaps: 0,
        graphic_overlaps: 0,
        edge_clipped: false,
        t2i_assisted: false,
        measured_at_ms: 1_700_000_000_000,
    };

    // 1. No receipt/sidecar -> unverified red.
    let (verified, status, blockers, verdict) = audit_state("receipt-missing");
    assert!(!verified);
    assert_eq!(status, "unverified");
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "red");

    // 2. Valid main_dir `.tofu/figure_audits.json` receipt -> verified green.
    crate::figure_audit_receipt::upsert_receipt_entry(
        &canon.join("paper"),
        make_entry("figs/result_curve.pdf"),
    )
    .expect("upsert paper receipt");
    let (verified, status, blockers, verdict) = audit_state("receipt-valid");
    assert!(verified, "{blockers:#?}");
    assert_eq!(status, "passed", "{blockers:#?}");
    assert!(!blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "green", "{blockers:#?}");

    // 3. Receipt fallback remains usable when an invalid sidecar is present.
    write_file(
        "paper/reports/figure_measurements.json",
        b"{\"schema\":\"tofu.paper.figure_measurements/v1\",\"manuscript\":\"paper/main.tex\",\"figures\":[]}",
    );
    let (verified, _, blockers, _) = audit_state("receipt-wins-over-bad-sidecar");
    assert!(verified, "{blockers:#?}");

    // 4. Valid root `.tofu/figure_audits.json` receipt (repo-relative key) also accepted.
    fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove paper receipt");
    fs::remove_file(canon.join("paper/reports/figure_measurements.json")).expect("remove sidecar");
    crate::figure_audit_receipt::upsert_receipt_entry(
        &canon,
        make_entry("paper/figs/result_curve.pdf"),
    )
    .expect("upsert root receipt");
    let (verified, status, blockers, _) = audit_state("receipt-root-valid");
    assert!(verified, "{blockers:#?}");
    assert_eq!(status, "passed", "{blockers:#?}");

    // 4b. B1 adversarial: label mismatch (with measured defects) fails closed.
    let mut other = make_entry("paper/figs/result_curve.pdf");
    other.figure_label = Some("fig:TOTALLY_OTHER".to_string());
    other.text_overlaps = 9;
    other.graphic_overlaps = 9;
    other.edge_clipped = true;
    other.t2i_assisted = true;
    crate::figure_audit_receipt::upsert_receipt_entry(&canon, other).expect("upsert root");
    let (verified, _, blockers, verdict) = audit_state("receipt-label-mismatch");
    assert!(!verified, "label mismatch must not verify");
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "red");

    // 4c. Matching label but measured defects must produce blockers, never green.
    let mut defective = make_entry("paper/figs/result_curve.pdf");
    defective.text_overlaps = 9;
    defective.graphic_overlaps = 9;
    defective.edge_clipped = true;
    defective.t2i_assisted = true;
    crate::figure_audit_receipt::upsert_receipt_entry(&canon, defective).expect("upsert");
    let (_, status, blockers, verdict) = audit_state("receipt-defects");
    assert_eq!(status, "failed", "{blockers:#?}");
    assert_eq!(verdict, "red", "{blockers:#?}");
    for code in [
        "text_overlap",
        "graphic_overlap",
        "edge_clipped",
        "t2i_assisted",
    ] {
        assert!(
            blockers.iter().any(|e| e.contains(code)),
            "missing {code}: {blockers:#?}"
        );
    }

    // 4d. Strict receipt schema: unknown and missing fields fail closed.
    let write_store = |value: &Value| {
        let path = canon.join(".tofu/figure_audits.json");
        fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        fs::write(&path, serde_json::to_vec_pretty(value).expect("json")).expect("write");
    };
    let base_entry_value =
        serde_json::to_value(make_entry("paper/figs/result_curve.pdf")).expect("value");
    let mut unknown_field = serde_json::json!({
        "schema": crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_SCHEMA,
        "entries": {"paper/figs/result_curve.pdf": base_entry_value.clone()},
    });
    unknown_field["entries"]["paper/figs/result_curve.pdf"]["verdict"] =
        serde_json::json!("passed");
    write_store(&unknown_field);
    let (verified, _, _, _) = audit_state("receipt-unknown-field");
    assert!(!verified);
    let mut missing_field = serde_json::json!({
        "schema": crate::figure_audit_receipt::FIGURE_AUDIT_RECEIPT_SCHEMA,
        "entries": {"paper/figs/result_curve.pdf": base_entry_value},
    });
    missing_field["entries"]["paper/figs/result_curve.pdf"]
        .as_object_mut()
        .expect("obj")
        .remove("edge_clipped");
    write_store(&missing_field);
    let (verified, _, _, _) = audit_state("receipt-missing-field");
    assert!(!verified);

    // 4e. Symlinked requested asset must fail closed even with matching bytes.
    crate::figure_audit_receipt::upsert_receipt_entry(
        &canon,
        make_entry("paper/figs/result_curve.pdf"),
    )
    .expect("upsert clean");
    let real_path = canon.join("paper/figs/result_curve.real.pdf");
    fs::rename(canon.join("paper/figs/result_curve.pdf"), &real_path).expect("rename");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&real_path, canon.join("paper/figs/result_curve.pdf"))
        .expect("symlink");
    let (verified, _, _, _) = audit_state("receipt-symlink-asset");
    assert!(!verified, "symlinked asset must not verify");
    fs::remove_file(canon.join("paper/figs/result_curve.pdf")).expect("remove link");
    fs::rename(&real_path, canon.join("paper/figs/result_curve.pdf")).expect("restore");

    // 4f. Partial multi-graphic float (one receipt for two graphics) fails closed.
    write_file("paper/figs/second.pdf", &sample_pdf_bytes(2));
    let multi_tex = tex_with_ext_fig.replace(
        "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}",
        "\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\includegraphics[width=0.4\\linewidth]{figs/second.pdf}",
    );
    write_file("paper/main.tex", multi_tex.as_bytes());
    let (verified, _, _, _) = audit_state("receipt-partial-multi-graphic");
    assert!(!verified, "partial float receipts must fail closed");

    // 4f-2. Multi-graphic receipts merge every graphic: a defect on the
    // second (non-first) graphic must block all four measured defects.
    let second_sha =
        crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/figs/second.pdf"))
            .expect("second sha");
    let make_entry_with = |asset_rel_path: &str, sha: &str| {
        let mut entry = make_entry(asset_rel_path);
        entry.asset_sha256 = sha.to_string();
        entry
    };
    let mut defective_second = make_entry_with("figs/second.pdf", &second_sha);
    defective_second.text_overlaps = 9;
    defective_second.graphic_overlaps = 9;
    defective_second.edge_clipped = true;
    defective_second.t2i_assisted = true;
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), defective_second)
        .expect("upsert second");
    let (_, status, blockers, verdict) = audit_state("receipt-multi-graphic-second-defect");
    assert_eq!(status, "failed", "{blockers:#?}");
    assert_eq!(verdict, "red", "{blockers:#?}");
    for code in [
        "text_overlap",
        "graphic_overlap",
        "edge_clipped",
        "t2i_assisted",
    ] {
        assert!(
            blockers.iter().any(|e| e.contains(code)),
            "missing {code}: {blockers:#?}"
        );
    }

    // 4f-3. Defect on the first graphic of a multi-graphic float is retained.
    let mut defective_first = make_entry("figs/result_curve.pdf");
    defective_first.text_overlaps = 9;
    defective_first.graphic_overlaps = 9;
    defective_first.edge_clipped = true;
    defective_first.t2i_assisted = true;
    crate::figure_audit_receipt::upsert_receipt_entry(
        &canon.join("paper"),
        make_entry_with("figs/second.pdf", &second_sha),
    )
    .expect("upsert clean second");
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), defective_first)
        .expect("upsert defective first");
    let (_, status, blockers, verdict) = audit_state("receipt-multi-graphic-first-defect");
    assert_eq!(status, "failed", "{blockers:#?}");
    assert_eq!(verdict, "red", "{blockers:#?}");
    for code in [
        "text_overlap",
        "graphic_overlap",
        "edge_clipped",
        "t2i_assisted",
    ] {
        assert!(
            blockers.iter().any(|e| e.contains(code)),
            "missing {code}: {blockers:#?}"
        );
    }

    // 4f-4. Role/palette disagreement across multi-graphic receipts fails closed.
    let mut palette_mismatch = make_entry_with("figs/second.pdf", &second_sha);
    palette_mismatch.palette = PalettePreset::Nature;
    crate::figure_audit_receipt::upsert_receipt_entry(
        &canon.join("paper"),
        make_entry_with("figs/result_curve.pdf", &fig_sha),
    )
    .expect("upsert clean first");
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), palette_mismatch)
        .expect("upsert palette mismatch");
    let (verified, _, blockers, _) = audit_state("receipt-multi-graphic-palette-mismatch");
    assert!(
        !verified,
        "palette mismatch must fail closed: {blockers:#?}"
    );
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));

    let mut role_mismatch = make_entry_with("figs/second.pdf", &second_sha);
    role_mismatch.role = FigureRole::MethodDiagram;
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), role_mismatch)
        .expect("upsert role mismatch");
    let (verified, _, blockers, _) = audit_state("receipt-multi-graphic-role-mismatch");
    assert!(!verified, "role mismatch must fail closed: {blockers:#?}");
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));

    fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove paper store");
    write_file("paper/main.tex", tex_with_ext_fig.as_bytes());

    // 4g. main_dir store is consulted before repo-root store.
    let mut paper_defect = make_entry("figs/result_curve.pdf");
    paper_defect.text_overlaps = 9;
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), paper_defect)
        .expect("upsert paper");
    let (_, status, blockers, verdict) = audit_state("receipt-main-dir-order");
    assert_eq!(status, "failed", "{blockers:#?}");
    assert_eq!(verdict, "red");
    assert!(blockers.iter().any(|e| e.contains("text_overlap")));
    fs::remove_file(canon.join("paper/.tofu/figure_audits.json")).expect("remove paper store");
    let (verified, status, _, _) = audit_state("receipt-root-after-main");
    assert!(verified);
    assert_eq!(status, "passed");

    // 5. Mutating the PDF makes the receipt stale -> fail-closed unverified red.
    let mut mutated = fig_pdf.clone();
    mutated.extend_from_slice(b"\n% modified\n");
    write_file("paper/figs/result_curve.pdf", &mutated);
    let (verified, _, blockers, verdict) = audit_state("receipt-stale");
    assert!(!verified, "mutated PDF must invalidate the receipt");
    assert!(blockers
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
    assert_eq!(verdict, "red");
}

#[test]
fn external_figure_audit_receipt_verifies_by_sha256_and_fails_closed_on_mutation() {
    let tmp = TempDir::new().expect("tempdir");
    let meta =
        r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
    let tex_with_ext_fig = CLEAN_ICML_TEX.replace(
        "\\section{Introduction}",
        "\\section{Introduction}\nFigure~\\ref{fig:result} summarizes the scaling curve.\n\\begin{figure}[t]\n\\centering\n\\includegraphics[width=\\linewidth]{figs/result_curve.pdf}\n\\caption{Observed scaling curve across sequence lengths.}\n\\label{fig:result}\n\\end{figure}\n",
    );
    write_paper_fixture(tmp.path(), "paper/.tofu_paper_meta.json", meta);
    write_paper_fixture(tmp.path(), "paper/main.tex", &tex_with_ext_fig);
    write_paper_fixture(tmp.path(), "paper/refs.bib", "");
    let main_pdf = sample_pdf_bytes(6);
    write_paper_fixture(tmp.path(), "paper/main.pdf", &main_pdf);
    let fig_pdf = sample_pdf_bytes(1);
    write_paper_fixture(tmp.path(), "paper/figs/result_curve.pdf", &fig_pdf);

    let canon = fs::canonicalize(tmp.path()).expect("canon");

    // 1. Without `.tofu/figure_audits.json`, external graphic is unverified -> fails closed.
    let before = analyze_paper_project(&test_overview_input("fig-unverified", &canon));
    let ms_before = before
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
        .expect("manuscript");
    assert!(!ms_before.submission_readiness.figure_audit.verified);
    assert_eq!(ms_before.submission_readiness.verdict, "red");

    // 2. Write exact SHA-256-matched figure audit receipt + verified multi-model panel review.
    let fig_sha =
        crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/figs/result_curve.pdf"))
            .expect("fig sha");
    let receipt = crate::figure_audit_receipt::FigureAuditReceiptEntry {
        asset_rel_path: "paper/figs/result_curve.pdf".to_string(),
        asset_sha256: fig_sha,
        figure_label: Some("fig:result".to_string()),
        role: tofu_research::research::figure_depth_audit::FigureRole::ResultChart,
        printed_width_mm: Some(82.0),
        native_width_pt: Some(240.0),
        native_height_pt: Some(150.0),
        box_count: None,
        concrete_examples: None,
        has_quantitative_values: Some(true),
        labels: vec![
            "Context Length".to_string(),
            "Accuracy".to_string(),
            "Ours".to_string(),
        ],
        label_budget_chars: Some(20),
        is_decorative_only: false,
        prose_chars: 0,
        caption_dependent: false,
        panel_width_fraction: 1.0,
        panel_gutter_cm: 0.4,
        panel_vertical_alignment:
            tofu_research::research::figure_depth_audit::PanelAlignment::Center,
        font_size_pt: 8.2,
        palette: tofu_research::research::figures::PalettePreset::Editorial,
        text_overlaps: 0,
        graphic_overlaps: 0,
        edge_clipped: false,
        t2i_assisted: false,
        measured_at_ms: 1_700_000_000_000,
    };
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), receipt)
        .expect("write receipt");

    let main_pdf_sha = crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/main.pdf"))
        .expect("main pdf sha");
    let dims = tofu_research::research::iteration::PanelDimensionScores {
        novelty_and_thesis: 8.0,
        literature_and_positioning: 7.5,
        technical_soundness: 8.0,
        experimental_rigor: 8.0,
        analysis_and_insight: 7.5,
        figures_and_visual_clarity: 8.0,
        writing_and_layout: 8.0,
    };
    let mk_rev = |id: &str, model: &str, family: &str, score: f64| {
        tofu_research::research::iteration::PanelReviewerVerdict {
            reviewer_id: id.to_string(),
            role: "pc_reviewer".to_string(),
            model_id: model.to_string(),
            creator_family: family.to_string(),
            provider_id: None,
            vision_inspected: true,
            venue_overall: score,
            confidence: 4.0,
            decision: "accept".to_string(),
            novelty_verdict: tofu_research::research::iteration::NoveltyVerdict::SolidAdvance,
            dimensions: dims.clone(),
            section_audits: BTreeMap::new(),
            strengths: vec!["Strong empirical scaling evidence".to_string()],
            fatal_flaws: Vec::new(),
            major_weaknesses: Vec::new(),
            minor_weaknesses: Vec::new(),
            missing_references: Vec::new(),
            recommended_action: Some(
                tofu_research::research::iteration::IterationAction::AcceptReady,
            ),
            summary: "Clear CCF-A accept.".to_string(),
        }
    };
    let panel_receipt = tofu_research::research::iteration::evaluate_multi_model_panel(
        "ICML 2026",
        &main_pdf_sha,
        "paper/main.pdf",
        1_700_000_000_000,
        Some("muse-ember-1.1"),
        vec![
            mk_rev("r1", "deepseek-v4.1-flash", "deepseek", 7.5),
            mk_rev("r2", "gpt-5.4", "openai", 8.0),
        ],
        tofu_research::research::iteration::AreaChairSynthesis {
            model_id: "gemini-3.5-pro".to_string(),
            creator_family: "google".to_string(),
            decision: "accept".to_string(),
            venue_overall: 7.5,
            rationale: "Unanimous CCF-A acceptance.".to_string(),
            fatal_flaws: Vec::new(),
            revision_plan: Vec::new(),
            recommended_action: Some(
                tofu_research::research::iteration::IterationAction::AcceptReady,
            ),
        },
        false,
    );
    write_paper_fixture(
        tmp.path(),
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&panel_receipt).unwrap(),
    );

    let after = analyze_paper_project(&test_overview_input("fig-verified", &canon));
    let ms_after = after
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
        .expect("manuscript");
    assert!(
        ms_after.submission_readiness.figure_audit.verified,
        "{:#?}",
        ms_after.submission_readiness.figure_audit
    );
    let panel_summary = ms_after
        .submission_readiness
        .multi_model_panel
        .as_ref()
        .expect("multi_model_panel summary");
    assert_eq!(panel_summary["accepted_ccfa"], serde_json::json!(true));
    assert_eq!(
        panel_summary["unbiased_multi_model"],
        serde_json::json!(true)
    );
    assert_eq!(
        panel_summary["pdf_sha256"].as_str(),
        Some(main_pdf_sha.as_str())
    );
    assert_eq!(
        ms_after.submission_readiness.verdict, "green",
        "{:#?}",
        ms_after.submission_readiness
    );

    // 3. Mutate 1 byte of the external figure PDF -> SHA-256 mismatch -> fails closed!
    let mut mutated = fig_pdf.clone();
    mutated.extend_from_slice(b"\n% modified\n");
    write_paper_fixture(tmp.path(), "paper/figs/result_curve.pdf", &mutated);
    let stale = analyze_paper_project(&test_overview_input("fig-stale", &canon));
    let ms_stale = stale
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
        .expect("manuscript");
    assert!(
        !ms_stale.submission_readiness.figure_audit.verified,
        "mutated external graphic must invalidate SHA-256 receipt"
    );
    assert_eq!(ms_stale.submission_readiness.verdict, "red");
}

#[test]
fn root_failed_latex_log_never_poisons_unrelated_subdirectory_manuscript() {
    let tmp = TempDir::new().expect("tempdir");
    let acl_tex = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Active ACL Edition}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";
    let icml_tex = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{Legacy Provisional ICML Draft}]\\section{Intro}Hi\\end{document}\n";
    let plain_tex = "\\documentclass[11pt]{article}\n\\title{Single Column Draft}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";

    write_paper_fixture(tmp.path(), "paper3/acl2027/main.tex", acl_tex);
    write_paper_fixture(tmp.path(), "paper3/acl2027/main.pdf", sample_pdf_bytes(10));
    write_paper_fixture(tmp.path(), "paper3/main.tex", icml_tex);
    write_paper_fixture(tmp.path(), "c4l/paper/main.tex", plain_tex);
    write_paper_fixture(tmp.path(), "c4l/paper/main.pdf", sample_pdf_bytes(12));

    // Stray failed build log at repo root from running `pdflatex paper3/acl2027/main.tex`
    // from the repository root without acl.sty in TEXINPUTS.
    let poisoned_root_log = "\
This is pdfTeX, Version 3.141592653-2.6-1.40.25 (TeX Live 2023/Debian)\n\
entering extended mode\n\
**paper3/acl2027/main.tex\n\
(./paper3/acl2027/main.tex\n\
! LaTeX Error: File `acl.sty' not found.\n\
! Emergency stop.\n\
!  ==> Fatal error occurred, no output PDF file produced!\n";
    write_paper_fixture(tmp.path(), "main.log", poisoned_root_log);

    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let overview = analyze_paper_project(&test_overview_input("root-log-iso", &canon));

    let p3 = overview
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper3/main.tex"))
        .expect("paper3/main.tex");
    assert_ne!(
        p3.compile_status, "error",
        "unrelated root main.log must not mark paper3/main.tex as compile error: {:#?}",
        p3.check_health
    );
    assert!(
        !p3.check_health
            .issues
            .iter()
            .any(|i| i.message.contains("acl.sty")),
        "paper3/main.tex must not inherit acl.sty error from root main.log"
    );

    let c4l = overview
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("c4l/paper/main.tex"))
        .expect("c4l/paper/main.tex");
    assert_eq!(
        c4l.compile_status, "compiled",
        "c4l/paper/main.tex has its own PDF and must not be poisoned by root main.log: {:#?}",
        c4l.check_health
    );
    assert!(
        !c4l.check_health
            .issues
            .iter()
            .any(|i| i.message.contains("acl.sty")),
        "c4l/paper/main.tex must not inherit acl.sty error from root main.log"
    );
}

#[test]
fn nested_tofu_generation_snapshots_are_skipped_even_when_git_tracked() {
    let tmp = TempDir::new().expect("tempdir");
    write_paper_fixture(tmp.path(), "paper/main.tex", CLEAN_ICML_TEX);
    write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(8));
    write_paper_fixture(
        tmp.path(),
        "paper/.tofu/paper_generations/gen_1/main.tex",
        CLEAN_ICML_TEX.replace("Deterministic Submission Readiness", "Archived Gen 1 Title"),
    );
    write_paper_fixture(
        tmp.path(),
        "paper/.tofu/paper_generations/gen_2/allocation/main.tex",
        CLEAN_ICML_TEX.replace("Deterministic Submission Readiness", "Archived Gen 2 Title"),
    );

    let init = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status()
        .expect("git init");
    assert!(init.success());
    let add = std::process::Command::new("git")
        .args(["add", "-A"])
        .current_dir(tmp.path())
        .status()
        .expect("git add");
    assert!(add.success());

    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let overview = analyze_paper_project(&test_overview_input("nested-tofu-skip", &canon));
    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(["paper/main.tex"]),
        "tracked nested .tofu/paper_generations snapshots must never leak into manuscripts: {paths:?}"
    );
}

#[test]
fn declared_entry_tex_and_supersedes_exclude_legacy_editions() {
    let tmp = TempDir::new().expect("tempdir");
    let acl_tex = "\\documentclass[11pt]{article}\n\\usepackage[review]{acl}\n\\title{Parallel Width Is a Symptom: Upgraded ACL Edition}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";
    let legacy_icml = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{Dependency Structure: Legacy ICML Draft}]\\section{Intro}Hi\\end{document}\n";
    let c4l_active = "\\documentclass{article}\n\\usepackage{icml2027}\n\\begin{document}\\twocolumn[\\icmltitle{When Does Delegation Credit Work?}]\\section{Intro}Hi\\end{document}\n";
    let c4l_legacy = "\\documentclass[11pt]{article}\n\\title{Paying for Delegation: Old Single Column Draft}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";
    let archived_tex = "\\documentclass{article}\n\\title{Explicitly Archived Draft}\n\\begin{document}\\maketitle\\section{Intro}Hi\\end{document}\n";

    write_paper_fixture(
        tmp.path(),
        "paper/acl2027/.tofu_paper_meta.json",
        r#"{"venue":"ACL 2027","stage":"submission","paper_type":"long","entry_tex":"main.tex","supersedes":["../main.tex","../../../../etc/passwd"]}"#,
    );
    write_paper_fixture(tmp.path(), "paper/acl2027/main.tex", acl_tex);
    write_paper_fixture(tmp.path(), "paper/acl2027/main.pdf", sample_pdf_bytes(12));
    write_paper_fixture(tmp.path(), "paper/main.tex", legacy_icml);
    write_paper_fixture(tmp.path(), "paper/main.pdf", sample_pdf_bytes(40));

    write_paper_fixture(
        tmp.path(),
        "c4l/paper/.tofu_paper_meta.json",
        r#"{"venue":"ICML 2027","stage":"submission","paper_type":"long","entry_tex":"main_icml.tex"}"#,
    );
    write_paper_fixture(tmp.path(), "c4l/paper/main_icml.tex", c4l_active);
    write_paper_fixture(tmp.path(), "c4l/paper/main_icml.pdf", sample_pdf_bytes(10));
    write_paper_fixture(tmp.path(), "c4l/paper/main.tex", c4l_legacy);
    write_paper_fixture(tmp.path(), "c4l/paper/main.pdf", sample_pdf_bytes(21));

    write_paper_fixture(
        tmp.path(),
        "old_draft/.tofu_paper_meta.json",
        r#"{"status":"superseded","superseded_by":"paper/acl2027/main.tex"}"#,
    );
    write_paper_fixture(tmp.path(), "old_draft/main.tex", archived_tex);

    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let overview = analyze_paper_project(&test_overview_input("supersedes-auth", &canon));
    let paths: BTreeSet<&str> = overview
        .manuscripts
        .iter()
        .filter_map(|m| m.main_tex_path.as_deref())
        .collect();
    assert_eq!(
        paths,
        BTreeSet::from(["c4l/paper/main_icml.tex", "paper/acl2027/main.tex"]),
        "legacy/superseded editions must be excluded when active entry_tex/supersedes is declared: {paths:?}"
    );
    assert!(
        overview.excluded_aux_count >= 3,
        "expected >= 3 excluded legacy manuscripts, got {}",
        overview.excluded_aux_count
    );
}

fn set_fixture_mtime(path: &Path, secs: u64) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .expect("open fixture")
        .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs))
        .expect("set fixture mtime");
}

#[test]
fn figure_only_mutation_marks_pdf_stale_and_records_asset_in_manifest() {
    let tmp = TempDir::new().expect("tempdir");
    write_paper_fixture(
        tmp.path(),
        "main.tex",
        "\\documentclass{article}\n\\title{Figure Stale Paper}\n\\begin{document}\n\\begin{figure}\n\\includegraphics{figures/plot.png}\n\\caption{Plot.}\n\\end{figure}\n\\end{document}\n",
    );
    write_paper_fixture(tmp.path(), "figures/plot.png", "old figure");
    write_paper_fixture(tmp.path(), "main.pdf", sample_pdf_bytes(2));
    set_fixture_mtime(&tmp.path().join("main.tex"), 100);
    set_fixture_mtime(&tmp.path().join("figures/plot.png"), 100);
    set_fixture_mtime(&tmp.path().join("main.pdf"), 200);

    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let input = test_overview_input("figure-fresh", &canon);
    let (fresh, manifest) = analyze_paper_project_with_manifest(&input);
    assert!(!fresh.manuscripts[0].pdf_is_stale);
    assert!(
        manifest
            .watched_files
            .iter()
            .any(|(path, _)| { path.ends_with(Path::new("figures").join("plot.png")) }),
        "figure asset must be in the overview watch manifest"
    );

    write_paper_fixture(tmp.path(), "figures/plot.png", "new figure");
    set_fixture_mtime(&tmp.path().join("figures/plot.png"), 300);
    let (stale, _) = analyze_paper_project_with_manifest(&input);
    assert!(stale.manuscripts[0].pdf_is_stale);
    let summary = analyze_paper_project_summary(&input).expect("summary");
    assert!(summary.pdf_is_stale);
}

#[test]
fn retained_build_selection_matches_between_overview_and_summary() {
    let tmp = TempDir::new().expect("tempdir");
    write_paper_fixture(
        tmp.path(),
        "main.tex",
        "\\documentclass{article}\n\\title{Retained Selection Paper}\n\\begin{document}Hi\\end{document}\n",
    );
    write_paper_fixture(tmp.path(), "main.pdf", sample_pdf_bytes(2));
    set_fixture_mtime(&tmp.path().join("main.tex"), 100);
    set_fixture_mtime(&tmp.path().join("main.pdf"), 200);

    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let url = format!(
        "/api/v4/paper/builds/{}/{}/artifacts/document.pdf",
        "a".repeat(64),
        "b".repeat(32)
    );
    let mut input = test_overview_input("retained-parity", &canon);
    input.retained_builds = vec![RetainedBuildHint {
        main_file: "main.tex".to_owned(),
        document_id: "a".repeat(64),
        build_id: "b".repeat(32),
        status: "success".to_owned(),
        pdf_url: Some(url.clone()),
        compiled_at_ms: Some(300_000),
        page_count: Some(2),
        error_messages: Vec::new(),
    }];

    let overview = analyze_paper_project(&input);
    let summary = analyze_paper_project_summary(&input).expect("summary");
    assert_eq!(
        overview.manuscripts[0].pdf_url.as_deref(),
        Some(url.as_str())
    );
    assert_eq!(summary.pdf_url.as_deref(), Some(url.as_str()));
    assert_eq!(overview.manuscripts[0].compiled_at_ms, Some(300_000));
    assert_eq!(summary.compiled_at_ms, Some(300_000));
    assert_eq!(
        serde_json::to_value(summarize_paper_project(&overview).expect("from full")).expect("json"),
        serde_json::to_value(&summary).expect("summary json")
    );

    // Replacing the same-name workspace PDF after the retained build makes both
    // entry points select the newer workspace bytes.
    write_paper_fixture(tmp.path(), "main.pdf", sample_pdf_bytes(4));
    set_fixture_mtime(&tmp.path().join("main.pdf"), 400);
    let overview = analyze_paper_project(&input);
    let summary = analyze_paper_project_summary(&input).expect("summary");
    let workspace_url = format!("{}main.pdf", input.asset_url_prefix);
    assert_eq!(
        overview.manuscripts[0].pdf_url.as_deref(),
        Some(workspace_url.as_str())
    );
    assert_eq!(summary.pdf_url.as_deref(), Some(workspace_url.as_str()));
    assert_eq!(summary.page_count, 4);
}
