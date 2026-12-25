//! Minimal desensitized synthetic fixtures for the PDF visible-ink geometry audit.
//!
//! These fixtures are small inline SVG/XML pairs (plus tiny generated pages) that
//! reproduce the review cases without carrying any real paper PDFs:
//! - positive visible-edge stroke area (including near-miss 2.7-style edge contact),
//! - same-run overprinted glyph collisions,
//! - fill-rule holes (even-odd and non-zero) with text/fill/short horizontal stroke
//!   inside the hole and no double-counted area,
//! - slanted/curved strokes, gradient fills, and masks fail closed as unverified,
//! - bad SVG pages are retained as unverified placeholders beside good siblings.

use serde_json::Value;
use tofu_paper::document_engine;

const XML_A: &str = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="32" xMax="28" yMax="40">A</word></line>
</page></doc>"#;

fn audit_svg(svg: &str, xml: &str) -> (Vec<document_engine::PdfPageGraphics>, Value) {
    let pages = document_engine::parse_mutool_svg_graphics(svg).expect("parse svg pages");
    let report = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
    (pages, report)
}

fn has_error(report: &Value, needle: &str) -> bool {
    report["blocking_errors"].as_array().is_some_and(|arr| {
        arr.iter()
            .any(|e| e.as_str().is_some_and(|s| s.contains(needle)))
    })
}

#[test]
fn visible_edge_positive_stroke_area_is_reported_but_tangent_is_not() {
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>"#;
    let glyph =
        r##"<use data-text="A" xlink:href="#font_1_1" transform="matrix(8 0 0 -8 20 40)"/>"##;

    // Stroke centerline x=19.98 is outside the glyph (x>=20); its visible right edge
    // x=20.01 overlaps 0.01pt x 8pt = 0.08pt^2 of glyph ink. A centerline-only gate
    // under-reported this real visible-edge overlap (the 2.7 edge case).
    let edge_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 19.98 25 V 45" fill="none" stroke="#111" stroke-width="0.06"/>{glyph}</svg>"##
    );
    let (_pages, report) = audit_svg(&edge_svg, XML_A);
    assert_eq!(report["passed"], false, "{report}");
    assert_eq!(report["unverified"], false, "{report}");
    assert_eq!(
        report["graphic_text_overlaps"].as_array().unwrap().len(),
        1,
        "{report}"
    );
    let item = &report["graphic_text_overlaps"][0];
    assert_eq!(item["word"], "A");
    assert_eq!(item["graphic_kind"], "vertical_stroke");
    let area = item["overlap_area_pt2"].as_f64().unwrap();
    assert!(area > 0.0 && area < 0.5, "area={area} report={report}");

    // Negative test: the same stroke shifted so its right edge is exactly tangent to
    // the glyph (x=20.0) has zero intersection area and must not be reported.
    let tangent_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 19.97 25 V 45" fill="none" stroke="#111" stroke-width="0.06"/>{glyph}</svg>"##
    );
    let (_pages, report) = audit_svg(&tangent_svg, XML_A);
    assert_eq!(
        report["passed"], true,
        "tangent stroke must not collide: {report}"
    );
    assert_eq!(
        report["graphic_text_overlaps"],
        serde_json::json!([]),
        "{report}"
    );
}

#[test]
fn same_run_overprinted_glyphs_are_detected_and_positive_gap_is_not() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="10" yMin="30" xMax="28" yMax="40">AB</word></line>
</page></doc>"#;
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>"#;
    // Origins 10 and 18 chain into one painted run "AB" (adjacent glyph advance);
    // their ink overlaps 2pt x 10pt = 20pt^2.
    let overlap_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}
<use data-text="A" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 10 40)"/>
<use data-text="B" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 18 40)"/>
</svg>"##
    );
    let (pages, report) = audit_svg(&overlap_svg, xml);
    assert_eq!(
        pages[0].text_runs.len(),
        1,
        "glyphs must share one run: {report}"
    );
    assert_eq!(report["passed"], false, "{report}");
    let tt = report["text_text_overlaps"].as_array().unwrap();
    assert_eq!(tt.len(), 1, "{report}");
    assert_eq!(tt[0]["word_a"], "AB");
    assert_eq!(tt[0]["word_b"], "AB");
    assert_eq!(tt[0]["glyph_pairs"], 1);
    assert!(
        (tt[0]["overlap_area_pt2"].as_f64().unwrap() - 20.0).abs() < 0.5,
        "{report}"
    );

    // Negative test: a 0.072pt positive gap inside one run is a near-neighbor, not an overlap.
    let gap_svg = format!(
        r##"<svg width="200pt" height="100pt">{font}
<use data-text="A" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 10 40)"/>
<use data-text="B" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 20.072 40)"/>
</svg>"##
    );
    let (_pages, report) = audit_svg(&gap_svg, xml);
    assert_eq!(
        report["passed"], true,
        "positive gap must not collide: {report}"
    );
    assert_eq!(
        report["text_text_overlaps"],
        serde_json::json!([]),
        "{report}"
    );
}

#[test]
fn evenodd_thin_frame_hole_does_not_double_count_area() {
    let xml = r#"<doc><page width="120" height="120">
  <line><word xMin="0" yMin="0" xMax="100" yMax="100">W</word></line>
</page></doc>"#;
    // Outer 100x100 minus 98x98 hole = 396pt^2 of ink. Treating the hole as ink
    // (and adding it instead of subtracting it) reported 10000+9604=19604pt^2 (~ratio 2).
    let svg = r##"<svg width="120pt" height="120pt">
<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>
<use data-text="W" xlink:href="#font_1_1" transform="matrix(100 0 0 -100 0 100)"/>
<path d="M0 0 H100 V100 H0 Z M1 1 H99 V99 H1 Z" fill="#000" fill-rule="evenodd"/>
</svg>"##;
    let (_pages, report) = audit_svg(svg, xml);
    assert_eq!(report["passed"], false, "{report}");
    let item = &report["graphic_text_overlaps"][0];
    let area = item["overlap_area_pt2"].as_f64().unwrap();
    assert!(
        (area - 396.0).abs() < 5.0,
        "hole-aware area should be ~396pt^2, got {area}: {report}"
    );
    assert!(
        area < 1000.0,
        "area must not double-count the hole: {report}"
    );
}

#[test]
fn evenodd_hole_excludes_text_inside() {
    let xml = r#"<doc><page width="100" height="100">
  <line><word xMin="45" yMin="45" xMax="55" yMax="55">X</word></line>
</page></doc>"#;
    let svg = r##"<svg width="100pt" height="100pt">
<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>
<path d="M10 10 H90 V90 H10 Z M30 30 H70 V70 H30 Z" fill="#000" fill-rule="evenodd"/>
<use data-text="X" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 45 55)"/>
</svg>"##;
    let (_pages, report) = audit_svg(svg, xml);
    assert_eq!(
        report["passed"], true,
        "text inside an even-odd hole is not overlapped: {report}"
    );
    assert_eq!(report["unverified"], false, "{report}");
}

#[test]
fn nonzero_glyph_hole_treats_inner_fill_and_short_stroke_as_empty() {
    let base = r##"<svg width="100pt" height="100pt">
<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z M.25 .25 V.75 H.75 V.25 Z"/></defs>
<use data-text="O" xlink:href="#font_1_1" transform="matrix(80 0 0 -80 10 90)"/>"##;
    let xml = r#"<doc><page width="100" height="100">
  <line><word xMin="10" yMin="10" xMax="90" yMax="90">O</word></line>
</page></doc>"#;

    // Filled patch painted after the glyph but wholly inside its hole (30..70) is not
    // covering glyph ink; the hole must not be treated as painted ink.
    let fill_in_hole =
        format!(r##"{base}<rect x="40" y="40" width="20" height="20" fill="#000"/></svg>"##);
    let (pages, report) = audit_svg(&fill_in_hole, xml);
    assert_eq!(
        pages[0].glyphs[0].contours.len(),
        2,
        "glyph needs outer+hole contours"
    );
    assert_eq!(
        report["passed"], true,
        "fill inside glyph hole is not an overlap: {report}"
    );
    assert_eq!(report["unverified"], false, "{report}");

    // Short horizontal stroke through the hole center must not cross glyph ink even
    // though the glyph's bbox centroid lies inside the stroke quad.
    let stroke_in_hole = format!(
        r##"{base}<path d="M 35 50 H 65" fill="none" stroke="#111" stroke-width="0.5"/></svg>"##
    );
    let (_pages, report) = audit_svg(&stroke_in_hole, xml);
    assert_eq!(
        report["passed"], true,
        "short stroke inside glyph hole is not an overlap: {report}"
    );
    assert_eq!(
        report["graphic_text_overlaps"],
        serde_json::json!([]),
        "{report}"
    );
}

#[test]
fn evenodd_glyph_hole_with_same_winding_contours_is_respected() {
    let xml = r#"<doc><page width="100" height="100">
  <line><word xMin="10" yMin="10" xMax="90" yMax="90">O</word></line>
</page></doc>"#;
    // Both contours wind the same way; fill-rule=evenodd makes the inner one a hole.
    let svg = r##"<svg width="100pt" height="100pt">
<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z M.25 .25 H.75 V.75 H.25 Z"/></defs>
<use data-text="O" xlink:href="#font_1_1" fill-rule="evenodd" transform="matrix(80 0 0 -80 10 90)"/>
<rect x="40" y="40" width="20" height="20" fill="#000"/>
<path d="M 35 50 H 65" fill="none" stroke="#111" stroke-width="0.5"/>
</svg>"##;
    let (_pages, report) = audit_svg(svg, xml);
    assert_eq!(
        report["passed"], true,
        "even-odd glyph hole excludes inner fill/stroke: {report}"
    );
}

#[test]
fn slanted_and_curved_strokes_fail_closed_only_when_near_text() {
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs>"#;
    let glyph =
        r##"<use data-text="A" xlink:href="#font_1_1" transform="matrix(8 0 0 -8 20 40)"/>"##;
    for (label, path) in [
        ("slanted", r#"M 5 45 L 35 25"#),
        ("curved", r#"M 10 40 C 20 10 30 60 40 30"#),
    ] {
        let svg = format!(
            r##"<svg width="200pt" height="100pt">{font}<path d="{path}" fill="none" stroke="#111" stroke-width="0.4"/>{glyph}</svg>"##
        );
        let (_pages, report) = audit_svg(&svg, XML_A);
        assert_eq!(report["passed"], false, "{label}: {report}");
        assert_eq!(report["unverified"], true, "{label}: {report}");
        assert!(
            has_error(&report, "non-axis-aligned or curved segment"),
            "{label}: {report}"
        );
    }

    // Negative test: the same curved stroke far away from any text does not taint a clean page.
    let away = format!(
        r##"<svg width="200pt" height="100pt">{font}<path d="M 120 80 C 130 70 140 90 150 75" fill="none" stroke="#111" stroke-width="0.4"/>{glyph}</svg>"##
    );
    let (_pages, report) = audit_svg(&away, XML_A);
    assert_eq!(
        report["passed"], true,
        "distant curve must not collide: {report}"
    );
    assert_eq!(report["unverified"], false, "{report}");
}

#[test]
fn gradient_and_mask_paints_fail_closed_when_overlapping_text() {
    let font = r#"<defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/><linearGradient id="grad"><stop offset="0"/><stop offset="1"/></linearGradient></defs>"#;
    let glyph =
        r##"<use data-text="A" xlink:href="#font_1_1" transform="matrix(8 0 0 -8 20 40)"/>"##;

    // Gradient fill painted BEFORE text over the label bounds is still unmeasurable.
    let gradient_before = format!(
        r##"<svg width="200pt" height="100pt">{font}
<path d="M15 25 H35 V45 H15 Z" fill="url(#grad)"/>{glyph}</svg>"##
    );
    let (_pages, report) = audit_svg(&gradient_before, XML_A);
    assert_eq!(report["passed"], false, "{report}");
    assert_eq!(report["unverified"], true, "{report}");
    assert!(has_error(&report, "pattern/gradient"), "{report}");

    // Gradient stroke is non-solid paint and must fail closed too.
    let gradient_stroke = format!(
        r##"<svg width="200pt" height="100pt">{font}
<path d="M 20 25 V 45" fill="none" stroke="url(#grad)" stroke-width="0.5"/>{glyph}</svg>"##
    );
    let (_pages, report) = audit_svg(&gradient_stroke, XML_A);
    assert_eq!(report["unverified"], true, "{report}");
    assert!(has_error(&report, "non-solid stroke paint"), "{report}");

    // Masked fill overlapping text bounds is unmeasurable alpha.
    let masked_fill = format!(
        r##"<svg width="200pt" height="100pt">{font}
<defs><mask id="m"><rect x="15" y="25" width="20" height="20" fill="#fff"/></mask></defs>
<g mask="url(#m)"><path d="M15 25 H35 V45 H15 Z" fill="#000"/></g>{glyph}</svg>"##
    );
    // Note: the second <defs> is stripped by the parser alongside the first.
    let (_pages, report) = audit_svg(&masked_fill, XML_A);
    assert_eq!(report["passed"], false, "{report}");
    assert_eq!(report["unverified"], true, "{report}");
    assert!(has_error(&report, "soft mask"), "{report}");

    // Masked text itself has unmeasurable alpha.
    let masked_text = format!(
        r##"<svg width="200pt" height="100pt">{font}
<defs><mask id="m"><rect x="0" y="0" width="200" height="100" fill="#fff"/></mask></defs>
<g mask="url(#m)">{glyph}</g></svg>"##
    );
    let (_pages, report) = audit_svg(&masked_text, XML_A);
    assert_eq!(report["unverified"], true, "{report}");
    assert!(has_error(&report, "soft mask"), "{report}");

    // Negative test: a gradient/mask far from text bounds does not taint a clean page.
    let away = format!(
        r##"<svg width="200pt" height="100pt">{font}
<path d="M120 70 H160 V90 H120 Z" fill="url(#grad)"/>{glyph}</svg>"##
    );
    let (_pages, report) = audit_svg(&away, XML_A);
    assert_eq!(report["passed"], true, "{report}");
    assert_eq!(report["unverified"], false, "{report}");
}

#[test]
fn bad_svg_pages_are_retained_as_unverified_placeholders() {
    let xml = r#"<doc>
<page width="100" height="100"><line><word xMin="10" yMin="10" xMax="20" yMax="20">A</word></line></page>
<page width="100" height="100"><line><word xMin="10" yMin="10" xMax="20" yMax="20">B</word></line></page>
</doc>"#;
    // Page 1 is unparseable (unsupported circle); page 2 is measurable.
    let svg = r##"<svg width="100pt" height="100pt"><circle cx="10" cy="10" r="5" fill="black"/></svg>
<svg width="100pt" height="100pt"><defs><path id="font_1_1" d="M0 0 H1 V1 H0 Z"/></defs><use data-text="B" xlink:href="#font_1_1" transform="matrix(10 0 0 -10 10 20)"/></svg>"##;
    let pages = document_engine::parse_mutool_svg_graphics(svg).expect("bad page retained");
    assert_eq!(pages.len(), 2);
    assert!(pages[0].unverified_reason.is_some());
    assert!(pages[1].unverified_reason.is_none());
    assert!(!pages[1].glyphs.is_empty());
    let report = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    assert_eq!(report["unverified"], true, "{report}");
    assert_eq!(report["graphic_pages_checked"], 2);
    assert!(has_error(&report, "page 1"), "{report}");
    assert!(
        has_error(&report, "pdf_graphic_geometry_unverified"),
        "{report}"
    );

    // A single bad page is retained instead of collapsing the whole parse into Err.
    let single = document_engine::parse_mutool_svg_graphics(
        r#"<svg width="100pt" height="100pt"><circle cx="10" cy="10" r="5" fill="black"/></svg>"#,
    )
    .expect("single bad page retained");
    assert_eq!(single.len(), 1);
    assert!(single[0].unverified_reason.is_some());

    // Output without any svg root still errors.
    assert!(document_engine::parse_mutool_svg_graphics("not svg").is_err());
}

#[test]
fn svg_group_defined_font_glyphs_are_resolved_without_page_loss() {
    let xml = r#"<doc><page width="100" height="100">
  <line><word xMin="10" yMin="10" xMax="30" yMax="30">Q</word></line>
</page></doc>"#;
    // Type3-style glyph definition as `<g id="font_..."><path .../></g>`.
    let svg = r##"<svg width="100pt" height="100pt">
<defs><g id="font_21_188"><path d="M0 0 H1 V1 H0 Z" transform="matrix(1 0 0 1 0 0)"/></g></defs>
<use data-text="Q" xlink:href="#font_21_188" transform="matrix(20 0 0 -20 10 30)"/>
</svg>"##;
    let (pages, report) = audit_svg(svg, xml);
    assert_eq!(pages.len(), 1);
    assert!(pages[0].unverified_reason.is_none());
    assert_eq!(pages[0].glyphs.len(), 1);
    assert_eq!(report["graphic_pages_checked"], 1);
    assert_eq!(report["unverified"], false, "{report}");
}
