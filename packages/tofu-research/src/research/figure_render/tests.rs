use super::*;
#[cfg(unix)]
use std::time::Instant;

#[test]
fn inline_svg_accessibility_metadata_is_not_visible_prose() {
    let input = FigureInput::Html {
        content: "<html><head><title>What happens? An example.</title></head><body><svg><title>One ship</title><desc id='details'>A registry entry. A second sentence.</desc><text>Home port</text></svg><p>Visible prose. Still rejected.</p></body></html>".into(),
    };
    let blocks = visible_text_blocks(&input);
    assert_eq!(blocks, ["Home port", "Visible prose. Still rejected."]);
    assert!(prose_reason(&blocks[1]).is_some());
}

#[test]
fn rejects_tailwind_pastel_card_mosaic_and_rainbow_palette() {
    let ai_slop_svg = r##"<svg viewBox="0 0 300 200" xmlns="http://www.w3.org/2000/svg">
      <rect x="4" y="4" width="80" height="40" fill="#FEF2F2" stroke="#DC2626"/>
      <rect x="90" y="4" width="80" height="40" fill="#F0FDFA" stroke="#0F766E"/>
      <rect x="180" y="4" width="80" height="40" fill="#EFF6FF" stroke="#1D4ED8"/>
      <rect x="4" y="60" width="80" height="40" fill="#FFFBEB" stroke="#D97706"/>
      <rect x="90" y="60" width="80" height="40" fill="#E0E7FF" stroke="#4F46E5"/>
      <text x="10" y="20" font-size="10">Demo</text>
    </svg>"##;
    let findings = audit_figure_aesthetic_restraint(ai_slop_svg);
    assert!(
        findings.iter().any(|f| f.code == "ai_pastel_card_mosaic"),
        "expected ai_pastel_card_mosaic: {findings:?}"
    );
    assert!(
        findings
            .iter()
            .any(|f| f.code == "excessive_accent_palette"),
        "expected excessive_accent_palette: {findings:?}"
    );
}

#[test]
fn accepts_restrained_white_and_two_accent_editorial_figure() {
    let editorial_svg = r##"<svg viewBox="0 0 300 200" xmlns="http://www.w3.org/2000/svg">
      <rect x="4" y="4" width="80" height="40" fill="#FFFFFF" stroke="#181C24"/>
      <rect x="90" y="4" width="80" height="40" fill="#F7F8FA" stroke="#CBD5E1"/>
      <rect x="180" y="4" width="80" height="40" fill="#FFFFFF" stroke="#1D4E6E"/>
      <rect x="4" y="60" width="80" height="40" fill="#FFFFFF" stroke="#A83E30"/>
      <text x="10" y="20" font-size="10">Clean</text>
    </svg>"##;
    let findings = audit_figure_aesthetic_restraint(editorial_svg);
    assert!(findings.is_empty(), "unexpected findings: {findings:?}");
}

#[test]
fn accepts_qiguang_chen_low_chroma_morandi_macro_stage_zones_with_white_modules() {
    let morandi_html = r##"<!doctype html><html><head><style>
      .stage-a { background: #F1F5F9; border: 1px dashed #CBD5E1; border-radius: 6px; }
      .stage-b { background: #EEF5F2; border: 1px dashed #CBD5E1; border-radius: 6px; }
      .stage-c { background: #F8F5F0; border: 1px dashed #CBD5E1; border-radius: 6px; }
      .stage-d { background: #F4F2F8; border: 1px dashed #CBD5E1; border-radius: 6px; }
      .node { background: #FFFFFF; border: 1px solid #1D4E6E; }
      .warn { background: #FFFFFF; border: 1px solid #A83E30; }
    </style></head><body><div class="stage-a"><div class="node">Encoder</div></div></body></html>"##;
    let findings = audit_figure_aesthetic_restraint(morandi_html);
    assert!(
        findings.is_empty(),
        "Morandi low-chroma stage zones must not be flagged as Tailwind pastel slop: {findings:?}"
    );
}

#[test]
fn audit_figure_source_rejects_xxe_doctype_entity_file_and_javascript_uris() {
    let svg_doctype = FigureInput::Svg {
        content: r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg xmlns="http://www.w3.org/2000/svg"><text font-size="10">A</text></svg>"#.into(),
    };
    let f1 = audit_figure_source(&svg_doctype, 6.0, 10.0);
    assert!(
        f1.iter().any(|f| f.code == "doctype_forbidden"),
        "SVG DOCTYPE must be rejected: {f1:?}"
    );

    let svg_xxe = FigureInput::Svg {
        content: r#"<!DOCTYPE svg [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><svg xmlns="http://www.w3.org/2000/svg"><text font-size="10">&xxe;</text></svg>"#.into(),
    };
    let f2 = audit_figure_source(&svg_xxe, 6.0, 10.0);
    assert!(f2.iter().any(|f| f.code == "doctype_forbidden"), "{f2:?}");
    assert!(
        f2.iter().any(|f| f.code == "xml_entity_forbidden"),
        "{f2:?}"
    );
    assert!(f2.iter().any(|f| f.code == "file_uri_forbidden"), "{f2:?}");

    let html_dtd = FigureInput::Html {
        content: r#"<!DOCTYPE html [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><html><body><div>Hi</div></body></html>"#.into(),
    };
    let f3 = audit_figure_source(&html_dtd, 6.0, 10.0);
    assert!(f3.iter().any(|f| f.code == "doctype_forbidden"), "{f3:?}");
    assert!(
        f3.iter().any(|f| f.code == "xml_entity_forbidden"),
        "{f3:?}"
    );
    assert!(f3.iter().any(|f| f.code == "file_uri_forbidden"), "{f3:?}");

    let html_file_css = FigureInput::Html {
        content: r#"<!doctype html><html><head><style>.a{background:url(file:///etc/passwd)}</style></head><body><div>Hi</div></body></html>"#.into(),
    };
    let f4 = audit_figure_source(&html_file_css, 6.0, 10.0);
    assert!(f4.iter().any(|f| f.code == "file_uri_forbidden"), "{f4:?}");

    let html_js = FigureInput::Html {
        content: r#"<!doctype html><html><body><a href="javascript:alert(1)">Hi</a></body></html>"#
            .into(),
    };
    let f5 = audit_figure_source(&html_js, 6.0, 10.0);
    assert!(
        f5.iter().any(|f| f.code == "javascript_uri_forbidden"),
        "{f5:?}"
    );

    // Plain HTML5 `<!doctype html>` remains accepted.
    let clean_html = FigureInput::Html {
        content:
            r#"<!doctype html><html><body><div style="font-size:10pt">Encoder</div></body></html>"#
                .into(),
    };
    assert!(audit_figure_source(&clean_html, 6.0, 10.0).is_empty());
}

#[test]
fn chromium_cli_command_disables_blink_scripting() {
    let temp = TempWorkspace::new("chromium-cmd").expect("temp workspace");
    let html_path = temp.path.join("figure.html");
    let layout = ResolvedLayout {
        width_mm: 100.0,
        height_mm: 50.0,
        margins: FigureMargins::zero(),
        scale: 2.0,
        palette: "editorial".into(),
        palette_colors: crate::research::figures::PalettePreset::Editorial
            .series_colors()
            .to_vec(),
        font_family: "Inter".into(),
        base_font_size_pt: 9.0,
        min_font_pt: 6.0,
    };
    let cmd = chromium_command(
        Path::new("/usr/bin/chromium"),
        &html_path,
        &temp.path,
        &layout,
    )
    .expect("build chromium command");
    let args: Vec<String> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(
        args.iter()
            .any(|a| a == "--blink-settings=scriptEnabled=false"),
        "chromium_command must disable JS via --blink-settings=scriptEnabled=false: {args:?}"
    );
}

#[test]
fn check_dom_layout_audit_fails_closed_when_active_audit_fails() {
    let failing = DomLayoutAudit {
        active: true,
        passed: false,
        clipped_count: 2,
        findings: vec!["text clipped at right edge".into()],
        ..DomLayoutAudit::default()
    };
    let err = check_dom_layout_audit(Some(&failing), "chromium_headless_shell")
        .expect_err("failed active DOM audit must block PDF publication");
    assert_eq!(err.code, "dom_qa_failed");
    assert!(err.message.contains("text clipped"), "{err:?}");

    let passing = DomLayoutAudit {
        active: true,
        passed: true,
        ..DomLayoutAudit::default()
    };
    assert!(check_dom_layout_audit(Some(&passing), "chromium_headless_shell").is_ok());
    assert!(check_dom_layout_audit(None, "rsvg-convert").is_ok());
}

#[cfg(unix)]
#[test]
fn kill_process_group_args_require_option_terminator_and_reject_unsafe_pgids() {
    assert!(!process::should_signal_process_group(0, 4242, Some(100)));
    assert!(!process::should_signal_process_group(1, 4242, Some(100)));
    assert!(!process::should_signal_process_group(4242, 4242, Some(100)));
    assert!(!process::should_signal_process_group(100, 4242, Some(100)));
    assert!(!process::should_signal_process_group(1582490, 4242, None));
    assert!(process::should_signal_process_group(
        1582490,
        4242,
        Some(100)
    ));
    assert!(process::unix_kill_args(0).is_none());
    assert!(process::unix_kill_args(1).is_none());
    let args = process::unix_kill_args(1582490).expect("valid pgid");
    assert_eq!(args, ["-s", "KILL", "--", "-1582490"]);
}

#[cfg(unix)]
#[test]
fn run_bounded_kills_process_group_and_never_hangs_on_grandchild_pipes() {
    let start = Instant::now();
    let mut cmd = Command::new("/bin/sh");
    // Spawn a long-lived grandchild inheriting stdout/stderr, then sleep until timeout.
    cmd.args(["-c", "(sleep 30) & echo started; sleep 30"]);
    let res = process::run_bounded(&mut cmd, Duration::from_millis(150)).expect("run_bounded");
    let elapsed = start.elapsed();
    assert!(res.timed_out, "expected timeout");
    assert!(
        elapsed < Duration::from_secs(5),
        "run_bounded must reap grandchild process group quickly without pipe-join hang; took {elapsed:?}"
    );
}
