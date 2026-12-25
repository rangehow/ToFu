use super::*;

#[test]
fn shipped_catalogue_validates() {
    let catalogue = shipped_catalogue();
    let errors = validate_catalogue(&catalogue);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn resolve_pinned_and_refusals() {
    let catalogue = shipped_catalogue();
    let resolved = resolve_edition(
        "icml",
        Some(&json!(2027)),
        None,
        None,
        "submission",
        None,
        &catalogue,
    )
    .unwrap();
    assert_eq!(resolved["submission_ready"], true);
    assert_eq!(resolved["edition"]["id"], "icml-2027");
    assert!(resolved["page_limit"].is_number(), "{resolved}");
    // Unpinned/unverified future years refuse without draft_on.
    let unpinned_err = resolve_edition(
        "neurips",
        Some(&json!(2027)),
        None,
        None,
        "submission",
        None,
        &catalogue,
    )
    .unwrap_err();
    assert_eq!(unpinned_err.error_type, "TemplateRefused");
    assert!(
        unpinned_err.message.contains("2027"),
        "unexpected unpinned error: {}",
        unpinned_err.message
    );
    // Missing year for a per-year venue refuses.
    let missing_year_err =
        resolve_edition("icml", None, None, None, "submission", None, &catalogue).unwrap_err();
    assert_eq!(missing_year_err.error_type, "TemplateRefused");
    assert!(
        missing_year_err.message.to_lowercase().contains("year"),
        "unexpected missing-year error: {}",
        missing_year_err.message
    );
    // Draft-on an earlier pinned edition labels not submission-ready.
    let draft = resolve_edition(
        "neurips",
        Some(&json!(2027)),
        None,
        None,
        "submission",
        Some("neurips-2026"),
        &catalogue,
    )
    .unwrap();
    assert_eq!(draft["submission_ready"], false);
    assert!(
        draft["draft_label"]
            .as_str()
            .unwrap_or("")
            .contains("DRAFT"),
        "{draft}"
    );
}

#[test]
fn frame_main_tex_and_fallback_emit_body_end_label() {
    let kit = json!({
        "stage": "submission",
        "track_option": "main",
        "files": { "neurips_2026.sty": "abc" }
    });
    let tex = frame_main_tex(
        "neurips",
        &kit,
        "Sample Title",
        "Anonymous",
        "Abstract body.",
        "\\section{Introduction}\nHello.",
        "refs",
        "% extra",
    )
    .unwrap();
    assert!(tex.contains("\\usepackage[main]{neurips_2026}"));
    assert!(tex.contains(BODY_END_LABEL));
    assert!(tex.contains("\\bibliography{refs}"));

    let fallback = frame_fallback_ccfa_tex(
        "ICML 2026",
        "Fallback Title",
        "Anonymous",
        "Abstract.",
        "\\section{Intro}\nHi.",
        "\\bibliography{refs}",
        "% extra",
        true,
    );
    assert!(fallback.contains("twocolumn"));
    assert!(fallback.contains("microtype"));
    assert!(fallback.contains(BODY_END_LABEL));
}

#[test]
fn frame_main_tex_emits_float_hygiene_without_touching_geometry() {
    let icml_kit = json!({
        "stage": "submission",
        "files": { "icml2027.sty": "abc" }
    });
    let icml = frame_main_tex(
        "icml",
        &icml_kit,
        "ICML Title",
        "Anonymous",
        "Abstract.",
        "\\section{Intro}\nHi.",
        "refs",
        "",
    )
    .expect("icml kit frames");
    assert!(
        icml.contains("\\renewcommand{\\dbltopfraction}{0.9}"),
        "{icml}"
    );
    assert!(
        icml.contains("\\renewcommand{\\floatpagefraction}{0.85}"),
        "{icml}"
    );
    assert!(!icml.contains("\\geometry"), "{icml}");
    assert!(!icml.contains("\\usepackage{geometry}"), "{icml}");

    let acl_kit = json!({
        "stage": "submission",
        "files": { "acl.sty": "abc", "acl_natbib.bst": "def" }
    });
    let acl = frame_main_tex(
        "acl",
        &acl_kit,
        "ACL Title",
        "Anonymous",
        "Abstract.",
        "\\section{Intro}\nHi.",
        "refs",
        "",
    )
    .expect("acl kit frames");
    assert!(
        acl.contains("\\renewcommand{\\dbltopfraction}{0.9}"),
        "{acl}"
    );
    assert!(
        acl.contains("\\renewcommand{\\floatpagefraction}{0.85}"),
        "{acl}"
    );
    assert!(!acl.contains("\\geometry"), "{acl}");
}

#[test]
fn imported_acl_layout_is_inferred_only_from_the_active_review_preamble() {
    assert!(uses_acl_review_layout(
        r"\usepackage [review, hyperref] {acl}"
    ));
    assert!(!uses_acl_review_layout(
        "% \\usepackage[review]{acl}\n\\usepackage[final]{acl}"
    ));
    assert!(!uses_acl_review_layout(r"\usepackage[preview]{acl}"));
    assert!(!uses_acl_review_layout(
        r"\usepackage[review,preprint]{acl}"
    ));
    assert!(!uses_acl_review_layout(
        r"\begin{document} Example \usepackage[review]{acl}"
    ));
}

#[test]
fn acl_arr_frame_places_body_end_before_exempt_limitations_and_matches_acl_geometry() {
    let kit = json!({
        "stage": "submission",
        "files": { "acl.sty": "abc", "acl_natbib.bst": "def" }
    });
    let body = "\\section{Introduction}\nHello.\n\\section{Conclusion}\nDone.\n\\section*{Limitations}\nScope.\n";
    // ARR family must resolve onto official acl.sty frame instead of refusing.
    let arr_tex = frame_main_tex(
        "arr",
        &kit,
        "ACL ARR Paper",
        "Anonymous ACL submission",
        "Abstract body.",
        body,
        "refs",
        "",
    )
    .expect("arr family must frame with acl.sty");
    assert!(arr_tex.contains("\\usepackage[review]{acl}"), "{arr_tex}");
    assert!(arr_tex.contains("\\usepackage{inconsolata}"), "{arr_tex}");
    let end_idx = arr_tex
        .find(BODY_END_LABEL)
        .expect("body end label present");
    let lim_idx = arr_tex
        .find("\\section*{Limitations}")
        .expect("limitations present");
    assert!(
            end_idx < lim_idx,
            "body-end marker MUST precede exempt Limitations section so Limitations does not count toward ACL 8-page limit"
        );

    // Fallback ACL frame must use A4 11pt two-column layout, left-column abstract, and float hygiene.
    let acl_fb = frame_fallback_ccfa_tex(
        "ACL 2027",
        "ACL Fallback Title",
        "Anonymous ACL submission",
        "ACL abstract.",
        body,
        "\\bibliographystyle{plainnat}\n\\bibliography{refs}",
        "",
        true,
    );
    assert!(
        acl_fb.contains("11pt,twocolumn,a4paper"),
        "ACL fallback must use 11pt A4 two-column: {acl_fb}"
    );
    assert!(
        acl_fb.contains("inconsolata") && acl_fb.contains("microtype"),
        "{acl_fb}"
    );
    assert!(!acl_fb.contains("textwidth=") && !acl_fb.contains("textheight="));
    assert!(
        !acl_fb.contains("flushend"),
        "keep anonymous line numbering intact"
    );
    let short = frame_fallback_ccfa_tex("ACL", "Title", "Author", "Abstract", body, "", "", true);
    assert!(short.contains(r"\IfFileExists{flushend.sty}"));
    assert!(
        acl_fb.contains("\\begin{abstract}"),
        "ACL places abstract inside left column, not ICML spanning twocolumn box: {acl_fb}"
    );
    assert!(
        acl_fb.contains("\\floatpagefraction"),
        "must include float fraction hygiene against orphan float pages: {acl_fb}"
    );
    let fb_end = acl_fb.find(BODY_END_LABEL).unwrap();
    let fb_lim = acl_fb.find("\\section*{Limitations}").unwrap();
    assert!(
        fb_end < fb_lim,
        "fallback body-end must precede Limitations"
    );
}

#[test]
fn acl_venue_conformance_gate_catches_desk_reject_violations_and_passes_clean_paper() {
    let catalogue = shipped_catalogue();

    // 1. Clean ACL 2027 long submission passes with zero errors.
    let clean_main = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{times}
\usepackage{latexsym}
\usepackage{microtype}
\usepackage{inconsolata}
\usepackage{booktabs}
\begin{document}
\maketitle
\begin{abstract}We study spectral attention.\end{abstract}
\section{Introduction}Intro text.
\section{Method}Method text with hyperparameters lr=1e-4, batch size 32, 3 random seeds on A100 GPUs.
\section{Experiments}Results in Table~\ref{tab:main}.
\section{Conclusion}Summary.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section*{Limitations}Our bound assumes approximate low-rank key energy.
\section*{Ethics Statement}No personal or sensitive user data is used.
\bibliography{refs}
\end{document}";
    let clean_qa = json!({
        "clean": true,
        "overfull_count": 0,
        "all_overfull_count": 0,
        "overfull_boxes": [],
        "float_too_large": [],
        "undefined_references": [],
        "undefined_citations": [],
        "bibtex_errors": [],
        "body_pages": 8
    });
    let ok = audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        clean_main,
        &[],
        Some(&clean_qa),
        Some("Anonymous ACL submission\n1 Introduction"),
        &catalogue,
    );
    assert_eq!(ok["passed"], true, "clean ACL paper should pass: {ok}");
    assert_eq!(ok["errors"], json!([]), "{ok}");

    // 2. Violation-laden paper catches every ACL desk-reject trigger:
    //    - [final] option in submission mode
    //    - over 8-page body limit (body_pages = 9)
    //    - missing Limitations (or Limitations with smuggled table / before Conclusion)
    //    - Acknowledgments in blind review
    //    - non-anonymous GitHub URL + layout squeezing \vspace{-8pt} + \baselinestretch
    //    - invalid figure*[h] placement + Overfull hbox
    let bad_main = r"\documentclass[10pt]{article}
\usepackage[final]{acl}
\renewcommand{\baselinestretch}{0.94}
\begin{document}
\section{Introduction}Code at https://github.com/myrealname/acl-secret-repo. \vspace{-8pt}
\begin{figure*}[h]\centering X\caption{Bad float.}\label{fig:bad}\end{figure*}
\section{Limitations}
\begin{table}[t]\begin{tabular}{cc}a&b\end{tabular}\end{table}
\section{Conclusion}Done.
\section*{Acknowledgments}Supported by NSF Grant 12345.
\bibliography{refs}
\end{document}";
    let bad_qa = json!({
        "clean": false,
        "overfull_count": 2,
        "all_overfull_count": 2,
        "overfull_boxes": [{"pt": 8.4, "context": "line 10"}],
        "float_too_large": ["Float too large for page by 14pt"],
        "undefined_references": [],
        "undefined_citations": [],
        "bibtex_errors": [],
        "body_pages": 9
    });
    let bad = audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        bad_main,
        &[],
        Some(&bad_qa),
        Some("Jane Doe, University of X"),
        &catalogue,
    );
    assert_eq!(bad["passed"], false, "{bad}");
    let errs: Vec<String> = bad["errors"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect();
    let joined = errs.join("\n").to_lowercase();
    assert!(
        joined.contains("page limit") || joined.contains("9 > 8"),
        "{errs:?}"
    );
    assert!(
        joined.contains("review") || joined.contains("final"),
        "{errs:?}"
    );
    assert!(joined.contains("acknowledg"), "{errs:?}");
    assert!(
        joined.contains("github.com") || joined.contains("anonym"),
        "{errs:?}"
    );
    assert!(
        joined.contains("baselinestretch") || joined.contains("layout"),
        "{errs:?}"
    );
    assert!(joined.contains("limitations"), "{errs:?}");
    assert!(joined.contains("overfull"), "{errs:?}");
}

#[test]
fn venue_conformance_expands_input_tree_in_document_order() {
    let catalogue = shipped_catalogue();
    let main = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Introduction}Intro with \citep{alpha2024}.
\input{sections/06_conclusion}
\input{sections/07_limitations_ethics}
\bibliography{references}
\end{document}";
    let sections = vec![
        (
            "sections/06_conclusion.tex".to_string(),
            "\\section{Conclusion}Done.".to_string(),
        ),
        (
            "sections/07_limitations_ethics.tex".to_string(),
            "\\section*{Limitations}Scope.\n\\section*{Ethics Statement}None.".to_string(),
        ),
    ];
    let ok = audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        main,
        &sections,
        None,
        None,
        &catalogue,
    );
    let ok_errs = ok["errors"].as_array().cloned().unwrap_or_default();
    assert!(
        ok_errs.is_empty(),
        "\\input Limitations placed before bibliography must not be flagged: {ok}"
    );

    // Limitations moved after \bibliography in main.tex must still be caught.
    let misplaced_after_bib = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Introduction}Intro.
\input{sections/06_conclusion}
\bibliography{references}
\input{sections/07_limitations_ethics}
\end{document}";
    let bad = audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        misplaced_after_bib,
        &sections,
        None,
        None,
        &catalogue,
    );
    let bad_errs = bad["errors"].to_string();
    assert!(
        bad_errs.contains("Limitations section must appear BEFORE References/Bibliography"),
        "Limitations after bibliography must be flagged: {bad}"
    );

    // Limitations placed before Conclusion via \input must also be flagged.
    let misplaced_before_conclusion = r"\documentclass[11pt]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{inconsolata}
\begin{document}
\section{Introduction}Intro.
\input{sections/07_limitations_ethics}
\input{sections/06_conclusion}
\bibliography{references}
\end{document}";
    let early = audit_venue_conformance(
        "ACL 2027",
        "submission",
        Some("long"),
        misplaced_before_conclusion,
        &sections,
        None,
        None,
        &catalogue,
    );
    let early_errs = early["errors"].to_string();
    assert!(
        early_errs.contains("Limitations section must appear AFTER Conclusion"),
        "Limitations before Conclusion must be flagged: {early}"
    );
}

struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    fn new(label: &str) -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-venue-test-{label}-{}-{n}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn build_test_zip_raw(
    name: &str,
    method: u16,
    crc: u32,
    uncomp_size: u32,
    payload: &[u8],
    comment: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&method.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0x0021u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&uncomp_size.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    out.extend_from_slice(payload);

    let cd_offset = out.len() as u32;
    out.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
    out.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
    out.extend_from_slice(&20u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&method.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0x0021u16.to_le_bytes());
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(&uncomp_size.to_le_bytes());
    out.extend_from_slice(&(name.len() as u16).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(0o644u32 << 16).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(name.as_bytes());
    let cd_size = out.len() as u32 - cd_offset;

    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
    out.extend_from_slice(comment);
    out
}

#[test]
fn verify_pinned_archive_rejects_mismatched_sha_before_decompressing() {
    let url = "https://example.org/kit.zip";
    let ed = json!({
        "id": "demo-2027",
        "conference": "Demo 2027",
        "archive": {
            "url": url,
            "sha256": "0".repeat(64),
            "retrieved": "2026-12-01",
            "upstream_commit": "expected-commit-sha"
        },
        "kit_dir": "",
        "files": {
            "acl.sty": sha256_hex(b"% ok style")
        }
    });

    // Bogus deflate payload with wrong SHA and wrong EOCD comment: must fail
    // on SHA/commit mismatch rather than attempting deflate decompression.
    let bogus = build_test_zip_raw(
        "acl.sty",
        8,
        0,
        10,
        &[0xFF, 0xFF, 0xFF, 0xFF],
        b"wrong-commit-sha",
    );
    let err = verify_pinned_archive(&ed, &bogus, url).unwrap_err();
    assert_eq!(err.error_type, "TemplateRefused");
    assert!(
        err.message.contains("official archive changed"),
        "expected SHA refusal before decompressing, got: {}",
        err.message
    );

    // Matching EOCD upstream_commit on a regenerated valid archive still succeeds.
    let body = b"% ok style";
    let regen = build_test_zip_raw(
        "acl.sty",
        0,
        crc32fast::hash(body),
        body.len() as u32,
        body,
        b"expected-commit-sha\n",
    );
    let ok = verify_pinned_archive(&ed, &regen, url).expect("matching commit comment passes");
    assert!(
        ok["note"]
            .as_str()
            .unwrap_or("")
            .contains("expected-commit-sha"),
        "{ok}"
    );

    // Oversized (70 MiB) zero-fill deflate archive with matching upstream_commit
    // must be rejected by bounded decompression rather than inflating past 64 MiB.
    let total = 70 * 1024 * 1024usize;
    let zeros = [0u8; 65_536];
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::fast());
    let mut hasher = crc32fast::Hasher::new();
    let mut left = total;
    while left > 0 {
        let n = left.min(zeros.len());
        std::io::Write::write_all(&mut enc, &zeros[..n]).unwrap();
        hasher.update(&zeros[..n]);
        left -= n;
    }
    let deflated = enc.finish().unwrap();
    let bomb_crc = hasher.finalize();

    let mismatched_bomb = build_test_zip_raw(
        "acl.sty",
        8,
        bomb_crc,
        total as u32,
        &deflated,
        b"wrong-commit-sha",
    );
    let bomb_sha_err = verify_pinned_archive(&ed, &mismatched_bomb, url).unwrap_err();
    assert!(
        bomb_sha_err.message.contains("official archive changed"),
        "unexpected error: {}",
        bomb_sha_err.message
    );

    let matching_commit_bomb = build_test_zip_raw(
        "acl.sty",
        8,
        bomb_crc,
        total as u32,
        &deflated,
        b"expected-commit-sha",
    );
    let bomb_bound_err = verify_pinned_archive(&ed, &matching_commit_bomb, url).unwrap_err();
    assert!(
        bomb_bound_err.message.contains("exceeds") || bomb_bound_err.message.contains("limit"),
        "expected bounded ZIP rejection, got: {}",
        bomb_bound_err.message
    );
}

#[test]
fn extract_verified_kit_files_rejects_nul_traversal_and_symlinks() {
    let root = TempDirGuard::new("extract");
    let dest = root.0.join("dest");
    let outside = root.0.join("outside");
    std::fs::create_dir_all(&dest).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(b"payload");

    for bad in [
        "acl\0.sty",
        "/etc/passwd",
        "../escape.sty",
        "sub/../../escape.sty",
        "./acl.sty",
        "sub//acl.sty",
        "sub\\acl.sty",
        "sub/",
        "",
    ] {
        let verified = json!({ "members_b64": { bad: payload_b64 } });
        let err = extract_verified_kit_files(&verified, &dest).unwrap_err();
        assert_eq!(err.error_type, "TemplateRefused", "bad={bad:?}");
        assert!(
            err.message.contains("unsafe kit member path"),
            "bad={bad:?}, msg={}",
            err.message
        );
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let linked_parent = dest.join("linked_dir");
        symlink(&outside, &linked_parent).unwrap();
        let verified_parent = json!({ "members_b64": { "linked_dir/escape.sty": payload_b64 } });
        let err = extract_verified_kit_files(&verified_parent, &dest).unwrap_err();
        assert!(
            err.message.contains("unsafe kit member path"),
            "{}",
            err.message
        );
        assert!(!outside.join("escape.sty").exists());

        let outside_file = outside.join("target.sty");
        std::fs::write(&outside_file, b"original").unwrap();
        symlink(&outside_file, dest.join("linked_file.sty")).unwrap();
        let verified_file = json!({ "members_b64": { "linked_file.sty": payload_b64 } });
        let err = extract_verified_kit_files(&verified_file, &dest).unwrap_err();
        assert!(
            err.message.contains("unsafe kit member path"),
            "{}",
            err.message
        );
        assert_eq!(std::fs::read(&outside_file).unwrap(), b"original");

        symlink(outside.join("dangling_out.sty"), dest.join("dangling.sty")).unwrap();
        let verified_dangling = json!({ "members_b64": { "dangling.sty": payload_b64 } });
        let err = extract_verified_kit_files(&verified_dangling, &dest).unwrap_err();
        assert!(
            err.message.contains("unsafe kit member path"),
            "{}",
            err.message
        );
        assert!(!outside.join("dangling_out.sty").exists());

        let linked_dest = root.0.join("linked_dest");
        symlink(&outside, &linked_dest).unwrap();
        let verified_root = json!({ "members_b64": { "root_escape.sty": payload_b64 } });
        assert!(extract_verified_kit_files(&verified_root, &linked_dest).is_err());
        assert!(!outside.join("root_escape.sty").exists());
    }

    let good = json!({ "members_b64": { "sub/nested/acl.sty": payload_b64 } });
    let written = extract_verified_kit_files(&good, &dest).unwrap();
    assert_eq!(written, vec!["sub/nested/acl.sty"]);
    assert_eq!(
        std::fs::read(dest.join("sub/nested/acl.sty")).unwrap(),
        b"payload"
    );

    // Re-extracting over an existing regular file succeeds.
    let updated_b64 = base64::engine::general_purpose::STANDARD.encode(b"updated");
    let updated = json!({ "members_b64": { "sub/nested/acl.sty": updated_b64 } });
    extract_verified_kit_files(&updated, &dest).unwrap();
    assert_eq!(
        std::fs::read(dest.join("sub/nested/acl.sty")).unwrap(),
        b"updated"
    );
}

#[test]
fn cached_catalogue_and_style_stem_regexes_match_all_six_families() {
    assert_eq!(shipped_catalogue(), shipped_catalogue());
    for (family, style_file, expected_pkg) in [
        (
            "iclr",
            "iclr2026_conference.sty",
            "{iclr2026_conference,times}",
        ),
        ("colm", "colm2026_conference.sty", "{colm2026_conference}"),
        ("neurips", "neurips_2026.sty", "{neurips_2026}"),
        ("icml", "icml2027.sty", "{icml2027}"),
        ("aaai", "aaai2026.sty", "{aaai2026}"),
        ("ijcai", "ijcai26.sty", "{ijcai26}"),
    ] {
        let kit = json!({ "files": { style_file: "hash" } });
        let tex = frame_main_tex(family, &kit, "T", "A", "Abs", "Body", "refs", "").unwrap();
        assert!(tex.contains(expected_pkg), "family={family}, tex={tex}");
    }
    let missing = frame_main_tex(
        "iclr",
        &json!({ "files": {} }),
        "T",
        "A",
        "Abs",
        "Body",
        "refs",
        "",
    )
    .unwrap_err();
    assert!(
        missing.message.contains(r"(iclr\d{4}_conference)\.sty"),
        "{}",
        missing.message
    );
}

#[cfg(unix)]
#[test]
fn write_regular_atomic_nofollow_refuses_symlink_and_cleans_tmp() {
    use std::os::unix::fs::symlink;

    let root = TempDirGuard::new("atomic-nofollow");
    let outside = root.0.join("outside.sty");
    std::fs::write(&outside, b"original").unwrap();
    let linked = root.0.join("linked.sty");
    symlink(&outside, &linked).unwrap();
    let err = write_regular_atomic_nofollow(&linked, b"new").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    assert_eq!(std::fs::read(&outside).unwrap(), b"original");

    let target = root.0.join("target.sty");
    write_regular_atomic_nofollow(&target, b"first").unwrap();
    write_regular_atomic_nofollow(&target, b"second").unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"second");

    let dir_target = root.0.join("dir.sty");
    std::fs::create_dir(&dir_target).unwrap();
    assert!(write_regular_atomic_nofollow(&dir_target, b"new").is_err());

    // A trailing-slash target passes the absent re-check but fails rename.
    let rename_fail = std::path::PathBuf::from(format!("{}/rename-fail.sty/", root.0.display()));
    assert!(write_regular_atomic_nofollow(&rename_fail, b"new").is_err());

    let leftovers: Vec<_> = std::fs::read_dir(&root.0)
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "stray temp files: {leftovers:?}");
}

#[test]
fn multi_venue_conformance_catches_wrong_template_residue_forbidden_pkgs_and_required_sections() {
    let cat = shipped_catalogue();

    // 1. NeurIPS 2026 rejects 2-column acl.sty + missing checklist + \answerTODO + post-body-end Limitations
    let wrong_neurips = r"\documentclass[10pt,twocolumn]{article}
\usepackage[review]{acl}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\FloatBarrier
\label{tofu-pipeline-body-end}
\section{Limitations}Counted in NeurIPS, not exempt!
\section*{NeurIPS Paper Checklist}
\item Answer: \answerTODO{}
\bibliography{refs}
\end{document}";
    let res = audit_venue_conformance(
        "NeurIPS 2026",
        "submission",
        Some("regular"),
        wrong_neurips,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(res["passed"], false, "{res}");
    let errs = res["errors"].to_string();
    assert!(errs.contains("venue.wrong-template"), "{errs}");
    assert!(errs.contains("venue.layout"), "{errs}");
    assert!(errs.contains("venue.body-end-placement"), "{errs}");
    assert!(errs.contains("venue.required-section-todo"), "{errs}");

    // 2. ICML 2027 enforces Impact Statement + exact AI Disclosure Statement (naming AI Use Statement discrepancy)
    let icml_missing = r"\documentclass{article}
\usepackage[accepted]{icml2027}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\label{tofu-pipeline-body-end}
\section*{AI Use Statement}We used grammar checks.
\section*{NeurIPS Paper Checklist}Leftover from rejected NeurIPS draft!
\bibliography{refs}
\end{document}";
    let res_icml = audit_venue_conformance(
        "ICML 2027",
        "submission",
        Some("regular"),
        icml_missing,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(res_icml["passed"], false, "{res_icml}");
    let ie = res_icml["errors"].to_string();
    assert!(ie.contains("venue.mode"), "{ie}");
    assert!(ie.contains("venue.stale-residue"), "{ie}");
    assert!(ie.contains("Impact Statement"), "{ie}");
    assert!(ie.contains("AI Disclosure Statement"), "{ie}");
    assert!(ie.contains("AI Use Statement"), "{ie}");

    // 3. AAAI 2027 catches forbidden packages, inline appendix, and max_total_pages > 9
    let bad_aaai = r"\documentclass[letterpaper]{article}
\usepackage[submission]{aaai2027}
\usepackage{hyperref}
\usepackage{wrapfig}
\usepackage{booktabs}
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\label{tofu-pipeline-body-end}
\bibliography{refs}
\appendix
\section{Extra}Not allowed in AAAI main PDF.
\end{document}";
    let aaai_qa = json!({"body_pages": 7, "total_pages": 11, "overfull_count": 0});
    let res_aaai = audit_venue_conformance(
        "AAAI 2027",
        "submission",
        Some("regular"),
        bad_aaai,
        &[],
        Some(&aaai_qa),
        None,
        &cat,
    );
    assert_eq!(res_aaai["passed"], false, "{res_aaai}");
    let ae = res_aaai["errors"].to_string();
    assert!(ae.contains("venue.forbidden-packages"), "{ae}");
    assert!(ae.contains("venue.inline-appendix-forbidden"), "{ae}");
    assert!(ae.contains("venue.max-total-pages"), "{ae}");

    // 4. ICLR 2027 submission forbids \iclrfinalcopy and requires AI use statement
    let bad_iclr = r"\documentclass{article}
\usepackage{iclr2027_conference,times}
\usepackage{booktabs}
\usepackage{microtype}
\usepackage{hyperref}
\iclrfinalcopy
\begin{document}
\section{Intro}Hyperparameters lr=1e-4, 3 seeds on A100.
\label{tofu-pipeline-body-end}
\bibliography{refs}
\end{document}";
    let res_iclr = audit_venue_conformance(
        "ICLR 2027",
        "submission",
        Some("regular"),
        bad_iclr,
        &[],
        None,
        None,
        &cat,
    );
    assert_eq!(res_iclr["passed"], false, "{res_iclr}");
    let lre = res_iclr["errors"].to_string();
    assert!(lre.contains("\\iclrfinalcopy"), "{lre}");
    assert!(lre.contains("AI use statement"), "{lre}");

    // 5. inject_body_end_marker_for_venue keeps Limitations inside body for NeurIPS/ICML
    //    but exempts Limitations for ACL!
    let sample_body = "\\section{Method}M.\n\\section{Conclusion}C.\n\\section{Limitations}L.\n\\section*{Impact Statement}I.\n";
    let icml_marked = inject_body_end_marker_for_venue(sample_body, "ICML 2027", None);
    assert!(
        icml_marked.find("\\section{Limitations}").unwrap()
            < icml_marked.find(BODY_END_LABEL).unwrap(),
        "ICML must count Limitations inside body: {icml_marked}"
    );
    assert!(
        icml_marked.find(BODY_END_LABEL).unwrap()
            < icml_marked.find("\\section*{Impact Statement}").unwrap(),
        "ICML must exempt Impact Statement: {icml_marked}"
    );
    let acl_marked = inject_body_end_marker_for_venue(sample_body, "ACL 2027", None);
    assert!(
        acl_marked.find(BODY_END_LABEL).unwrap()
            < acl_marked.find("\\section{Limitations}").unwrap(),
        "ACL must exempt Limitations: {acl_marked}"
    );
}

fn build_test_zip_multi(entries: &[(&str, &[u8])], comment: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cd = Vec::new();
    for (name, payload) in entries {
        let offset = out.len() as u32;
        let crc = crc32fast::hash(payload);
        let len = payload.len() as u32;
        out.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        out.extend_from_slice(&20u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(&0x0021u16.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(payload);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0x0021u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&(name.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&(0o644u32 << 16).to_le_bytes());
        cd.extend_from_slice(&offset.to_le_bytes());
        cd.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    let cd_size = cd.len() as u32;
    out.extend_from_slice(&cd);
    out.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&cd_size.to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&(comment.len() as u16).to_le_bytes());
    out.extend_from_slice(comment);
    out
}

#[test]
fn verify_pinned_archive_exports_only_pinned_files_and_enforces_kit_dir_boundary() {
    let url = "https://example.org/kit.zip";
    let sty_bytes = b"% pinned acl style";
    let ed = json!({
        "id": "demo-2027",
        "conference": "Demo 2027",
        "archive": {
            "url": url,
            "sha256": "0".repeat(64),
            "retrieved": "2026-12-01",
            "upstream_commit": "expected-commit-sha"
        },
        "kit_dir": "kit",
        "files": {
            "acl.sty": sha256_hex(sty_bytes)
        }
    });

    // 1. Sibling prefix `kit_evil/acl.sty` must NOT match `kit_dir = "kit"`.
    let sibling_only = build_test_zip_multi(
        &[
            ("repo/kit_evil/acl.sty", sty_bytes),
            ("repo/README.md", b"readme"),
        ],
        b"expected-commit-sha",
    );
    let err = verify_pinned_archive(&ed, &sibling_only, url).unwrap_err();
    assert_eq!(err.error_type, "TemplateRefused");
    assert!(
        err.message.contains("acl.sty"),
        "sibling kit_evil/ must not satisfy kit_dir='kit': {}",
        err.message
    );

    // 2. Unpinned extra files inside `kit/` AND sibling `kit_evil/` alongside valid `kit/acl.sty`
    //    (even with matching `upstream_commit`) must NEVER be exported in `members_b64`.
    let smuggled = build_test_zip_multi(
        &[
            ("repo/kit/acl.sty", sty_bytes),
            ("repo/kit/latexmkrc", b"system('id');"),
            ("repo/kit/smuggled.sty", b"\\write18{evil}"),
            ("repo/kit_evil/pwn.sty", b"\\write18{pwn}"),
        ],
        b"expected-commit-sha",
    );
    let ok =
        verify_pinned_archive(&ed, &smuggled, url).expect("pinned file present and hash-verified");
    let members = ok["members_b64"].as_object().expect("members_b64 object");
    assert_eq!(
        members.len(),
        1,
        "only pinned files may be exported: {members:?}"
    );
    assert!(members.contains_key("acl.sty"), "{members:?}");
    assert!(!members.contains_key("latexmkrc"), "{members:?}");
    assert!(!members.contains_key("smuggled.sty"), "{members:?}");
    assert!(!members.contains_key("pwn.sty"), "{members:?}");
    assert!(!members.contains_key("_evil/pwn.sty"), "{members:?}");
}

#[test]
fn extract_verified_kit_files_validates_all_members_before_writing_any() {
    let root = TempDirGuard::new("atomic_extract");
    let dest = root.0.join("dest");
    std::fs::create_dir_all(&dest).unwrap();
    let payload_b64 = base64::engine::general_purpose::STANDARD.encode(b"% ok");
    let verified = json!({
        "members_b64": {
            "acl.sty": payload_b64,
            "../escape.sty": payload_b64
        }
    });
    assert!(extract_verified_kit_files(&verified, &dest).is_err());
    assert!(
        !dest.join("acl.sty").exists(),
        "failed validation on later member must not leave earlier members written"
    );
}
