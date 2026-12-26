use super::*;

#[test]
fn extract_tex_title_handles_nested_texorpdfstring_and_formatting() {
    let tex = r"\icmltitle{Why Epoch-Rescaled Allocation Fails:\texorpdfstring{\\}{ }A \textbf{Causal} Audit of Training Schedules}
\begin{abstract}We study allocation.\end{abstract}";
    let (title, abs) = extract_tex_title_and_abstract(tex);
    assert_eq!(
        title,
        "Why Epoch-Rescaled Allocation Fails: A Causal Audit of Training Schedules"
    );
    assert_eq!(abs, "We study allocation.");
}

#[test]
fn parse_arxiv_atom_records_extracts_id_title_abstract_and_year() {
    let xml = r#"<feed>
      <entry>
        <id>http://arxiv.org/abs/2504.12345v2</id>
        <published>2025-04-18T12:00:00Z</published>
        <title>  Sparse Routing   for Long Contexts </title>
        <summary>We propose an exact routing mechanism.</summary>
      </entry>
    </feed>"#;
    let rows = parse_arxiv_atom_records(xml);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["arxiv_id"], "2504.12345");
    assert_eq!(rows[0]["title"], "Sparse Routing for Long Contexts");
    assert_eq!(rows[0]["year"], 2025);
    assert_eq!(
        rows[0]["abstract"],
        "We propose an exact routing mechanism."
    );
}

#[test]
fn restart_from_scratch_archives_generation_writes_post_mortem_and_advances_ledger() {
    let tmp = tempfile::tempdir().unwrap();
    let paper_dir = tmp.path().join("paper");
    std::fs::create_dir_all(paper_dir.join("sections")).unwrap();
    std::fs::write(
        paper_dir.join("main.tex"),
        "\\documentclass{article}\n\\begin{document}v1\\end{document}",
    )
    .unwrap();
    std::fs::write(paper_dir.join("sections/intro.tex"), "Draft intro").unwrap();
    std::fs::write(
        paper_dir.join(".tofu_paper_meta.json"),
        r#"{"venue":"ICML 2027","entry_tex":"main.tex"}"#,
    )
    .unwrap();

    let web_cfg = WebToolConfig::default();
    let cancel = CancelToken::new();
    let ctx = PaperPanelContext {
        visual_memo: None,
        workspace: tmp.path(),
        owner_user_id: 1,
        tenant_id: "default",
        conversation_id: "conv-test-panel",
        storage_client: None,
        data_root: None,
        oauth_manager: None,
        circuit_breaker: None,
        current_model: None,
        web_config: &web_cfg,
        cancel: &cancel,
    };
    let out_str = run_paper_panel_review(
        &ctx,
        &json!({
            "action": "restart_from_scratch",
            "project_dir": "paper",
            "reason": "Novelty preempted by concurrent ICML 2026 method; pivoting to exact causal bf16 quantization invariant.",
            "lessons_learned": ["Must run novelty prosecution before drafting.", "Need mechanistic causal intervention."],
            "new_direction": "Causal BF16 Rounding Conservation Law"
        }),
    )
    .expect("restart_from_scratch should succeed without model calls");
    let out: Value = serde_json::from_str(&out_str).unwrap();
    assert_eq!(out["ok"], true);
    assert_eq!(out["archived_generation"], 1);
    assert_eq!(out["new_generation"], 2);
    assert!(paper_dir
        .join(".tofu/paper_generations/gen_1/main.tex")
        .is_file());
    assert!(paper_dir
        .join(".tofu/paper_generations/gen_1/sections/intro.tex")
        .is_file());
    assert!(paper_dir
        .join(".tofu/paper_generations/gen_1/post_mortem.json")
        .is_file());
    assert!(paper_dir
        .join(".tofu/paper_generations/gen_1/rebuild_contract.json")
        .is_file());
    assert!(paper_dir
        .join(".tofu/paper_exemplar_dossier.json")
        .is_file());

    // `study_exemplars` (offline mode) produces domain-matched 22-paper targets & 4-category recipes.
    let study_raw = run_paper_panel_review(
        &ctx,
        &json!({
            "action": "study_exemplars",
            "project_dir": "paper",
            "title": "Scale-Calibrated Sub-Kilobyte Document Addressing for Compact RAG",
            "abstract": "We study sparse retrieval addressing and abstention.",
            "fetch_live": false
        }),
    )
    .expect("study_exemplars offline should succeed");
    let study_v: Value = serde_json::from_str(&study_raw).unwrap();
    assert_eq!(study_v["ok"], true);
    assert_eq!(
        study_v["dossier"]["four_figure_categories"]
            .as_array()
            .map_or(0, Vec::len),
        4
    );

    let ledger: IterationLedger = serde_json::from_slice(
        &std::fs::read(paper_dir.join(".tofu/paper_iteration_ledger.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(ledger.current_generation, 2);
    assert_eq!(ledger.post_mortems.len(), 1);
    assert_eq!(
        ledger.post_mortems[0].new_direction_hypothesis,
        "Causal BF16 Rounding Conservation Law"
    );
}

#[test]
fn extract_included_figure_paths_collects_main_and_input_figures() {
    let tmp = tempfile::tempdir().unwrap();
    let paper = tmp.path().join("paper");
    std::fs::create_dir_all(paper.join("figs")).unwrap();
    std::fs::create_dir_all(paper.join("sections")).unwrap();
    std::fs::write(paper.join("figs/fig1.pdf"), b"%PDF-1.4\n").unwrap();
    std::fs::write(paper.join("figs/fig2.pdf"), b"%PDF-1.4\n").unwrap();
    std::fs::write(
        paper.join("sections/results.tex"),
        "\\includegraphics[width=\\textwidth]{figs/fig2.pdf}\n",
    )
    .unwrap();
    std::fs::write(
        paper.join("main.tex"),
        "% \\includegraphics{figs/ignored.pdf}\n\\includegraphics[width=\\textwidth]{figs/fig1}\n\\input{sections/results}\n",
    )
    .unwrap();
    let figs = extract_included_figure_paths(&paper, &paper.join("main.tex"));
    assert_eq!(
        figs,
        vec![paper.join("figs/fig1.pdf"), paper.join("figs/fig2.pdf")]
    );
}

#[test]
fn extract_tex_from_arxiv_eprint_bytes_expands_gzipped_tar_inputs() {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write as _;

    fn append_tar_entry(buf: &mut Vec<u8>, name: &str, data: &[u8]) {
        let mut hdr = [0u8; 512];
        let nb = name.as_bytes();
        hdr[..nb.len().min(100)].copy_from_slice(&nb[..nb.len().min(100)]);
        hdr[100..107].copy_from_slice(b"0000644");
        let size_oct = format!("{:011o}", data.len());
        hdr[124..135].copy_from_slice(size_oct.as_bytes());
        hdr[156] = b'0';
        hdr[257..262].copy_from_slice(b"ustar");
        buf.extend_from_slice(&hdr);
        buf.extend_from_slice(data);
        let pad = (512 - (data.len() % 512)) % 512;
        buf.resize(buf.len() + pad, 0);
    }

    let mut tar = Vec::new();
    append_tar_entry(
        &mut tar,
        "main.tex",
        br"\documentclass{article}\begin{document}\begin{abstract}Clean summary.\end{abstract}\input{sections/intro}\end{document}",
    );
    append_tar_entry(
        &mut tar,
        "sections/intro.tex",
        br"\section{Introduction}We present our method.",
    );
    tar.resize(tar.len() + 1024, 0);

    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(&tar).unwrap();
    let gz_bytes = enc.finish().unwrap();

    let expanded = extract_tex_from_arxiv_eprint_bytes(&gz_bytes).expect("must extract tex");
    assert!(expanded.contains("Clean summary."));
    assert!(expanded.contains("We present our method."));
}

#[test]
fn missing_manuscript_placeholder_is_detected_and_normal_reject_is_preserved() {
    let base_dims = PanelDimensionScores {
        novelty_and_thesis: 1.0,
        literature_and_positioning: 1.0,
        technical_soundness: 1.0,
        experimental_rigor: 1.0,
        analysis_and_insight: 1.0,
        figures_and_visual_clarity: 1.0,
        writing_and_layout: 1.0,
    };
    let placeholder = PanelReviewerVerdict {
        reviewer_id: "R2".into(),
        role: "soundness".into(),
        model_id: "subq-savant-1.4".into(),
        creator_family: "opencode".into(),
        provider_id: None,
        vision_inspected: true,
        venue_overall: 1.0,
        confidence: 1.0,
        decision: "borderline_reject".into(),
        novelty_verdict: NoveltyVerdict::FatallyFlawed,
        dimensions: base_dims.clone(),
        section_audits: BTreeMap::new(),
        strengths: vec![],
        fatal_flaws: vec![
            "No reviewable manuscript content is evidenced in the provided material.".into(),
        ],
        major_weaknesses: vec![],
        minor_weaknesses: vec![],
        missing_references: vec![],
        recommended_action: Some(IterationAction::RestartFromScratch),
        summary: "No paper was submitted for review.".into(),
    };
    assert!(is_missing_manuscript_placeholder(&placeholder));

    let absent_placeholder = PanelReviewerVerdict {
        model_id: "deepseek-v4.1-flash-1214".into(),
        vision_inspected: false,
        decision: "reject".into(),
        fatal_flaws: vec![
            "The manuscript is absent: no abstract, body sections, figures, tables, references, or appendix were provided, making the submission impossible to evaluate against CCF-A standards.".into(),
        ],
        summary: "No manuscript, figures, tables, references, or experimental details were included in the submission.".into(),
        ..placeholder.clone()
    };
    assert!(is_missing_manuscript_placeholder(&absent_placeholder));

    let real_reject = PanelReviewerVerdict {
        fatal_flaws: vec!["Confounded horizon truncation across reasoning arms.".into()],
        summary: "Clear writing but horizon confound weakens empirical attribution.".into(),
        ..placeholder
    };
    assert!(!is_missing_manuscript_placeholder(&real_reject));
}

#[test]
fn missing_image_placeholder_and_degraded_novelty_guard_work_cleanly() {
    assert!(is_missing_image_placeholder(&json!({
        "reconstructed_mechanism": "Cannot assess because no image was provided.",
        "ambiguities": ["No figure provided"]
    })));
    assert!(!is_missing_image_placeholder(&json!({
        "reconstructed_mechanism": "Two-stage schema disclosure cuts prompt bloat by 71%.",
        "ambiguities": ["Legend font slightly dense"]
    })));

    let mut v = json!({
        "collision_severity": "fatal",
        "verdict": "Unable to verify novelty because 0 papers retrieved."
    });
    cap_degraded_retrieval_prosecution(&mut v);
    assert_eq!(v["collision_severity"], "inconclusive");
    assert_eq!(v["retrieval_degraded"], true);

    let rq = build_relaxed_topic_query(
        "Two-Stage Lossless Schema Disclosure for Large-Catalog LLM Tool Calling",
        "We reduce context bloat in tool calling.",
    );
    assert!(rq.contains("Schema") && rq.contains("Disclosure"));
}

#[test]
fn panel_snapshot_diff_tracks_uncommitted_manuscript_revisions() {
    const {
        assert!(PANEL_REVIEW_MAX_TOKENS >= 16_384);
        assert!(PANEL_SAC_MAX_TOKENS >= 16_384);
    }

    let dir = tempfile::tempdir().expect("tempdir");
    std::fs::create_dir_all(dir.path().join("figures")).expect("figures dir");
    std::fs::write(dir.path().join("main.tex"), "line1\nline2\n").expect("write main");
    std::fs::write(dir.path().join("figures/fig1.pdf"), b"%PDF-1.4 v1").expect("write fig1");

    save_panel_review_snapshot(dir.path());
    let unchanged = capture_git_diff_stat(dir.path());
    assert!(unchanged.contains("no manuscript .tex/.bib/.pdf changes"));

    std::fs::write(
        dir.path().join("main.tex"),
        "line1\nline2\nline3\nline4\nline5\n",
    )
    .expect("update main");
    std::fs::write(dir.path().join("figures/fig1.pdf"), b"%PDF-1.4 v2-updated")
        .expect("update fig1");

    let diff = capture_git_diff_stat(dir.path());
    assert!(diff.contains("main.tex | MODIFIED (2 -> 5 lines, delta +3 lines"));
    assert!(diff.contains("figures/fig1.pdf | MODIFIED (binary sha changed"));
}

#[test]
fn panel_model_selection_helpers_honor_ac_model_exclude_models_and_singular_model() {
    let args = json!({
        "models": ["gpt-6.1-terra", "claude-sonnet-5-5"],
        "model": "gemini-4-helium",
        "ac_model": "claude-sonnet-5-5",
        "exclude_models": ["gemini-3.6-flash", "qwen4-max"],
        "exclude_model": "gpt-5.6"
    });
    let req = parse_requested_models_with_single(&args);
    assert_eq!(
        req,
        vec![
            "gpt-6.1-terra".to_string(),
            "claude-sonnet-5-5".to_string(),
            "gemini-4-helium".to_string(),
        ]
    );
    assert_eq!(
        parse_explicit_ac_model(&args).as_deref(),
        Some("claude-sonnet-5-5")
    );
    assert_eq!(
        parse_explicit_ac_model(&json!({"chair_model": "gpt-6.1-terra"})).as_deref(),
        Some("gpt-6.1-terra")
    );
    let excluded = parse_excluded_model_set(&args);
    assert!(model_is_excluded("gemini-3.6-flash", &excluded));
    assert!(model_is_excluded("models/gemini-3.6-flash", &excluded));
    assert!(model_is_excluded("qwen4-max", &excluded));
    assert!(model_is_excluded("gpt-5.6", &excluded));
    assert!(!model_is_excluded("gpt-6.1-terra", &excluded));
}

#[test]
fn novelty_audit_queries_scope_to_computer_science_and_trim_overconstrained_arxiv_terms() {
    assert!(is_cs_ai_venue("ACL 2027"));
    assert!(is_cs_ai_venue("ICML 2027"));
    assert!(!is_cs_ai_venue("Nature Physics"));

    let oa_cs = build_openalex_works_url("self-doubt answer flips reasoning", 8, true);
    assert!(oa_cs.contains("filter=primary_topic.field.id:17"));
    let oa_non_cs = build_openalex_works_url("astrophysics criticality", 8, false);
    assert!(!oa_non_cs.contains("primary_topic.field.id:17"));

    let ax_cs = build_arxiv_search_url(
        "Diagnosing Self-Doubt Answer Flips and Verifier-Free Convergence Stopping survey benchmark",
        6,
        true,
    )
    .expect("arxiv url");
    assert!(ax_cs.contains("cat:cs.CL"));
    assert!(!ax_cs.contains("all:survey"));
    assert!(!ax_cs.contains("all:benchmark"));
    assert_eq!(ax_cs.matches("all:").count(), 4);
}

#[test]
fn triage_ledger_and_pivot_archive_and_reset_stale_issue_ledgers() {
    let tmp = tempfile::tempdir().unwrap();
    let paper_dir = tmp.path().join("paper");
    std::fs::create_dir_all(paper_dir.join(".tofu")).unwrap();
    std::fs::write(
        paper_dir.join("main.tex"),
        "\\documentclass{article}\n\\begin{document}v1\\end{document}",
    )
    .unwrap();
    std::fs::write(
        paper_dir.join(".tofu_paper_meta.json"),
        r#"{"venue":"ACL 2027","entry_tex":"main.tex"}"#,
    )
    .unwrap();

    // Seed a bloated issue ledger with semantic duplicates and obsolete items.
    let mut ledger = PaperIssueLedger::new("paper/main.pdf");
    ledger
        .issues
        .push(tofu_research::research::iteration::PaperIssueItem {
            id: "ISS-001".into(),
            severity: "fatal".into(),
            summary: "Missing ToolHop factorial evaluation in main experiments table".into(),
            opened_in_pdf_sha256: "old1".into(),
            opened_at_ms: 10,
            last_seen_at_ms: 10,
            status: PaperIssueStatus::Open,
            last_author_response: None,
            last_reviewer_verdict_note: None,
            resolved_in_pdf_sha256: None,
        });
    ledger
        .issues
        .push(tofu_research::research::iteration::PaperIssueItem {
            id: "ISS-002".into(),
            severity: "fatal".into(),
            summary: "ToolHop factorial evaluation is missing from the main experiments table"
                .into(),
            opened_in_pdf_sha256: "old2".into(),
            opened_at_ms: 20,
            last_seen_at_ms: 20,
            status: PaperIssueStatus::Open,
            last_author_response: None,
            last_reviewer_verdict_note: None,
            resolved_in_pdf_sha256: None,
        });
    ledger.next_issue_seq = 3;
    write_json_atomic(
        &paper_dir.join(".tofu/issue_ledger.json"),
        &serde_json::to_value(&ledger).unwrap(),
    )
    .unwrap();

    let web_cfg = WebToolConfig::default();
    let cancel = CancelToken::new();
    let ctx = PaperPanelContext {
        visual_memo: None,
        workspace: tmp.path(),
        owner_user_id: 1,
        tenant_id: "default",
        conversation_id: "conv-triage",
        storage_client: None,
        data_root: None,
        oauth_manager: None,
        circuit_breaker: None,
        current_model: None,
        web_config: &web_cfg,
        cancel: &cancel,
    };

    let triaged: Value = serde_json::from_str(
        &run_paper_panel_review(
            &ctx,
            &json!({"action": "triage_ledger", "project_dir": "paper"}),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(triaged["ok"], true);
    assert_eq!(triaged["open_before"], 2);
    assert_eq!(triaged["retired_count"], 1);
    assert_eq!(triaged["open_after"], 1);

    // Pivot must archive issue_ledger.json into gen_1 and reset live issue_ledger.json cleanly.
    let pivoted: Value = serde_json::from_str(
        &run_paper_panel_review(
            &ctx,
            &json!({
                "action": "pivot",
                "project_dir": "paper",
                "new_direction_hypothesis": "Re-anchored diagnostic thesis"
            }),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(pivoted["ok"], true);
    assert!(paper_dir
        .join(".tofu/paper_generations/gen_1/issue_ledger.json")
        .is_file());
    let live_after: PaperIssueLedger =
        serde_json::from_slice(&std::fs::read(paper_dir.join(".tofu/issue_ledger.json")).unwrap())
            .unwrap();
    assert!(live_after.open_issues().is_empty());
}

#[test]
fn figure_grounded_excerpt_retains_downstream_appendix_tables() {
    let mut big = "A".repeat(30_000);
    big.push_str("\n\\appendix\n\\begin{table}\\caption{Shared Closed}\\begin{tabular}{lc}CS-b512 & 55.76\\%\\\\\\end{tabular}\\end{table}\n");
    let excerpt = build_figure_grounded_excerpt(&big);
    assert!(excerpt.contains("55.76\\%"));
}
