//! Behavioral PDF occlusion/clipping audit over real pdflatex+mutool+pdftotext output.
//!
//! The audit must:
//! - detect opaque fills/shapes painted AFTER text (white patch, legend over annotation,
//!   rotated rect/polygon over a rotated label),
//! - detect glyphs cut by clip-path regions and page bounds (horizontal and rotated text),
//! - NOT flag backgrounds/cards painted BEFORE text or rotated labels whose AABB merely
//!   touches a nearby shape (glyph-ink geometry, not word AABB),
//! - fail closed (`unverified`) when glyph geometry cannot be extracted.

use serde_json::Value;
use std::path::Path;
use std::process::Command;
use tofu_paper::document_engine;

fn tool_available(name: &str) -> bool {
    Command::new(name)
        .arg("-v")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn compile_tex(dir: &Path, stem: &str, body: &str) -> Result<std::path::PathBuf, String> {
    let tex = format!(
        "\\documentclass[border=3pt]{{standalone}}\n\
         \\usepackage{{tikz}}\n\
         \\usepackage{{pgfplots}}\n\
         \\pgfplotsset{{compat=1.18}}\n\
         \\begin{{document}}\n{body}\n\\end{{document}}\n"
    );
    let tex_path = dir.join(format!("{stem}.tex"));
    std::fs::write(&tex_path, tex).map_err(|e| e.to_string())?;
    let out = Command::new("pdflatex")
        .current_dir(dir)
        .args([
            "-interaction=batchmode",
            "-halt-on-error",
            &format!("{stem}.tex"),
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "pdflatex failed for {stem}: {}",
            String::from_utf8_lossy(&out.stdout)
        ));
    }
    Ok(dir.join(format!("{stem}.pdf")))
}

fn audit_pdf(pdf: &Path) -> (Value, Value) {
    let xml = Command::new("pdftotext")
        .args(["-bbox-layout"])
        .arg(pdf)
        .arg("-")
        .output()
        .expect("pdftotext");
    assert!(xml.status.success());
    let xml = String::from_utf8_lossy(&xml.stdout).to_string();
    let svg = Command::new("mutool")
        .args(["draw", "-q", "-F", "svg", "-o", "-"])
        .arg(pdf)
        .output()
        .expect("mutool");
    assert!(svg.status.success());
    let svg = String::from_utf8_lossy(&svg.stdout).to_string();
    let pages = document_engine::parse_mutool_svg_graphics(&svg)
        .unwrap_or_else(|e| panic!("parse mutool SVG for {}: {e}", pdf.display()));
    let visual = document_engine::audit_pdf_visual_geometry(
        &xml,
        document_engine::PdfVisualMode::StandaloneFigure {
            target_width_cm: 14.0,
        },
    );
    let graphic = document_engine::audit_pdf_graphic_overlaps(&xml, &pages);
    (visual, graphic)
}

#[test]
fn synthetic_pdf_paint_order_and_clipping_behavior() {
    if !tool_available("pdflatex") || !tool_available("mutool") || !tool_available("pdftotext") {
        eprintln!("skipping synthetic PDF behavior: pdflatex/mutool/pdftotext unavailable");
        return;
    }
    let dir = tempfile::tempdir().expect("tempdir");
    let cases: Vec<(&str, &str, bool, Option<&str>)> = vec![
        (
            "normal_control",
            r#"\begin{tikzpicture}[font=\small]
  \fill[blue!6, rounded corners=2pt] (0,0) rectangle (6,3.2);
  \fill[blue!65!black] (0,2.6) rectangle (6,3.2);
  \node[white] at (3,2.9) {Method Comparison};
  \filldraw[fill=white, draw=black!40] (4.2,0.3) rectangle (5.8,1.5);
  \node[right, font=\scriptsize] at (4.7,1.25) {Ours};
  \draw[thick, blue!70!black] (4.35,1.25) -- (4.65,1.25);
  \fill[blue!50] (0.5,0.3) rectangle (1.1,1.9);
  \node[above, font=\scriptsize] at (0.8,1.9) {78.2};
  \node[rotate=45, font=\scriptsize] at (2.2,2.0) {long-tick};
  \node[rotate=45, font=\scriptsize] at (2.7,2.0) {other-tick};
\end{tikzpicture}"#,
            true,
            None,
        ),
        (
            "white_patch_after_text",
            r#"\begin{tikzpicture}[font=\small]
  \node at (1.5,1.5) {VisibleLabel};
  \fill[white] (1.2,1.1) rectangle (2.7,1.9);
  \node at (4,1.5) {Control};
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_overlaps]"),
        ),
        (
            "white_page_fill_after_text",
            r#"\begin{tikzpicture}[font=\small]
  \node at (2.5,1.5) {ErasedByPage};
  \fill[white] (0,0) rectangle (5,3);
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_overlaps]"),
        ),
        (
            "white_page_fill_before_text",
            r#"\begin{tikzpicture}[font=\small]
  \fill[white] (0,0) rectangle (5,3);
  \fill[blue!6] (0,0) rectangle (5,3);
  \node at (2.5,1.5) {ReadableOnCard};
\end{tikzpicture}"#,
            true,
            None,
        ),
        (
            "card_after_text",
            r#"\begin{tikzpicture}[font=\small]
  \node at (2.5,1.5) {CoveredByCard};
  \fill[blue!6, rounded corners=2pt] (1,0.8) rectangle (4,2.2);
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_overlaps]"),
        ),
        (
            "rotated_white_cover",
            r#"\begin{tikzpicture}[font=\small]
  \node[rotate=35] at (3,1.5) {RotatedCoveredLabel};
  \fill[white] (2.6,1.1) rectangle (4.2,2.0);
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_overlaps]"),
        ),
        (
            "rotated_polygon_cover",
            r#"\begin{tikzpicture}[font=\small]
  \node[rotate=-25] at (2.2,1.5) {RotatedPolygonCover};
  \fill[white, rotate around={20:(2,1.5)}] (1.4,1.0) rectangle (2.8,2.0);
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_overlaps]"),
        ),
        (
            "rotated_on_card_behind_and_corner_clear",
            r#"\begin{tikzpicture}[font=\small]
  \fill[blue!6, rounded corners=2pt] (0,0) rectangle (6,3);
  \node[rotate=45] at (3,1.5) {RotatedLongLabel};
  \fill[white] (0.2,0.2) rectangle (0.9,0.9);
\end{tikzpicture}"#,
            true,
            None,
        ),
        (
            "clip_rect_partial",
            r#"\begin{tikzpicture}[font=\small]
  \begin{scope}
    \clip (0,0) rectangle (2,2);
    \node at (1.5,1) {StraddlesEdge};
  \end{scope}
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_clipped]"),
        ),
        (
            "clip_rect_inside",
            r#"\begin{tikzpicture}[font=\small]
  \begin{scope}
    \clip (0,0) rectangle (4,3);
    \node at (2,1.5) {InsideClip};
  \end{scope}
\end{tikzpicture}"#,
            true,
            None,
        ),
        (
            "clip_circle_rotated",
            r#"\begin{tikzpicture}[font=\small]
  \begin{scope}
    \clip (0,0) circle (1.2);
    \node[rotate=30] at (1.5,1.5) {RotatedClipped};
  \end{scope}
  \node at (4,1.5) {Control};
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_clipped]"),
        ),
        (
            "legend_covers_annotation",
            r#"\begin{tikzpicture}[font=\small]
\begin{axis}[width=7cm,height=4.5cm,xmin=0,xmax=4,ymin=0,ymax=4,
  legend pos=north east, legend style={font=\scriptsize,fill=white,draw=black!40},
  xtick={0,1,2,3,4}, ytick={0,1,2,3,4}]
\addplot+[mark=*] coordinates {(0,0) (1,1) (2,2) (3,3) (4,4)};
\addlegendentry{Proposed method}
\addplot+[mark=square*] coordinates {(0,1) (1,2) (2,3) (3,4) (4,4.2)};
\addlegendentry{Baseline method}
\node[font=\scriptsize] at (axis cs:3.0,3.3) {CoveredAnnotation};
\end{axis}
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_overlaps]"),
        ),
        (
            "page_edge_clip",
            r#"\begin{tikzpicture}[font=\small]
  \useasboundingbox (0,0) rectangle (3,2);
  \node at (3.3,1) {OutOfPageLabel};
\end{tikzpicture}"#,
            false,
            Some("[graphic_text_clipped]"),
        ),
    ];

    for (stem, body, expect_pass, expect_prefix) in cases {
        let pdf = compile_tex(dir.path(), stem, body).unwrap_or_else(|e| panic!("{e}"));
        let (_visual, graphic) = audit_pdf(&pdf);
        assert_eq!(
            graphic["passed"].as_bool(),
            Some(expect_pass),
            "{stem}: {graphic}"
        );
        // The legend case contains slanted plot-line strokes, which cannot be measured
        // as axis-aligned stroke ink; it must fail closed as unverified rather than pass.
        let expect_unverified = stem == "legend_covers_annotation";
        assert_eq!(
            graphic["unverified"], expect_unverified,
            "{stem}: {graphic}"
        );
        if let Some(prefix) = expect_prefix {
            let errs = graphic["blocking_errors"]
                .as_array()
                .expect("blocking errors");
            assert!(
                errs.iter()
                    .any(|e| e.as_str().is_some_and(|s| s.starts_with(prefix))),
                "{stem}: expected {prefix} in {errs:?}"
            );
        } else {
            assert_eq!(graphic["blocking_errors"], serde_json::json!([]), "{stem}");
        }
    }
}

#[test]
fn graphic_audit_fails_closed_when_text_glyph_geometry_is_unavailable() {
    let xml = r#"<doc><page width="200" height="100">
  <line><word xMin="20" yMin="30" xMax="60" yMax="40">Hello</word></line>
</page></doc>"#;
    // Only graphics; mutool SVG exposed no `<use data-text>` glyph geometry.
    let svg =
        r#"<svg width="200pt" height="100pt"><image x="10" y="20" width="80" height="30" /></svg>"#;
    let pages = document_engine::parse_mutool_svg_graphics(svg).expect("svg");
    let report = document_engine::audit_pdf_graphic_overlaps(xml, &pages);
    assert_eq!(report["passed"], false, "{report}");
    assert_eq!(report["unverified"], true, "{report}");
    let errs = report["blocking_errors"].as_array().unwrap();
    assert!(
        errs.iter().any(|e| e
            .as_str()
            .is_some_and(|s| s.starts_with("[pdf_graphic_geometry_unverified]"))),
        "{errs:?}"
    );

    // Unsupported painted elements/transforms retain an unverified placeholder page
    // instead of passing silently or dropping the page.
    let unsupported =
        r#"<svg width="100pt" height="50pt"><circle cx="20" cy="20" r="10" fill="black"/></svg>"#;
    let bad_pages =
        document_engine::parse_mutool_svg_graphics(unsupported).expect("bad page retained");
    assert_eq!(bad_pages.len(), 1);
    assert!(bad_pages[0].unverified_reason.is_some());
    let bad_transform = r#"<svg width="100pt" height="50pt"><path transform="rotate(15)" d="M0 0 H10 V10 H0 Z" fill="black"/></svg>"#;
    let bad_transform =
        document_engine::parse_mutool_svg_graphics(bad_transform).expect("bad page retained");
    assert!(bad_transform[0].unverified_reason.is_some());
    assert!(document_engine::parse_mutool_svg_graphics("").is_err());
}
