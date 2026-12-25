//! Shared TeX manuscript core & submission-readiness analysis used by BOTH
//! compact project summaries (`analyze_tex_manuscript_summary_brief` /
//! `analyze_paper_project_summary_with_manifest`) and full manuscript overviews
//! (`analyze_tex_manuscript`).
//!
//! Consolidating source expansion, title/venue/year extraction, build-artifact
//! resolution, figure-mtime staleness, `.aux` lookup, panel-receipt verification,
//! and readiness derivation into one authority prevents silent summary-vs-full
//! drift (such as `meta.year`, panel review score, figure staleness, or
//! `build/*.aux` resolution).

use super::*;

pub(super) struct SharedTexCore<'a> {
    pub(super) main_rel: String,
    pub(super) main_dir: PathBuf,
    pub(super) manuscript_id: String,
    pub(super) sources: Vec<(String, String, Option<i64>)>,
    pub(super) title: String,
    pub(super) venue_hint: Option<String>,
    pub(super) retained: Option<&'a RetainedBuildHint>,
    pub(super) workspace_pdf: Option<PathBuf>,
    pub(super) workspace_pdf_rel: Option<String>,
    pub(super) workspace_log: Option<PathBuf>,
    pub(super) synctex: Option<ParsedSyncTex>,
    pub(super) log_text: Option<String>,
    pub(super) log_errors: Vec<String>,
    pub(super) graphicspaths: Vec<String>,
    pub(super) pdf_url: Option<String>,
    pub(super) compile_status: String,
    pub(super) compiled_at_ms: Option<i64>,
    pub(super) page_count: usize,
    pub(super) pdf_is_stale: bool,
}

/// Extract the shared TeX manuscript core metadata, compile status, page count,
/// figure-asset watch manifest, and staleness flag.
///
/// When `include_synctex` is `false` (summary mode), skips `.synctex.gz`
/// decompression while keeping every other resolution step byte-for-byte
/// identical to full overview analysis.
pub(super) fn analyze_tex_manuscript_core<'a>(
    input: &'a PaperOverviewInput,
    canon_root: &Path,
    main_file: &Path,
    artifacts: &(Option<PathBuf>, Option<PathBuf>, Option<PathBuf>),
    include_synctex: bool,
    recorder: &mut WatchRecorder,
) -> Option<SharedTexCore<'a>> {
    let main_rel = path_to_posix(canon_root, main_file)?;
    let main_dir = main_file.parent().unwrap_or(canon_root).to_path_buf();
    record_build_dirs(canon_root, &main_dir, recorder);
    let sources = expand_manuscript_sources(canon_root, main_file, recorder);
    if sources.is_empty() {
        return None;
    }

    let main_raw = &sources[0].1;
    let combined_raw_owned = (sources.len() > 1).then(|| {
        sources
            .iter()
            .map(|(_, raw, _)| raw.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    });
    let title = extract_manuscript_title(
        main_raw,
        Some(combined_raw_owned.as_deref().unwrap_or(main_raw)),
    )
    .unwrap_or_else(|| {
        if main_rel.contains('/') {
            main_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&input.project_name)
                .to_owned()
        } else {
            input.project_name.clone()
        }
    });
    let venue_hint = detect_venue_hint(main_raw);
    let retained = input
        .retained_builds
        .iter()
        .find(|b| b.main_file == main_rel);
    let (workspace_pdf, workspace_log, workspace_synctex) = artifacts;
    if let Some(p) = workspace_pdf.as_deref() {
        recorder.record_file(p);
    }
    if let Some(l) = workspace_log.as_deref() {
        recorder.record_file(l);
    }
    let synctex = if include_synctex {
        if let Some(s) = workspace_synctex.as_deref() {
            recorder.record_file(s);
        }
        workspace_synctex
            .as_deref()
            .and_then(|p| load_synctex(canon_root, p))
    } else {
        None
    };

    let log_text = workspace_log
        .as_deref()
        .and_then(|p| safe_read_file_inside(canon_root, p))
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let log_errors = log_text
        .as_deref()
        .map(|t| extract_latex_errors(t, 12))
        .unwrap_or_default();
    let workspace_pdf_rel = workspace_pdf
        .as_deref()
        .and_then(|p| path_to_posix(canon_root, p));
    let workspace_pdf_mtime = workspace_pdf.as_deref().and_then(file_mtime_ms);
    let known_pages_from_aux = synctex
        .as_ref()
        .and_then(|s| usize::try_from(s.max_page).ok())
        .filter(|&p| p > 0)
        .or_else(|| {
            pages_from_log_text(log_text.as_deref())
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&p| p > 0)
        });
    let workspace_pdf_pages =
        read_workspace_pdf_pages(canon_root, workspace_pdf.as_deref(), known_pages_from_aux);

    let graphicspaths = parse_graphicspaths(&sources);
    let newest_source_mtime =
        sources
            .iter()
            .filter_map(|(_, _, m)| *m)
            .max()
            .max(record_figure_asset_files(
                canon_root,
                &main_dir,
                &sources,
                &graphicspaths,
                recorder,
            ));

    let (pdf_url, compile_status, compiled_at_ms, page_count) = resolve_compile_status_and_pages(
        &input.asset_url_prefix,
        retained,
        workspace_pdf_rel.as_deref(),
        workspace_pdf_mtime,
        workspace_pdf_pages,
        workspace_log.as_deref(),
        log_text.as_deref(),
        &log_errors,
        synctex.as_ref(),
    );
    let pdf_is_stale = match (newest_source_mtime, compiled_at_ms) {
        (Some(src_ms), Some(pdf_ms)) => src_ms > pdf_ms + 1_000,
        _ => false,
    };

    Some(SharedTexCore {
        manuscript_id: stable_manuscript_id(&main_rel),
        main_rel,
        main_dir,
        sources,
        title,
        venue_hint,
        retained,
        workspace_pdf: workspace_pdf.clone(),
        workspace_pdf_rel,
        workspace_log: workspace_log.clone(),
        synctex,
        log_text,
        log_errors,
        graphicspaths,
        pdf_url,
        compile_status,
        compiled_at_ms,
        page_count,
        pdf_is_stale,
    })
}

pub(super) struct SharedTexReadiness {
    pub(super) submission_venue: Option<String>,
    pub(super) submission_readiness: SubmissionReadiness,
}

/// Evaluate `.tofu_paper_meta.json`, `.aux`/PDF text, venue + year gate,
/// figure audit receipts, verified multi-model panel review override (mutating
/// `check_health`), user overrides, optional PDF layout physics, and final
/// `PaperSubmissionReadiness` through one shared path for both summary and
/// full overview modes.
#[allow(clippy::too_many_arguments)]
pub(super) fn evaluate_tex_manuscript_readiness(
    canon_root: &Path,
    main_dir: &Path,
    main_rel: &str,
    manuscript_id: &str,
    venue_hint: Option<&str>,
    compile_status: &str,
    pdf_is_stale: bool,
    sources: &[(String, String, Option<i64>)],
    tex_pairs: &[(String, String)],
    graphicspaths: &[String],
    figures: &[PaperVisualAsset],
    workspace_log: Option<&Path>,
    log_text: Option<&str>,
    workspace_pdf: Option<&Path>,
    check_health: &mut PaperCheckHealth,
    include_pdf_layout_physics: bool,
    recorder: &mut WatchRecorder,
) -> SharedTexReadiness {
    let figure_audit = audit_overview_figures_with_receipts(
        Some(canon_root),
        Some(main_dir),
        Some(main_rel),
        graphicspaths,
        sources,
        figures,
        Some(recorder),
    );
    let meta = load_paper_meta_for(canon_root, main_dir, main_rel, recorder);
    let main_raw = sources
        .first()
        .map(|(_, raw, _)| raw.as_str())
        .unwrap_or("");
    let aux_text = workspace_log
        .map(|p| p.with_extension("aux"))
        .and_then(|p| {
            recorder.record_file(&p);
            safe_read_file_inside(canon_root, &p)
        })
        .or_else(|| {
            let stem = Path::new(main_rel).file_stem()?.to_str()?;
            let aux_path = main_dir.join(format!("{stem}.aux"));
            recorder.record_file(&aux_path);
            safe_read_file_inside(canon_root, &aux_path)
        })
        .map(|b| String::from_utf8_lossy(&b).into_owned());
    let pdf_plain_text = workspace_pdf
        .and_then(|p| safe_read_file_inside(canon_root, p))
        .and_then(|bytes| crate::pdf_text::extract_manuscript_text(&bytes));
    let (submission_venue, submission_year, venue_policy, completeness_audit) = compute_venue_gate(
        &meta,
        venue_hint,
        main_raw,
        tex_pairs,
        log_text,
        aux_text.as_deref(),
        pdf_plain_text.as_deref(),
    );
    // Panel verification runs after venue + year resolution so a stale source
    // version or a switched target venue/year cannot apply an old receipt.
    let verified_panel = load_verified_panel_review(
        canon_root,
        main_dir,
        workspace_pdf,
        pdf_is_stale,
        submission_venue.as_deref(),
        submission_year,
        Some(main_rel),
        recorder,
    );
    if let Some(ref panel) = verified_panel {
        apply_panel_review_to_check_health(check_health, panel);
    }
    let overrides = load_submission_overrides(canon_root, recorder);
    let mut submission_readiness = derive_submission_readiness(
        submission_venue.clone(),
        submission_year,
        check_health,
        compile_status,
        true,
        venue_policy.as_ref(),
        &figure_audit,
        completeness_audit.as_ref(),
        overrides.get(manuscript_id).cloned(),
    );
    if include_pdf_layout_physics {
        if let Some(pdf_abs) = workspace_pdf {
            let venue_for_phys = submission_venue.as_deref().or(venue_hint).unwrap_or("");
            let page_lim = venue_policy
                .as_ref()
                .and_then(|v| v.page_limit)
                .or_else(|| completeness_audit.as_ref().map(|c| c.page_limit as u32))
                .unwrap_or(8);
            let body_end_p = completeness_audit
                .as_ref()
                .and_then(|c| c.body_pages)
                .map(|p| p as u32);
            let app_start_p = aux_text.as_deref().and_then(|aux| {
                let marker = "\\newlabel{tofu-pipeline-appendix-start}{{";
                let idx = aux.find(marker)?;
                let rest = &aux[idx + marker.len()..];
                let sep = rest.find("}{")?;
                let after_sep = &rest[sep + 2..];
                let end = after_sep.find('}')?;
                after_sep[..end].trim().parse::<u32>().ok()
            });
            if let Some(phys) = crate::pdf_layout_physics::audit_pdf_file_layout_physics(
                pdf_abs,
                venue_for_phys,
                page_lim,
                body_end_p,
                app_start_p,
            ) {
                apply_pdf_layout_physics_to_readiness(&mut submission_readiness, &phys);
            }
        }
    }
    if let Some(ref panel) = verified_panel {
        apply_verified_panel_to_readiness(&mut submission_readiness, panel);
    }

    SharedTexReadiness {
        submission_venue,
        submission_readiness,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn make_temp_project(label: &str) -> PathBuf {
        let unique = format!(
            "tofu-paper-shared-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let dir = std::env::temp_dir().join(unique);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn summary_and_full_overview_share_single_venue_year_aux_and_stale_analysis() {
        let root = make_temp_project("parity");
        let paper_dir = root.join("paper");
        let build_dir = paper_dir.join("build");
        fs::create_dir_all(&build_dir).unwrap();

        fs::write(
            paper_dir.join("main.tex"),
            r"\documentclass{article}
\title{Unified Manuscript Analysis}
\begin{document}
\maketitle
\begin{abstract}Short abstract.\end{abstract}
\section{Introduction}
Hello world.
\end{document}
",
        )
        .unwrap();
        fs::write(
            paper_dir.join(".tofu_paper_meta.json"),
            r#"{"venue":"NeurIPS","year":"2026","stage":"submission","paper_type":"long","entry_tex":"main.tex"}"#,
        )
        .unwrap();
        fs::write(
            build_dir.join("main.log"),
            "This is pdfTeX\n**main.tex\nOutput written on main.pdf (8 pages, 12345 bytes).\n",
        )
        .unwrap();
        fs::write(
            build_dir.join("main.aux"),
            "\\relax\n\\newlabel{sec:intro}{{1}{1}}\n",
        )
        .unwrap();
        fs::write(
            build_dir.join("main.pdf"),
            b"%PDF-1.4\n1 0 obj<<>>endobj\ntrailer<<>>\n%%EOF\n",
        )
        .unwrap();

        let input = PaperOverviewInput {
            project_id: "proj-parity".into(),
            project_name: "Parity".into(),
            project_path: root.clone(),
            asset_url_prefix: "/api/paper/asset".into(),
            retained_builds: Vec::new(),
            cached_review: None,
            now_ms: 1_700_000_000_000,
        };

        let full = analyze_paper_project(&input);
        let full_summary = summarize_paper_project(&full).expect("full summary");
        let fast_summary = analyze_paper_project_summary(&input).expect("fast summary");

        assert_eq!(fast_summary.title, full_summary.title);
        assert_eq!(fast_summary.compile_status, full_summary.compile_status);
        assert_eq!(fast_summary.page_count, full_summary.page_count);
        assert_eq!(fast_summary.pdf_is_stale, full_summary.pdf_is_stale);
        assert_eq!(fast_summary.review_score, full_summary.review_score);
        assert_eq!(fast_summary.verdict, full_summary.verdict);
        assert_eq!(fast_summary.papers.len(), full_summary.papers.len());
        assert_eq!(
            fast_summary.papers[0].target_venue,
            full_summary.papers[0].target_venue
        );
        assert_eq!(
            fast_summary.papers[0].verdict,
            full_summary.papers[0].verdict
        );

        let _ = fs::remove_dir_all(&root);
    }
}
