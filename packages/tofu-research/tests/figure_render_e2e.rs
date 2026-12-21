//! Behavioral tests for the deterministic HTML/SVG -> PDF figure workshop.
//!
//! Converter availability is never assumed: every test discovers what is
//! installed. When a required converter exists the test asserts a real,
//! valid single-page PDF with the requested page size; when it does not the
//! test asserts the structured unavailable/unsupported error and that no
//! output file was created.

use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use tofu_research::research::figure_depth_audit::{
    audit_figure_depth, FigureAuditInput, FigureRole,
};
use tofu_research::research::figure_render::{
    audit_figure_request, available_renderers, render_figure, FigureBackend, FigureInput,
    FigureMargins, FigureRenderRequest, MIN_EFFECTIVE_FONT_PT,
};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tofu-figure-render-test-{}-{}-{}-{tag}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
        SEQ.fetch_add(1, Ordering::Relaxed),
    ));
    fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn sample_svg(label: &str) -> String {
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"400\" height=\"200\" viewBox=\"0 0 400 200\">\n\
         <rect x=\"10\" y=\"10\" width=\"380\" height=\"180\" fill=\"#ebf2fa\" stroke=\"#1f5a96\" stroke-width=\"2\"/>\n\
         <text x=\"40\" y=\"90\" font-family=\"Helvetica\" font-size=\"16\" fill=\"#1f2933\">{label}</text>\n\
         <text x=\"40\" y=\"130\" font-family=\"Helvetica\" font-size=\"12\" fill=\"#64748b\">42.3% mAP</text>\n\
         </svg>"
    )
}

fn base_request(input: FigureInput, output: &Path) -> FigureRenderRequest {
    FigureRenderRequest {
        input,
        output_path: output.display().to_string(),
        width_mm: 120.0,
        height_mm: Some(60.0),
        dpi: None,
        scale: None,
        margins_mm: Some(FigureMargins::uniform(3.0)),
        palette: Some("acl".to_string()),
        font_family: Some("DejaVu Sans".to_string()),
        base_font_size_pt: Some(10.0),
        min_font_pt: Some(MIN_EFFECTIVE_FONT_PT),
        renderer_path: None,
    }
}

fn assert_valid_pdf(path: &Path) {
    let bytes = fs::read(path).expect("rendered PDF exists");
    assert!(bytes.len() > 200, "PDF unexpectedly small: {}", bytes.len());
    assert!(bytes.starts_with(b"%PDF-"), "PDF magic header missing");
    assert!(
        bytes.windows(5).any(|w| w == b"%%EOF"),
        "PDF EOF marker missing"
    );
}

#[test]
fn svg_fixture_renders_valid_pdf_with_expected_page_size_and_text() {
    let dir = temp_dir("svg-valid");
    let out = dir.join("figure.pdf");
    let req = base_request(
        FigureInput::Svg {
            content: sample_svg("Encoder Block"),
        },
        &out,
    );
    let available = available_renderers(false);
    if available.is_empty() {
        let err = render_figure(&req).expect_err("no converter must not succeed");
        assert!(
            matches!(
                err.code.as_str(),
                "converter_unavailable" | "unsupported_backend"
            ),
            "unexpected error: {err:?}"
        );
        assert!(!out.exists(), "failed render must not publish output");
        return;
    }
    let receipt = render_figure(&req).expect("svg render succeeds when converter exists");
    assert!(receipt.ok);
    assert_eq!(receipt.page_count, 1);
    assert_eq!(receipt.source_kind, "svg");
    assert_eq!(receipt.palette, "acl");
    assert_eq!(receipt.pdf_sha256.len(), 64);
    assert!(receipt.house_style_audit.passed);
    assert!((receipt.page_size_mm[0] - 120.0).abs() < 0.2, "{receipt:?}");
    assert!((receipt.page_size_mm[1] - 60.0).abs() < 0.2, "{receipt:?}");
    assert_valid_pdf(&out);

    // Determinism: an identical request produces byte-identical output.
    let out2 = dir.join("figure2.pdf");
    let mut req2 = req.clone();
    req2.output_path = out2.display().to_string();
    let receipt2 = render_figure(&req2).expect("second render succeeds");
    assert_eq!(receipt.pdf_sha256, receipt2.pdf_sha256);
    assert_eq!(
        fs::read(&out).unwrap(),
        fs::read(&out2).unwrap(),
        "identical requests must produce identical PDF bytes"
    );

    // When Poppler is installed, verify expected text and an in-page bbox.
    if let Ok(output) = std::process::Command::new("pdftotext")
        .args(["-bbox-layout", "--"])
        .arg(&out)
        .arg("-")
        .output()
    {
        if output.status.success() {
            let xml = String::from_utf8_lossy(&output.stdout);
            assert!(xml.contains("Encoder"), "rendered text missing: {xml}");
            assert!(xml.contains("<word"), "no word bounding boxes: {xml}");
        }
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn html_fixture_renders_pdf_when_chromium_exists_else_structured_unsupported() {
    let dir = temp_dir("html-valid");
    let out = dir.join("html-figure.pdf");
    let html = "<!doctype html><html><head><meta charset=\"utf-8\"><style>\
        .box{position:absolute;left:4mm;top:4mm;width:80mm;height:28mm;border:0.4mm solid #1f5a96;background:#ebf2fa}\
        .box h2{margin:2mm 3mm 0 3mm;font-size:11pt;color:#1f5a96}\
        </style></head><body><div class=\"box\"><h2>Encoder Block</h2></div></body></html>"
        .to_string();
    let req = base_request(FigureInput::Html { content: html }, &out);
    if available_renderers(true).is_empty() {
        let err = render_figure(&req).expect_err("missing HTML engine must not succeed");
        assert_eq!(err.code, "unsupported_backend", "{err:?}");
        assert!(!out.exists(), "unsupported HTML must not publish output");
        let _ = fs::remove_dir_all(&dir);
        return;
    }
    let receipt = render_figure(&req).expect("HTML render succeeds with Chromium");
    assert!(receipt.ok);
    assert_eq!(receipt.source_kind, "html");
    assert_eq!(receipt.page_count, 1);
    assert_eq!(
        receipt.backend,
        FigureBackend::ChromiumHeadlessShell.as_str()
    );
    assert!((receipt.page_size_mm[0] - 120.0).abs() < 0.2, "{receipt:?}");
    assert!((receipt.page_size_mm[1] - 60.0).abs() < 0.2, "{receipt:?}");
    assert_valid_pdf(&out);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn prose_heavy_and_script_inputs_are_rejected_without_output() {
    let dir = temp_dir("reject-source");
    let cases = [
        (
            FigureInput::Html {
                content: "<p>This figure shows the pipeline. It processes tokens in order for the encoder.</p>"
                    .to_string(),
            },
            "prose_block",
        ),
        (
            FigureInput::Svg {
                content: "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"200\" height=\"100\"><text x=\"10\" y=\"30\" font-size=\"12\">This figure illustrates the full architecture. The encoder folds key value blocks before decoding.</text></svg>".to_string(),
            },
            "prose_block",
        ),
        (
            FigureInput::Svg {
                content: "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"200\" height=\"100\"><text x=\"10\" y=\"30\" font-size=\"2\">tiny label</text></svg>"
                    .to_string(),
            },
            "tiny_font",
        ),
        (
            FigureInput::Html {
                content: "<div style=\"font-size:2pt\">tiny label</div><script>alert(1)</script>"
                    .to_string(),
            },
            "script_forbidden",
        ),
        (
            FigureInput::Html {
                content: "<div style=\"font-size:2pt\">tiny label</div>".to_string(),
            },
            "tiny_font",
        ),
    ];
    for (idx, (input, expected_code)) in cases.into_iter().enumerate() {
        let out = dir.join(format!("reject-{idx}.pdf"));
        let req = base_request(input, &out);
        let err = render_figure(&req).expect_err("invalid source must be rejected");
        assert_eq!(err.code, expected_code, "case {idx}: {err:?}");
        assert!(!out.exists(), "rejected source must not publish output");
    }
    // A sub-floor min_font_pt constraint is rejected before any renderer runs.
    let out = dir.join("min-font.pdf");
    let mut req = base_request(
        FigureInput::Svg {
            content: sample_svg("Encoder Block"),
        },
        &out,
    );
    req.min_font_pt = Some(2.0);
    let err = render_figure(&req).expect_err("sub-floor min_font_pt must be rejected");
    assert_eq!(err.code, "tiny_font_constraint", "{err:?}");
    assert!(!out.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_renderer_returns_actionable_structured_error_never_success() {
    let dir = temp_dir("missing-renderer");
    let out = dir.join("unused.pdf");
    let mut req = base_request(
        FigureInput::Svg {
            content: sample_svg("Encoder Block"),
        },
        &out,
    );
    req.renderer_path = Some(dir.join("does-not-exist-renderer").display().to_string());
    let err = render_figure(&req).expect_err("missing renderer must fail");
    assert_eq!(err.code, "converter_unavailable", "{err:?}");
    assert!(
        err.message.contains("executable"),
        "not actionable: {err:?}"
    );
    assert!(!out.exists(), "failed render must not create output");

    // Unknown palette and missing HTML height are explicit request errors.
    let mut bad_palette = req.clone();
    bad_palette.renderer_path = None;
    bad_palette.palette = Some("neon_rainbow".to_string());
    assert_eq!(
        render_figure(&bad_palette).expect_err("bad palette").code,
        "unknown_palette"
    );
    let mut missing_height = base_request(
        FigureInput::Html {
            content: "<div>Encoder</div>".to_string(),
        },
        &out,
    );
    missing_height.height_mm = None;
    assert_eq!(
        render_figure(&missing_height)
            .expect_err("missing height")
            .code,
        "missing_height"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn renderer_failure_is_explicit_and_never_clobbers_existing_output() {
    use std::os::unix::fs::PermissionsExt;
    let dir = temp_dir("renderer-failure");
    let fake = dir.join("mutool");
    fs::write(
        &fake,
        "#!/bin/sh\necho 'simulated renderer boom' >&2\nexit 7\n",
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    let out = dir.join("figure.pdf");
    fs::write(&out, b"OLD-ARTIFACT").unwrap();
    let mut req = base_request(
        FigureInput::Svg {
            content: sample_svg("Encoder Block"),
        },
        &out,
    );
    req.renderer_path = Some(fake.display().to_string());
    let err = render_figure(&req).expect_err("failing renderer must return an error");
    assert_eq!(err.code, "renderer_failed", "{err:?}");
    assert_eq!(err.exit_status, Some(7), "{err:?}");
    assert_eq!(err.backend.as_deref(), Some("mutool"), "{err:?}");
    assert!(err.message.contains("simulated renderer boom"), "{err:?}");
    assert_eq!(
        fs::read(&out).unwrap(),
        b"OLD-ARTIFACT",
        "a failed render must leave the previous output untouched"
    );
    // No temporary sibling file may remain after failure.
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp."))
        .collect();
    assert!(leftovers.is_empty(), "temp files leaked: {leftovers:?}");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn receipt_house_style_audit_slots_into_figure_depth_audit() {
    let dir = temp_dir("audit-hook");
    let out = dir.join("figure.pdf");
    let valid = base_request(
        FigureInput::Svg {
            content: sample_svg("Encoder Block"),
        },
        &out,
    );
    let preflight = audit_figure_request(&valid);
    assert!(preflight.passed, "{preflight:?}");
    let prose = base_request(
        FigureInput::Svg {
            content: "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"200\" height=\"100\"><text x=\"10\" y=\"30\">First sentence here. Second sentence follows.</text></svg>".to_string(),
        },
        &out,
    );
    let rejected = audit_figure_request(&prose);
    assert!(!rejected.passed);
    assert!(rejected.findings.iter().any(|f| f.code == "prose_block"));

    // A rendered figure receipt feeds the existing deterministic depth audit.
    let depth_input = FigureAuditInput {
        role: FigureRole::MethodDiagram,
        box_count: Some(3),
        concrete_examples: None,
        has_quantitative_values: Some(true),
        labels: vec!["Encoder Block".to_string(), "42.3% mAP".to_string()],
        label_budget_chars: Some(32),
        is_decorative_only: false,
        prose_chars: None,
        caption_dependent: None,
        panel_width_fraction: None,
        panel_gutter_cm: None,
        panel_vertical_alignment: None,
        font_size_pt: None,
        palette: None,
        text_overlaps: None,
        graphic_overlaps: None,
        edge_clipped: None,
        t2i_assisted: None,
    };
    let depth = audit_figure_depth(&depth_input);
    assert!(
        depth.findings.is_empty(),
        "valid method diagram must pass figure depth audit: {depth:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn request_json_round_trips() {
    let req = base_request(
        FigureInput::Svg {
            content: sample_svg("Encoder Block"),
        },
        Path::new("/tmp/example.pdf"),
    );
    let value = serde_json::to_value(&req).unwrap();
    assert_eq!(value["input"]["kind"], json!("svg"));
    let parsed: FigureRenderRequest = serde_json::from_value(value).unwrap();
    assert_eq!(parsed, req);
}
