use super::*;

fn write_readiness_fixture(tmp: &TempDir, main_tex: &str, meta: Option<&str>) {
    fs::write(tmp.path().join("main.tex"), main_tex).expect("write main.tex");
    fs::write(tmp.path().join("refs.bib"), "").expect("write refs.bib");
    if let Some(meta) = meta {
        fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir .tofu");
        fs::write(tmp.path().join(".tofu_paper_meta.json"), meta).expect("write meta");
    }
}

fn readiness_overview(tmp: &TempDir) -> PaperManuscriptOverview {
    let input = test_overview_input("readiness", &fs::canonicalize(tmp.path()).unwrap());
    let overview = analyze_paper_project(&input);
    assert!(overview.is_paper_project, "fixture must be a paper project");
    overview.manuscripts.into_iter().next().expect("manuscript")
}

#[test]
fn submission_readiness_green_amber_red_and_unknown_come_from_real_gates() {
    let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;

    // Green: clean source/latex/review gates and a passing venue-policy gate.
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, CLEAN_ICML_TEX, Some(icml_meta));
    let ms = readiness_overview(&tmp);
    assert_eq!(
        ms.submission_readiness.verdict, "green",
        "{:#?}",
        ms.submission_readiness
    );
    assert_eq!(ms.submission_readiness.venue.as_deref(), Some("ICML 2026"));
    assert_eq!(ms.submission_readiness.year, Some(2026));
    assert_eq!(
        ms.submission_readiness
            .venue_policy
            .as_ref()
            .map(|g| g.passed),
        Some(Some(true))
    );

    // Amber: a real venue-policy warning (missing microtype) without blocking errors.
    let tmp = TempDir::new().expect("tempdir");
    let amber_tex = CLEAN_ICML_TEX.replace("\\usepackage{microtype}\n", "");
    write_readiness_fixture(&tmp, &amber_tex, Some(icml_meta));
    let ms = readiness_overview(&tmp);
    assert_eq!(
        ms.submission_readiness.verdict, "amber",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(ms
        .submission_readiness
        .venue_policy
        .as_ref()
        .unwrap()
        .warnings
        .iter()
        .any(|w| w.contains("microtype")));

    // Red: a real venue-policy error (single column for a two-column venue).
    let tmp = TempDir::new().expect("tempdir");
    let red_tex =
        CLEAN_ICML_TEX.replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}");
    write_readiness_fixture(&tmp, &red_tex, Some(icml_meta));
    let ms = readiness_overview(&tmp);
    assert_eq!(
        ms.submission_readiness.verdict, "red",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(!ms.submission_readiness.blocking_gaps.is_empty());
    assert!(ms
        .submission_readiness
        .reasons
        .iter()
        .any(|r| r.contains("venue policy failed")));

    // Unknown: a PDF-only project with no review has no evaluation signal.
    let tmp = TempDir::new().expect("tempdir");
    fs::write(tmp.path().join("paper.pdf"), sample_pdf_bytes(2)).expect("write pdf");
    fs::write(
        tmp.path().join("refs.bib"),
        "@article{demo, title={Demo}, author={A. Author}, year={2020}}\n",
    )
    .expect("write bib");
    let input = test_overview_input("pdf-unknown", &fs::canonicalize(tmp.path()).unwrap());
    let overview = analyze_paper_project(&input);
    let ms = overview
        .manuscripts
        .into_iter()
        .next()
        .expect("pdf manuscript");
    assert_eq!(
        ms.submission_readiness.verdict, "unknown",
        "{:#?}",
        ms.submission_readiness
    );
}

fn write_manuscript_dir(root: &Path, dir_rel: &str, main_tex: &str, meta: Option<&str>) {
    let dir = root.join(dir_rel);
    fs::create_dir_all(&dir).expect("mkdir manuscript dir");
    fs::write(dir.join("main.tex"), main_tex).expect("write main.tex");
    fs::write(dir.join("refs.bib"), "").expect("write refs.bib");
    if let Some(meta) = meta {
        fs::write(dir.join(".tofu_paper_meta.json"), meta).expect("write meta");
    }
}

#[test]
fn multi_manuscript_summary_verdict_aggregates_all_manuscripts_and_unknown_never_passes() {
    let icml_meta =
        r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#;
    let tmp = TempDir::new().expect("tempdir");
    write_manuscript_dir(tmp.path(), "paper_green", CLEAN_ICML_TEX, Some(icml_meta));
    let draft_tex = "\\documentclass{article}\n\\title{Second Draft Without Measurements}\n\\begin{document}\\section{Intro}Hi\\end{document}\n";
    write_manuscript_dir(tmp.path(), "paper_second", draft_tex, None);
    let canon = fs::canonicalize(tmp.path()).expect("canon");

    let full = analyze_paper_project(&test_overview_input("multi-paper", &canon));
    assert_eq!(full.manuscripts.len(), 2, "{:#?}", full.manuscripts);
    let primary = full
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper_green/main.tex"))
        .expect("primary green manuscript");
    assert_eq!(
        primary.submission_readiness.verdict, "green",
        "{:#?}",
        primary.submission_readiness
    );
    let second = full
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some("paper_second/main.tex"))
        .expect("second draft manuscript");
    assert_ne!(
        second.submission_readiness.verdict, "green",
        "draft without measurements must not be green"
    );
    assert!(!second.submission_readiness.blocking_gaps.is_empty());

    let full_summary = summarize_paper_project(&full).expect("full summary");
    assert_eq!(
        full_summary.verdict, "red",
        "primary green + secondary red must aggregate to red, not green"
    );
    let fast_summary =
        analyze_paper_project_summary(&test_overview_input("multi-paper-fast", &canon))
            .expect("fast summary");
    assert_eq!(
        fast_summary.verdict, full_summary.verdict,
        "summary and full overview must agree on aggregated verdict"
    );
    let brief_verdicts = |papers: &[PaperBriefSummary]| {
        papers
            .iter()
            .map(|p| (p.main_tex_path.clone(), p.verdict.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(
        brief_verdicts(&fast_summary.papers),
        brief_verdicts(&full_summary.papers)
    );

    // Unknown never passes: `green` + `unknown` aggregates to `unknown`.
    let mut unknown_overview = full.clone();
    let unknown_ms = unknown_overview
        .manuscripts
        .iter_mut()
        .find(|m| m.main_tex_path.as_deref() == Some("paper_second/main.tex"))
        .expect("second manuscript");
    unknown_ms.submission_readiness.verdict = "unknown".to_owned();
    unknown_ms.submission_readiness.blocking_gaps.clear();
    assert_eq!(
        summarize_paper_project(&unknown_overview)
            .expect("unknown summary")
            .verdict,
        "unknown"
    );

    assert_eq!(normalize_submission_verdict(""), "unknown");
    assert_eq!(normalize_submission_verdict("maybe"), "unknown");
    assert_eq!(
        aggregate_submission_verdicts(Vec::<&'static str>::new()),
        "unknown"
    );
    assert_eq!(aggregate_submission_verdicts(["green", ""]), "unknown");
    assert_eq!(aggregate_submission_verdicts(["green", "amber"]), "amber");
    assert_eq!(aggregate_submission_verdicts(["amber", "red"]), "red");
    assert!(submission_verdict_severity("unknown") > submission_verdict_severity("green"));
    assert_eq!(
        effective_submission_verdict("green", &["gap".to_owned()]),
        "amber"
    );
    assert_eq!(effective_submission_verdict("unknown", &[]), "unknown");
}

#[test]
fn completeness_appendix_and_experiment_evidence_gaps_are_never_budget_dropped() {
    let issues: Vec<PaperCheckIssue> = (0..8)
        .map(|i| PaperCheckIssue {
            severity: "error".to_owned(),
            code: format!("src_{i}"),
            message: format!("source check error {i}"),
            source_file: "main.tex".to_owned(),
            line: None,
            page_hint: None,
            source: "paper_check".to_owned(),
        })
        .collect();
    let health = PaperCheckHealth {
        paper_hash: None,
        simulated_review: None,
        review_score: None,
        review_venue: None,
        review_summary: None,
        review_decision: None,
        open_blocker_count: 8,
        warning_count: 0,
        passed_checks: false,
        issues,
        has_local_review_venue: false,
        has_local_review_issues: false,
    };
    let gate = VenueGateSummary {
        venue: Some("ICML 2026".to_owned()),
        stage: Some("submission".to_owned()),
        paper_type: Some("long".to_owned()),
        passed: Some(false),
        page_limit: Some(8),
        errors: (0..8).map(|i| format!("venue error {i}")).collect(),
        warnings: Vec::new(),
    };
    let figure_audit = tofu_research::research::figure_depth_audit::FigureAuditSummary {
        schema: "test".to_owned(),
        status: "passed".to_owned(),
        passed: true,
        verified: true,
        checked_figures: 1,
        unverified_figures: 0,
        blocking_errors: Vec::new(),
        warnings: Vec::new(),
        unknowns: Vec::new(),
        records: Vec::new(),
    };
    let appendix_gap = "completeness.appendix_missing: CCF-A long submission lacks an \\appendix; add a substantive >= 4-page appendix (proofs/formal details, full hyperparameters & compute, extended per-seed/ablation tables, qualitative error cases)".to_owned();
    let experiment_gap = "completeness.appendix_missing_substance: Appendix covers only 2/4 CCF-A verification pillars (missing: extended_results_or_ablations)".to_owned();
    let completeness = tofu_research::research::paper_depth::ManuscriptCompletenessAudit {
        schema: "test".to_owned(),
        active: true,
        passed: false,
        venue: "ICML 2026".to_owned(),
        page_limit: 8,
        body_pages: None,
        total_pages: None,
        last_body_page_words: None,
        body_words: 923,
        limitations_words: 0,
        limitations_share_pct: 0.0,
        limitations_inside_body: false,
        has_appendix: false,
        appendix_pages: None,
        appendix_sections: 0,
        appendix_words: 0,
        appendix_artifacts: 0,
        appendix_pillars_present: Vec::new(),
        appendix_pillars_missing: vec!["extended_results_or_ablations".to_owned()],
        section_anatomy: Vec::new(),
        blocking_errors: vec![appendix_gap.clone(), experiment_gap.clone()],
        warnings: Vec::new(),
        actionable_feedback: vec![appendix_gap.clone(), experiment_gap.clone()],
    };
    let readiness = derive_submission_readiness(
        Some("ICML 2026".to_owned()),
        Some(2026),
        &health,
        "compiled",
        true,
        Some(&gate),
        &figure_audit,
        Some(&completeness),
        None,
    );
    assert_eq!(readiness.verdict, "red");
    assert!(
        readiness
            .blocking_gaps
            .iter()
            .any(|g| g.contains("completeness.appendix_missing")),
        "appendix gap dropped: {:#?}",
        readiness.blocking_gaps
    );
    assert!(
        readiness
            .blocking_gaps
            .iter()
            .any(|g| g.contains("extended_results_or_ablations")),
        "experiment evidence gap dropped: {:#?}",
        readiness.blocking_gaps
    );
    assert!(
        readiness
            .next_actions
            .iter()
            .any(|a| a.contains("completeness.appendix_missing")),
        "appendix next action dropped: {:#?}",
        readiness.next_actions
    );
    assert!(
        readiness
            .next_actions
            .iter()
            .any(|a| a.contains("extended_results_or_ablations")),
        "experiment evidence next action dropped: {:#?}",
        readiness.next_actions
    );
}

fn panel_test_receipt(
    main_pdf_sha: &str,
    manuscript_rel: &str,
    venue: &str,
) -> tofu_research::research::iteration::MultiModelPanelReceipt {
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
    tofu_research::research::iteration::evaluate_multi_model_panel(
        venue,
        main_pdf_sha,
        manuscript_rel,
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
    )
}

/// Fixture: subdirectory manuscript with a verified external figure, a
/// negative local review (reject, no blockers) and a SHA-bound accepted
/// panel receipt that currently turns the verdict green.
fn write_panel_receipt_fixture(
    tmp: &TempDir,
    meta_venue: &str,
) -> (
    std::path::PathBuf,
    tofu_research::research::iteration::MultiModelPanelReceipt,
) {
    let meta = format!(
        r#"{{"venue":"{meta_venue}","stage":"submission","paper_type":"long","entry_tex":"main.tex"}}"#
    );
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
    write_paper_fixture(
        tmp.path(),
        "paper/paper_review.json",
        r#"{"venue":"ICML 2026","overall_rating":"3/10","decision":"reject","summary":"The claim is unsupported."}"#,
    );
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let fig_sha =
        crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/figs/result_curve.pdf"))
            .expect("fig sha");
    let receipt_entry = crate::figure_audit_receipt::FigureAuditReceiptEntry {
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
        labels: vec!["Accuracy".to_string()],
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
    crate::figure_audit_receipt::upsert_receipt_entry(&canon.join("paper"), receipt_entry)
        .expect("write figure receipt");
    let main_pdf_sha = crate::figure_audit_receipt::sha256_file_hex(&canon.join("paper/main.pdf"))
        .expect("main pdf sha");
    let receipt = panel_test_receipt(&main_pdf_sha, "paper/main.pdf", "ICML 2026");
    write_paper_fixture(
        tmp.path(),
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&receipt).expect("receipt json"),
    );
    (canon, receipt)
}

fn manuscript_readiness<'a>(
    overview: &'a PaperProjectOverview,
    rel: &str,
) -> &'a SubmissionReadiness {
    &overview
        .manuscripts
        .iter()
        .find(|m| m.main_tex_path.as_deref() == Some(rel))
        .expect("manuscript")
        .submission_readiness
}

#[test]
fn stale_or_version_mismatched_panel_receipt_never_passes() {
    // Baseline: fresh PDF + matching manuscript + matching venue -> accepted panel overrides the local reject.
    let fresh = TempDir::new().expect("tempdir");
    let (canon, _receipt) = write_panel_receipt_fixture(&fresh, "ICML 2026");
    let base = analyze_paper_project(&test_overview_input("panel-fresh", &canon));
    let base_ms = manuscript_readiness(&base, "paper/main.tex");
    assert!(base_ms.multi_model_panel.is_some());
    assert_eq!(base_ms.verdict, "green", "{:#?}", base_ms);
    let base_summary = summarize_paper_project(&base).expect("fresh summary");
    assert_eq!(
        base_summary.review_score.as_deref(),
        Some("7.5/10"),
        "panel score must override the old 3/10 local review"
    );
    let base_fast = analyze_paper_project_summary(&test_overview_input("panel-fresh-fast", &canon))
        .expect("fresh fast summary");
    assert_eq!(
        base_fast.review_score, base_summary.review_score,
        "fast summary must report the panel 7.5/10, not the old 3/10 local score"
    );
    assert_eq!(base_fast.verdict, base_summary.verdict);

    // Version changed after the reviewed PDF: source newer than PDF -> old receipt is stale.
    let f = fs::File::options()
        .write(true)
        .open(canon.join("paper/main.tex"))
        .expect("open tex");
    f.set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(3600))
        .expect("touch source");
    let stale = analyze_paper_project(&test_overview_input("panel-stale", &canon));
    assert!(
        stale
            .manuscripts
            .iter()
            .find(|m| m.main_tex_path.as_deref() == Some("paper/main.tex"))
            .expect("stale manuscript")
            .pdf_is_stale
    );
    let stale_ms = manuscript_readiness(&stale, "paper/main.tex");
    assert!(
        stale_ms.multi_model_panel.is_none(),
        "stale panel receipt must be rejected after source version change"
    );
    assert_ne!(stale_ms.verdict, "green", "{:#?}", stale_ms);
    assert_eq!(stale_ms.verdict, "red");
    let stale_summary =
        analyze_paper_project_summary(&test_overview_input("panel-stale-fast", &canon))
            .expect("fast summary");
    assert_eq!(stale_summary.verdict, "red");
    let stale_full_summary = summarize_paper_project(&stale).expect("summary");
    assert_eq!(stale_full_summary.verdict, "red");
    assert_eq!(
        stale_summary.review_score.as_deref(),
        Some("3/10"),
        "rejected stale panel must fall back to the local 3/10 review"
    );
    assert_eq!(stale_summary.review_score, stale_full_summary.review_score);

    // Venue switched after the receipt: ICML 2026 receipt cannot govern ICML 2027.
    let switched = TempDir::new().expect("tempdir");
    let (switched_canon, _) = write_panel_receipt_fixture(&switched, "ICML 2027");
    let venue_overview =
        analyze_paper_project(&test_overview_input("panel-venue", &switched_canon));
    let venue_ms = manuscript_readiness(&venue_overview, "paper/main.tex");
    assert_eq!(venue_ms.venue.as_deref(), Some("ICML 2027"));
    assert!(
        venue_ms.multi_model_panel.is_none(),
        "receipt bound to another venue edition must not apply"
    );
    assert_ne!(venue_ms.verdict, "green", "{:#?}", venue_ms);
}

#[test]
fn panel_receipt_uses_meta_year_and_normalizes_two_and_four_digit_venue_years() {
    let tmp = TempDir::new().expect("tempdir");
    let (canon, receipt) = write_panel_receipt_fixture(&tmp, "ICML 2026");
    let meta = |venue: &str, year_json: &str| {
        format!(
            r#"{{"venue":"{venue}","year":{year_json},"stage":"submission","paper_type":"long","entry_tex":"main.tex"}}"#
        )
    };
    let analyze_panel = |id: &str| {
        let ov = analyze_paper_project(&test_overview_input(id, &canon));
        let ms = manuscript_readiness(&ov, "paper/main.tex");
        (ms.multi_model_panel.is_some(), ms.verdict.clone())
    };

    // `meta.year` (venue label without a year) must govern the panel venue year:
    // an ICML 2026 receipt cannot pass for meta venue ICML + meta.year 2027.
    write_paper_fixture(
        canon.as_path(),
        "paper/.tofu_paper_meta.json",
        meta("ICML", "2027"),
    );
    let (panel_applied, verdict) = analyze_panel("panel-meta-year-mismatch");
    assert!(
        !panel_applied,
        "ICML 2027 must reject an ICML 2026 receipt resolved via meta.year"
    );
    assert_ne!(verdict, "green");

    // The same meta.year 2026 accepted (numeric and string spellings) applies the receipt.
    for year_json in ["2026", "\"2026\""] {
        write_paper_fixture(
            canon.as_path(),
            "paper/.tofu_paper_meta.json",
            meta("ICML", year_json),
        );
        let (panel_applied, _) = analyze_panel("panel-meta-year-match");
        assert!(
            panel_applied,
            "meta.year={year_json} must accept the ICML 2026 receipt"
        );
    }

    // Two-digit / apostrophe spellings unify with four-digit editions.
    let mut icml_apostrophe = receipt.clone();
    icml_apostrophe.venue = "ICML'26".to_owned();
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&icml_apostrophe).expect("json"),
    );
    write_paper_fixture(
        canon.as_path(),
        "paper/.tofu_paper_meta.json",
        meta("ICML", "2026"),
    );
    assert!(
        analyze_panel("panel-apostrophe-receipt").0,
        "ICML'26 receipt must match ICML 2026 target"
    );
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&receipt).expect("json"),
    );
    write_paper_fixture(
        canon.as_path(),
        "paper/.tofu_paper_meta.json",
        meta("ICML'26", "null"),
    );
    assert!(
        analyze_panel("panel-apostrophe-target").0,
        "ICML 2026 receipt must match ICML'26 target"
    );

    // AAAI-27 and AAAI 2027 are the same edition; AAAI 2026 is a different one.
    let mut aaai27 = receipt.clone();
    aaai27.venue = "AAAI-27".to_owned();
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&aaai27).expect("json"),
    );
    write_paper_fixture(
        canon.as_path(),
        "paper/.tofu_paper_meta.json",
        meta("AAAI 2027", "null"),
    );
    assert!(analyze_panel("panel-aaai27-match").0);
    let mut aaai26 = receipt.clone();
    aaai26.venue = "AAAI 2026".to_owned();
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&aaai26).expect("json"),
    );
    assert!(
        !analyze_panel("panel-aaai26-mismatch").0,
        "AAAI 2027 must reject an AAAI 2026 receipt"
    );
}

#[test]
fn panel_receipt_with_unknown_decision_or_wrong_manuscript_never_passes() {
    let tmp = TempDir::new().expect("tempdir");
    let (canon, receipt) = write_panel_receipt_fixture(&tmp, "ICML 2026");

    // Unrecognized consensus decision with accepted_ccfa=true is unknown, never a pass.
    let mut unknown_decision = receipt.clone();
    unknown_decision.consensus_decision = "totally_unknown_decision".to_owned();
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&unknown_decision).expect("json"),
    );
    let ov = analyze_paper_project(&test_overview_input("panel-unknown-decision", &canon));
    let ms = manuscript_readiness(&ov, "paper/main.tex");
    assert!(ms.multi_model_panel.is_none());
    assert_ne!(ms.verdict, "green", "{:#?}", ms);

    // Accepted flag contradicted by fatal flaws is incoherent, never a pass.
    let mut flawed = receipt.clone();
    flawed.fatal_flaws.push("unresolved fatal flaw".to_owned());
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&flawed).expect("json"),
    );
    let ov = analyze_paper_project(&test_overview_input("panel-flawed", &canon));
    let ms = manuscript_readiness(&ov, "paper/main.tex");
    assert!(ms.multi_model_panel.is_none());
    assert_ne!(ms.verdict, "green", "{:#?}", ms);

    // Receipt naming another manuscript cannot be reused here.
    let mut other_manuscript = receipt.clone();
    other_manuscript.manuscript_rel_path = "paper_other/main.pdf".to_owned();
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&other_manuscript).expect("json"),
    );
    let ov = analyze_paper_project(&test_overview_input("panel-other-ms", &canon));
    let ms = manuscript_readiness(&ov, "paper/main.tex");
    assert!(ms.multi_model_panel.is_none());
    assert_ne!(ms.verdict, "green", "{:#?}", ms);

    // Legacy receipt with empty manuscript identity is unknown, never a pass.
    let mut anonymous = receipt.clone();
    anonymous.manuscript_rel_path = String::new();
    write_paper_fixture(
        &canon,
        "paper/.tofu/paper_panel_review.json",
        serde_json::to_string_pretty(&anonymous).expect("json"),
    );
    let ov = analyze_paper_project(&test_overview_input("panel-anon-ms", &canon));
    let ms = manuscript_readiness(&ov, "paper/main.tex");
    assert!(ms.multi_model_panel.is_none());
    assert_ne!(ms.verdict, "green", "{:#?}", ms);
}

#[test]
fn submission_readiness_blocks_figure_audit_failures_even_when_paper_check_is_clean() {
    let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;
    let long_prose = "This deterministic pipeline summary explains every stage in a long paragraph that makes the figure unreadable without reading the caption and crowds the canvas beyond the house prose budget.";
    let prose_tex = CLEAN_ICML_TEX.replace(
        r"\node[font=\small] {Encoder};",
        &format!(r"\node[font=\small] {{{long_prose}}};"),
    );
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &prose_tex, Some(icml_meta));
    let ms = readiness_overview(&tmp);
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert_eq!(ms.check_health.warning_count, 0);
    assert_eq!(ms.submission_readiness.figure_audit.status, "failed");
    assert_eq!(
        ms.submission_readiness.verdict, "red",
        "{:#?}",
        ms.submission_readiness
    );
    assert!(ms
        .submission_readiness
        .figure_audit
        .blocking_errors
        .iter()
        .any(|e| e.contains("large_prose_block")));

    let panel_tex = CLEAN_ICML_TEX.replace(
        "\\begin{tikzpicture}\n\\node[font=\\small] {Encoder};\n\\end{tikzpicture}",
        "\\begin{tikzpicture}\n\\begin{minipage}[t]{0.05\\linewidth}\\tiny First panel\\end{minipage}\\hspace{0.01cm}\\begin{minipage}[t]{0.05\\linewidth}\\tiny Second panel\\end{minipage}\n\\end{tikzpicture}",
    );
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &panel_tex, Some(icml_meta));
    let ms = readiness_overview(&tmp);
    assert_eq!(ms.check_health.open_blocker_count, 0);
    assert_eq!(
        ms.submission_readiness.verdict, "red",
        "{:#?}",
        ms.submission_readiness
    );
    let errors = ms
        .submission_readiness
        .figure_audit
        .blocking_errors
        .join("\n");
    for code in [
        "caption_dependent_meaning",
        "narrow_panel",
        "top_aligned_panel",
        "cramped_panel",
        "font_below_house_style",
    ] {
        assert!(errors.contains(code), "missing {code}: {errors}");
    }
}

#[test]
fn submission_readiness_marks_missing_figure_metrics_unverified_and_never_green() {
    let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;
    let raster_tex = CLEAN_ICML_TEX.replace(
        "\\begin{tikzpicture}\n\\node[font=\\small] {Encoder};\n\\end{tikzpicture}",
        "\\includegraphics{figures/plot.png}",
    );
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, &raster_tex, Some(icml_meta));
    fs::create_dir_all(tmp.path().join("figures")).expect("mkdir figures");
    fs::write(tmp.path().join("figures/plot.png"), b"\x89PNG\r\n\x1a\n").expect("write png");
    let ms = readiness_overview(&tmp);
    assert_eq!(ms.submission_readiness.figure_audit.status, "unverified");
    assert!(ms.submission_readiness.figure_audit.unverified_figures > 0);
    assert_ne!(ms.submission_readiness.verdict, "green");
    assert_eq!(ms.submission_readiness.verdict, "red");
    assert!(ms
        .submission_readiness
        .figure_audit
        .blocking_errors
        .iter()
        .any(|e| e.contains("figure_quality_unverified")));
}

#[test]
fn submission_readiness_passing_figures_can_be_green() {
    let icml_meta = r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#;
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, CLEAN_ICML_TEX, Some(icml_meta));
    let ms = readiness_overview(&tmp);
    assert_eq!(ms.submission_readiness.figure_audit.status, "passed");
    assert!(ms.submission_readiness.figure_audit.passed);
    assert!(ms.submission_readiness.figure_audit.verified);
    assert_eq!(ms.submission_readiness.verdict, "green");
}

#[test]
fn submission_override_records_force_submit_without_rewriting_red_verdict() {
    let tmp = TempDir::new().expect("tempdir");
    let red_tex =
        CLEAN_ICML_TEX.replace("\\begin{document}", "\\linespread{0.9}\n\\begin{document}");
    write_readiness_fixture(
        &tmp,
        &red_tex,
        Some(r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#),
    );
    let canon = fs::canonicalize(tmp.path()).unwrap();
    let before = readiness_overview(&tmp);
    assert_eq!(before.submission_readiness.verdict, "red");
    assert!(before.submission_readiness.user_override.is_none());

    let doc = fs::canonicalize(tmp.path())
        .unwrap()
        .join(SUBMISSION_OVERRIDE_REL_PATH);
    fs::create_dir_all(doc.parent().unwrap()).expect("mkdir");
    fs::write(
        &doc,
        serde_json::to_vec(&serde_json::json!({
            "schema": SUBMISSION_OVERRIDE_SCHEMA,
            "manuscripts": {
                before.id.clone(): {
                    "force_submit": true,
                    "reason": "紧急截止，先投出去（投炸弹）",
                    "updated_at_ms": 1_700_000_001_000i64,
                }
            }
        }))
        .unwrap(),
    )
    .expect("write override");
    let overview = analyze_paper_project(&test_overview_input("override", &canon));
    let ms = overview.manuscripts.into_iter().next().expect("manuscript");
    assert_eq!(ms.submission_readiness.verdict, "red");
    let user = ms
        .submission_readiness
        .user_override
        .as_ref()
        .expect("override");
    assert!(user.force_submit);
    assert!(user.reason.contains("投炸弹"));
    assert!(ms
        .submission_readiness
        .reasons
        .iter()
        .any(|r| r.contains("force_submit=true")));
    assert!(ms
        .submission_readiness
        .next_actions
        .iter()
        .any(|a| a.contains("verdict stays red")));
}

#[test]
fn submission_readiness_passes_through_simulated_review_and_drives_red_from_rejection() {
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(
        &tmp,
        CLEAN_ICML_TEX,
        Some(r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#),
    );
    fs::create_dir_all(tmp.path().join(".tofu")).expect("mkdir .tofu");
    fs::write(
        tmp.path().join(".tofu/paper_review.json"),
        serde_json::to_vec(&serde_json::json!({
            "venue": "ICML",
            "overall_rating": "3/10",
            "summary": "The core claim is unsupported by the ablation.",
            "decision": "reject",
            "blockers": ["Main ablation table is missing."]
        }))
        .unwrap(),
    )
    .expect("write review");
    let ms = readiness_overview(&tmp);
    assert_eq!(
        ms.submission_readiness.verdict, "red",
        "{:#?}",
        ms.submission_readiness
    );
    let review = ms
        .submission_readiness
        .simulated_review
        .as_ref()
        .expect("simulated review");
    assert!(review.simulated);
    assert_eq!(review.source, "paper_review_receipt");
    assert_eq!(review.venue.as_deref(), Some("ICML"));
    assert_eq!(review.overall_score.as_deref(), Some("3/10"));
    assert_eq!(review.decision.as_deref(), Some("reject"));
    assert!(review
        .summary
        .as_deref()
        .unwrap_or("")
        .contains("unsupported"));
    assert!(review
        .weaknesses
        .iter()
        .any(|w| w.contains("ablation table")));
    assert!(ms
        .submission_readiness
        .reasons
        .iter()
        .any(|r| r.contains("simulated review")));
}

fn policy_fixture_json(document_status: &str, rules: serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "schema": "tofu.venue_submission_policies.v1",
        "document_status": document_status,
        "venues": [{
            "venue_id": "venue-a",
            "display_name": "Venue A",
            "edition": "2027",
            "status": "verified",
            "rules": rules
        }]
    })
}

fn fulfilled_rule(id: &str, limit: u32) -> serde_json::Value {
    serde_json::json!({
        "rule_id": id,
        "limit": limit,
        "counted_roles": ["first", "coauthor"],
        "counted_states": ["submitted"],
        "status": "verified"
    })
}

#[test]
fn submission_policy_summary_marks_unknown_partial_and_limit_exceeded() {
    use tofu_research::research::submission_policy::{
        AuthorIdentity, AuthorRole, HistoryEntry, LedgerAuthor, PolicyFile, SubmissionState,
    };
    let authors = vec![AuthorIdentity {
        author_id: "alice".to_owned(),
        orcid: Some("0000-0001".to_owned()),
        openreview_email: None,
    }];
    let ledger_one = vec![HistoryEntry {
        venue: "venue-a".to_owned(),
        cycle: Some("2027".to_owned()),
        authors_roles: vec![LedgerAuthor {
            author_ref: "orcid:0000-0001".to_owned(),
            role: AuthorRole::First,
        }],
        state: SubmissionState::Submitted,
    }];

    // Unknown: bundled policy is only partially verified and lacks rule data —
    // counts must stay null, never 0, and the status is never green/ok.
    let bundled =
        tofu_research::research::submission_policy::bundled_policy_file().expect("bundled policy");
    let unknown = derive_submission_policy_summary("acl-arr", &authors, &[], Some(&bundled));
    assert_eq!(unknown.status, "unknown", "{unknown:?}");
    assert!(unknown.unknown && !unknown.limit_exceeded);
    assert!(unknown
        .counts
        .iter()
        .all(|c| c["counted"].is_null() && c["status"] == "unknown"));

    // Partial: one verified rule with real counts plus one rule missing data.
    let partial_file: PolicyFile = serde_json::from_value(policy_fixture_json(
        "verified",
        serde_json::json!([
            fulfilled_rule("total", 5),
            {"rule_id": "no_limit", "status": "verified"}
        ]),
    ))
    .expect("partial fixture");
    let partial = derive_submission_policy_summary("venue-a", &authors, &[], Some(&partial_file));
    assert_eq!(partial.status, "partial", "{partial:?}");
    assert!(partial.unknown && !partial.limit_exceeded);
    assert!(partial.counts.iter().any(|c| c["counted"] == 0));
    assert!(partial.counts.iter().any(|c| c["counted"].is_null()));

    // Limit exceeded: verified rule with limit 1 and one counted submission.
    let limit_file: PolicyFile = serde_json::from_value(policy_fixture_json(
        "verified",
        serde_json::json!([fulfilled_rule("total", 1)]),
    ))
    .expect("limit fixture");
    let exceeded =
        derive_submission_policy_summary("venue-a", &authors, &ledger_one, Some(&limit_file));
    assert_eq!(exceeded.status, "limit_exceeded", "{exceeded:?}");
    assert!(exceeded.limit_exceeded && !exceeded.unknown);
    assert!(exceeded
        .findings
        .iter()
        .any(|f| f["kind"] == "limit_exceeded"));
}

#[test]
fn overview_mounts_submission_policy_only_when_venue_and_authors_exist() {
    // Venue + extracted author -> deterministic block; unknown venue policy stays unknown.
    let named_tex = CLEAN_ICML_TEX.replace("\\author{Anonymous}", "\\author{Alice Zhang}");
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(
        &tmp,
        &named_tex,
        Some(r#"{"venue":"ICML 2026","stage":"submission","paper_type":"long"}"#),
    );
    let ms = readiness_overview(&tmp);
    let policy = ms
        .submission_policy
        .as_ref()
        .expect("venue + authors must mount submission_policy");
    assert_eq!(policy.venue, "ICML 2026", "{policy:?}");
    assert_eq!(policy.status, "unknown", "{policy:?}");
    assert!(policy.unknown && !policy.limit_exceeded);
    assert!(policy
        .findings
        .iter()
        .any(|f| f["kind"] == "missing_venue_policy"));
    assert!(!policy.counts.iter().any(|c| c["counted"] == 0));

    // No venue -> no policy block (legacy overview unchanged).
    let no_venue_tex = r#"\documentclass{article}
\title{Neutral Manuscript}
\author{Alice Zhang}
\begin{document}
\maketitle
\begin{abstract}
A neutral manuscript without any venue reference.
\end{abstract}
\section{Introduction}
This paper reports readiness checks.
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}
"#;
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, no_venue_tex, None);
    let ms = readiness_overview(&tmp);
    assert!(ms.submission_policy.is_none(), "{:?}", ms.submission_policy);

    // PDF-only manuscript -> no authors -> no policy block.
    let tmp = TempDir::new().expect("tempdir");
    fs::write(tmp.path().join("paper.pdf"), sample_pdf_bytes(2)).expect("write pdf");
    let input = test_overview_input("policy-none", &fs::canonicalize(tmp.path()).unwrap());
    let overview = analyze_paper_project(&input);
    assert!(overview
        .manuscripts
        .iter()
        .all(|m| m.submission_policy.is_none()));
}

#[test]
fn recompute_submission_readiness_preserves_pdf_layout_physics_and_panel_rejection_gates() {
    let tmp = TempDir::new().expect("tempdir");
    let authored_tex = CLEAN_ICML_TEX.replace("\\author{Anonymous}", "\\author{Alice Zhang}");
    write_readiness_fixture(
        &tmp,
        &authored_tex,
        Some(r#"{"venue":"ICML 2026","year":2026,"entry_tex":"main.tex"}"#),
    );
    let mut ms = readiness_overview(&tmp);

    // 1. Failing PDF layout physics gate must remain red after recompute / cached review overlay.
    let failing_physics = crate::pdf_layout_physics::PdfLayoutPhysicsAudit {
        active: true,
        passed: false,
        total_pages: 9,
        final_body_page: Some(8),
        final_body_left_fill: Some(0.95),
        final_body_right_fill: Some(0.20),
        min_table_font_pt: Some(5.2),
        blocking_errors: vec!["[layout.float_past_body_end] Table 2 appears past body end".into()],
        ..Default::default()
    };
    apply_pdf_layout_physics_to_readiness(&mut ms.submission_readiness, &failing_physics);
    assert_eq!(ms.submission_readiness.verdict, "red");

    let positive_hint = CachedReviewHint {
        venue: Some("ICML".into()),
        review_body: "Overall: 8/10\nDecision: Accept\nSummary: Strong paper.".into(),
    };
    apply_manuscript_review(&mut ms, &positive_hint);
    assert_eq!(
        ms.submission_readiness.verdict, "red",
        "recompute_submission_readiness must NOT erase pdf_layout_physics red verdict: {:#?}",
        ms.submission_readiness
    );
    assert!(
        ms.submission_readiness
            .blocking_gaps
            .iter()
            .any(|g| g.contains("layout.float_past_body_end")),
        "blocking gaps must retain pdf_layout_physics defect: {:?}",
        ms.submission_readiness.blocking_gaps
    );
    assert!(
        ms.submission_readiness
            .next_actions
            .iter()
            .any(|a| a.contains("Fix PDF physical layout defect")),
        "next_actions must retain pdf_layout_physics action: {:?}",
        ms.submission_readiness.next_actions
    );

    // 2. Rejecting multi-model panel gate must remain red after recompute / cached review overlay.
    let mut ms2 = readiness_overview(&tmp);
    let mut rejecting_panel =
        panel_test_receipt("deadbeef".repeat(8).as_str(), "main.tex", "ICML 2026");
    rejecting_panel.consensus_decision = "reject".into();
    rejecting_panel.accepted_ccfa = false;
    rejecting_panel.fatal_flaws = vec!["Missing baseline comparison".into()];
    rejecting_panel.blocking_gaps = vec!["Panel: missing baseline comparison".into()];
    rejecting_panel.reject_reviewer_count = 2;
    rejecting_panel.rationale = "Unanimous reject due to missing baseline.".into();
    apply_verified_panel_to_readiness(&mut ms2.submission_readiness, &rejecting_panel);
    assert_eq!(ms2.submission_readiness.verdict, "red");

    apply_manuscript_review(&mut ms2, &positive_hint);
    assert_eq!(
        ms2.submission_readiness.verdict, "red",
        "recompute_submission_readiness must NOT erase rejecting multi_model_panel red verdict: {:#?}",
        ms2.submission_readiness
    );
    assert!(
        ms2.submission_readiness
            .blocking_gaps
            .iter()
            .any(|g| g.contains("missing baseline comparison")),
        "blocking gaps must retain multi_model_panel gaps: {:?}",
        ms2.submission_readiness.blocking_gaps
    );
    assert!(
        ms2.submission_readiness
            .next_actions
            .iter()
            .any(|a| a.contains("Multi-model CCF-A panel requires")),
        "next_actions must retain multi_model_panel action: {:?}",
        ms2.submission_readiness.next_actions
    );
}

#[test]
fn overfull_vbox_log_entries_are_not_misclassified_as_hbox() {
    let tmp = TempDir::new().expect("tempdir");
    write_readiness_fixture(&tmp, CLEAN_ICML_TEX, None);
    let log = "This is pdfTeX\n(./main.tex\nOverfull \\vbox (14.2pt too high) has occurred while \\output is active\n\nOverfull \\hbox (6.5pt too wide) in paragraph at lines 10--12\n\nOutput written on main.pdf (8 pages, 12345 bytes).\n";
    fs::write(tmp.path().join("main.log"), log).expect("write log");
    let ms = readiness_overview(&tmp);
    assert!(
        ms.check_health
            .issues
            .iter()
            .any(|i| i.code == "overfull_vbox" && i.message.contains("Overfull \\vbox")),
        "expected overfull_vbox diagnostic, got: {:?}",
        ms.check_health.issues
    );
    assert!(
        ms.check_health
            .issues
            .iter()
            .any(|i| i.code == "overfull_hbox" && i.message.contains("Overfull \\hbox")),
        "expected overfull_hbox diagnostic, got: {:?}",
        ms.check_health.issues
    );
}

#[test]
fn extract_panel_gutter_cm_respects_closing_brace_and_starred_hspace() {
    let non_cm = r"\hspace{0.5\linewidth}\begin{minipage}{4cm}hello\end{minipage}";
    assert_eq!(
        figure_audit::extract_panel_gutter_cm(non_cm),
        None,
        "\\hspace{{0.5\\linewidth}} followed by minipage {{4cm}} must not parse as 0.5cm"
    );
    let cm_gutter = r"\hspace{0.6cm}\begin{minipage}{4cm}hello\end{minipage}";
    assert_eq!(figure_audit::extract_panel_gutter_cm(cm_gutter), Some(0.6));
    let starred = r"\hspace*{0.4cm}\begin{minipage}{4cm}hello\end{minipage}";
    assert_eq!(figure_audit::extract_panel_gutter_cm(starred), Some(0.4));
    let tikz_sep = r"\begin{groupplot}[horizontal sep=0.75cm]a\end{groupplot}";
    assert_eq!(figure_audit::extract_panel_gutter_cm(tikz_sep), Some(0.75));
}

#[test]
fn watch_manifest_records_aux_and_submission_ledger_reads() {
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    let authored_tex = CLEAN_ICML_TEX.replace("\\author{Anonymous}", "\\author{Alice Zhang}");
    write_readiness_fixture(
        &tmp,
        &authored_tex,
        Some(r#"{"venue":"ICML 2026","year":2026,"entry_tex":"main.tex"}"#),
    );
    fs::write(canon.join("main.aux"), "\\newlabel{sec:intro}{{1}{1}}\n").expect("write aux");
    fs::create_dir_all(canon.join(".tofu")).expect("mkdir .tofu");
    fs::write(canon.join(SUBMISSION_LEDGER_REL_PATH), "[]").expect("write ledger");

    let input = test_overview_input("watch-aux-ledger", &canon);
    let (_, manifest) = analyze_paper_project_with_manifest(&input);
    let aux_path = canon.join("main.aux");
    let ledger_path = canon.join(SUBMISSION_LEDGER_REL_PATH);
    assert!(
        manifest.watched_files.iter().any(|(p, _)| p == &aux_path),
        "main.aux must be recorded in watch manifest: {:?}",
        manifest.watched_files
    );
    assert!(
        manifest
            .watched_files
            .iter()
            .any(|(p, _)| p == &ledger_path),
        "submission_ledger.json must be recorded in watch manifest: {:?}",
        manifest.watched_files
    );
    assert!(watched_stamps_unchanged(&manifest.watched_files));

    // Mutate ledger -> watch manifest must detect change.
    fs::write(&ledger_path, "[{\"venue\":\"icml-2026\"}]").expect("mutate ledger");
    assert!(
        !watched_stamps_unchanged(&manifest.watched_files),
        "mutating submission_ledger.json must invalidate watched stamps"
    );

    // Summary mode also records main.aux.
    let (_, summary_manifest) = analyze_paper_project_summary_with_manifest(&input);
    assert!(
        summary_manifest
            .watched_files
            .iter()
            .any(|(p, _)| p == &aux_path),
        "summary watch manifest must also record main.aux: {:?}",
        summary_manifest.watched_files
    );
}

#[test]
fn git_check_ignored_rel_paths_uses_double_dash_and_handles_leading_dash_paths() {
    let tmp = TempDir::new().expect("tempdir");
    let canon = fs::canonicalize(tmp.path()).expect("canon");
    if !init_test_git_repo(&canon) {
        return;
    }
    write_test_file(&canon, ".gitignore", "-ignored.tex\n*.aux\n");
    let ignored = git_check_ignored_rel_paths(
        &canon,
        &[
            "-ignored.tex".to_owned(),
            "build.aux".to_owned(),
            "-keep.tex".to_owned(),
        ],
    )
    .expect("git check-ignore succeeds");
    assert!(ignored.contains("-ignored.tex"), "{ignored:?}");
    assert!(ignored.contains("build.aux"), "{ignored:?}");
    assert!(!ignored.contains("-keep.tex"), "{ignored:?}");
    let invocations = recorded_git_invocations(&canon);
    assert!(
        invocations
            .iter()
            .any(|argv| argv.iter().any(|a| a == "check-ignore") && argv.iter().any(|a| a == "--")),
        "git check-ignore must include `--` terminator: {invocations:?}"
    );
}
