//! Real Chromium single-pass CDP integration spec for `tofu-visual`:
//! verifies that ONE isolated Chromium session simultaneously performs:
//! - LaTeX Computer Modern `{{MATH:...}}` + 314-icon `{{ICON:...}}` macro expansion
//! - Unified DOM QA (ink overlaps, WCAG contrast, SVG arrow anchoring, real whitespace/panel telemetry)
//! - Lossless `VisualScene` extraction (`data-region`, native `<table>`, connectors, SVG assets, palette tokens)
//! - Embedded-font vector PDF printing + PNG preview capture.

use std::path::Path;
use tofu_browser::pdf_print::managed_chromium;
use tofu_browser::visual_session::{execute_visual_batch, PdfPageSpec, VisualPageRequest};
use tofu_visual::dom_qa::{build_dom_qa_js, evaluate_dom_qa, DomQaPolicy};
use tofu_visual::expand_all_visual_macros;
use tofu_visual::scene::{build_scene_extract_js, PaletteTokens, VisualElement, VisualScene};

#[test]
fn single_pass_cdp_extracts_regions_native_table_math_icons_and_real_telemetry() {
    let Some(chromium) = managed_chromium(Path::new(".")) else {
        return;
    };

    let raw_html = r##"<!doctype html>
<html>
<head>
<meta charset="utf-8">
<style>
  @page { size: 165mm 80mm; margin: 0; }
  * { box-sizing: border-box; }
  html, body { margin: 0; padding: 0; width: 165mm; height: 80mm; background: #FFFFFF; color: #1E293B; font-family: Inter, sans-serif; font-size: 9pt; overflow: hidden; }
  .grid { display: flex; gap: 12px; padding: 14px; width: 100%; height: 100%; }
  .zone { flex: 1; background: #F1F5F9; border: 1px dashed #CBD5E1; border-radius: 6px; padding: 10px; }
  .card { background: #FFFFFF; border: 1px solid #1D4E6E; border-radius: 4px; padding: 8px; margin-bottom: 8px; }
  table { width: 100%; border-collapse: collapse; font-size: 8.5pt; }
  th { background: #1D4E6E; color: #FFFFFF; padding: 4px 6px; text-align: left; }
  td { background: #FFFFFF; color: #1E293B; padding: 4px 6px; border-bottom: 1px solid #CBD5E1; }
</style>
</head>
<body>
  <div class="grid">
    <div class="zone" data-region="stage_mechanism">
      <div class="card">
        <div>{{ICON:shield_check:cobalt:16}} <strong>Gated Update</strong></div>
        <div>{{MATH:\mathcal{L}_{\mathrm{ours}} = \alpha + \beta|9|#1D4E6E}}</div>
      </div>
      <svg width="200" height="44" viewBox="0 0 200 44">
        <defs>
          <marker id="arr" markerWidth="6" markerHeight="6" refX="5" refY="3" orient="auto">
            <path d="M0,0 L6,3 L0,6 Z" fill="#1D4E6E"/>
          </marker>
        </defs>
        <rect x="4" y="8" width="64" height="28" rx="4" fill="#FFFFFF" stroke="#1D4E6E" stroke-width="1"/>
        <text x="36" y="25" text-anchor="middle" font-size="9" fill="#1E293B">Input</text>
        <line x1="68" y1="22" x2="122" y2="22" stroke="#1D4E6E" stroke-width="1.2" marker-end="url(#arr)"/>
        <rect x="124" y="8" width="70" height="28" rx="4" fill="#FFFFFF" stroke="#A83E30" stroke-width="1"/>
        <text x="159" y="25" text-anchor="middle" font-size="9" fill="#1E293B">Output</text>
      </svg>
    </div>
    <div class="zone" data-region="stage_results">
      <table>
        <thead><tr><th>Method</th><th>EM (%)</th></tr></thead>
        <tbody>
          <tr><td>Baseline</td><td>61.4</td></tr>
          <tr><td>Ours</td><td>78.2</td></tr>
        </tbody>
      </table>
    </div>
  </div>
</body>
</html>"##;

    let expanded = expand_all_visual_macros(raw_html);
    assert!(!expanded.contains("{{ICON:"));
    assert!(!expanded.contains("{{MATH:"));

    let width_mm = 165.0;
    let height_mm = 80.0;
    let vp_w = ((width_mm / 25.4) * 96.0_f64).round() as u32;
    let vp_h = ((height_mm / 25.4) * 96.0_f64).round() as u32;
    let width_pt = width_mm * 72.0 / 25.4;
    let height_pt = height_mm * 72.0 / 25.4;

    let req = VisualPageRequest {
        html: expanded,
        viewport_width: vp_w,
        viewport_height: vp_h,
        capture_scale: 1.5,
        omit_background: false,
        eval_probes: vec![
            ("dom_qa".into(), build_dom_qa_js(vp_w, vp_h)),
            (
                "vector_scene".into(),
                build_scene_extract_js(width_pt, height_pt),
            ),
        ],
        print_pdf: Some(PdfPageSpec::from_mm(width_mm, height_mm, 1.0)),
        capture_png: true,
    };

    let outputs = execute_visual_batch(&chromium, &[req]).expect("single-pass CDP batch");
    let out = &outputs[0];

    let audit = evaluate_dom_qa(
        &out.probe_results["dom_qa"],
        &DomQaPolicy::paper_figure(6.0),
    );
    assert!(audit.passed, "DOM QA findings: {:?}", audit.findings);
    assert_eq!(audit.telemetry.panel_count, 2);
    assert_eq!(
        audit.telemetry.region_ids,
        vec!["stage_mechanism", "stage_results"]
    );
    assert!(audit.telemetry.has_table);
    assert!(audit.telemetry.has_icons);
    assert!(audit.telemetry.whitespace_ratio > 0.05 && audit.telemetry.whitespace_ratio < 0.95);

    let mut scene: VisualScene =
        serde_json::from_value(out.probe_results["vector_scene"].clone()).expect("VisualScene");
    scene.bind_palette_tokens(PaletteTokens::for_academic_palette("editorial"));

    assert_eq!(scene.regions.len(), 2);
    assert!(scene
        .elements
        .iter()
        .any(|e| matches!(e, VisualElement::Table { headers, rows, .. } if headers == &["Method", "EM (%)"] && rows.len() == 2)));
    assert!(scene.elements.iter().any(
        |e| matches!(e, VisualElement::Connector { arrow_end, .. } if arrow_end == "triangle")
    ));
    assert!(scene
        .elements
        .iter()
        .any(|e| matches!(e, VisualElement::SvgAsset { .. })));
    assert!(scene.elements.iter().any(|e| matches!(
        e,
        VisualElement::Shape {
            stroke_token: Some(tok),
            ..
        } if tok == "$primary"
    )));

    assert!(out
        .pdf_bytes
        .as_ref()
        .is_some_and(|b| b.starts_with(b"%PDF-")));
    assert!(out
        .png_bytes
        .as_ref()
        .is_some_and(|b| b.starts_with(b"\x89PNG\r\n\x1a\n")));
}
