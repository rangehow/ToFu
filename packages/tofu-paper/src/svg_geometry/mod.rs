//! Quantitative PDF visual geometry (`pdftotext -bbox-layout`) and
//! paint-order-aware SVG occlusion engine (`mutool draw -F svg`).

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

mod geom2d;
mod occlusion;
mod svg_parse;

pub use occlusion::audit_pdf_graphic_overlaps;
pub use svg_parse::parse_mutool_svg_graphics;

use geom2d::ClipDef;

// ── 3b. Quantitative PDF Visual Geometry Auditor (`pdftotext -bbox-layout`) ─

/// Word bounding box parsed from `pdftotext -bbox-layout` XML (in PDF points, 72 pt = 1 in).
#[derive(Debug, Clone)]
pub struct PdfWordBox {
    pub text: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    pub line_id: usize,
}

impl PdfWordBox {
    pub fn width(&self) -> f64 {
        (self.x_max - self.x_min).max(0.0)
    }

    pub fn height(&self) -> f64 {
        (self.y_max - self.y_min).max(0.0)
    }
}

/// Parsed page geometry from `pdftotext -bbox-layout`.
#[derive(Debug, Clone)]
pub struct PdfPageBoxes {
    pub page: usize,
    pub width_pt: f64,
    pub height_pt: f64,
    pub words: Vec<PdfWordBox>,
}

/// A point in PDF/SVG page coordinates (72 pt = 1 in).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PdfPoint {
    pub x: f64,
    pub y: f64,
}

/// Whether a glyph is fully painted, cut by a clip region/page edge, or completely clipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PdfClipState {
    Visible,
    PartiallyClipped,
    FullyClipped,
}

/// SVG/PDF fill rule governing how nested contours form holes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PdfFillRule {
    #[default]
    NonZero,
    EvenOdd,
}

/// One painted text glyph extracted from `mutool draw -F svg` (`<use data-text=...>`).
#[derive(Debug, Clone, PartialEq)]
pub struct PdfGlyphBox {
    pub page: usize,
    /// Paint order index shared with graphics on the same page.
    pub order: usize,
    pub run_id: usize,
    pub text: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    /// Flattened glyph ink contours transformed into page coordinates.
    pub contours: Vec<Vec<PdfPoint>>,
    /// Fill rule for the glyph outline (holes are excluded from ink).
    pub fill_rule: PdfFillRule,
    /// True when the glyph is painted inside a soft `<mask>` (alpha not measurable).
    pub masked: bool,
    pub clip_state: PdfClipState,
    /// Active clipPath indices for this glyph.
    pub clip_idxs: Vec<usize>,
}

/// One contiguous painted text run (word) grouping glyphs from the SVG paint stream.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfTextRun {
    pub run_id: usize,
    pub page: usize,
    pub order: usize,
    pub text: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
}

/// Graphic bounding box parsed from `mutool draw -F svg` output (PDF points, 72 pt = 1 in).
#[derive(Debug, Clone, PartialEq)]
pub struct PdfGraphicBox {
    pub page: usize,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    /// Source SVG element kind (`image`, `path`, `rect`).
    pub kind: String,
    /// Paint order index shared with glyphs on the same page.
    pub order: usize,
    /// True when the element paints a filled area (or is a raster image) with non-zero alpha.
    pub fill_painted: bool,
    /// False when the fill paint (pattern/gradient/partial alpha) cannot be bounded as a solid shape.
    pub fill_measurable: bool,
    /// True when painted inside a soft `<mask>` (alpha not measurable from SVG geometry alone).
    pub masked: bool,
    /// True when the fill/image is fully opaque (alpha >= 1); needed for visible-ink paint order.
    pub fill_opaque: bool,
    /// Filled shape geometry in page coordinates (flattened contours), used for exact occlusion tests.
    pub fill_contours: Vec<Vec<PdfPoint>>,
    /// Fill rule for `fill_contours` (holes are excluded from painted ink).
    pub fill_rule: PdfFillRule,
    /// Active clipPath indices for this painted element.
    pub clip_idxs: Vec<usize>,
}

/// A visible horizontal or vertical stroked line segment (stroke width and clip applied).
#[derive(Debug, Clone, PartialEq)]
pub struct PdfStrokeBox {
    pub page: usize,
    pub order: usize,
    /// "horizontal" or "vertical" in page coordinates.
    pub orientation: String,
    pub x_min: f64,
    pub y_min: f64,
    pub x_max: f64,
    pub y_max: f64,
    /// Effective visible stroke thickness in page points.
    pub thickness: f64,
    /// Visible stroke ink quads (already clipped to active clip regions and page bounds).
    pub quads: Vec<Vec<PdfPoint>>,
    /// Visible stroke centerline segment.
    pub centerline: [PdfPoint; 2],
    pub masked: bool,
}

/// Geometry whose stroke coverage cannot be reconstructed (slanted/curved or
/// non-solid paint). Kept on the page so audit can fail closed only when it
/// actually intersects text bounds.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct PdfUnmeasuredStroke {
    pub(super) x_min: f64,
    pub(super) y_min: f64,
    pub(super) x_max: f64,
    pub(super) y_max: f64,
    pub(super) reason: String,
}

impl PdfGraphicBox {
    pub fn width(&self) -> f64 {
        (self.x_max - self.x_min).max(0.0)
    }
    pub fn height(&self) -> f64 {
        (self.y_max - self.y_min).max(0.0)
    }
    pub fn area(&self) -> f64 {
        self.width() * self.height()
    }
}

/// Per-page graphic geometry extracted from `mutool draw -F svg`.
#[derive(Debug, Clone, PartialEq)]
pub struct PdfPageGraphics {
    pub page: usize,
    pub width_pt: f64,
    pub height_pt: f64,
    pub graphics: Vec<PdfGraphicBox>,
    pub glyphs: Vec<PdfGlyphBox>,
    pub text_runs: Vec<PdfTextRun>,
    pub strokes: Vec<PdfStrokeBox>,
    unmeasured_strokes: Vec<PdfUnmeasuredStroke>,
    /// If this SVG page could not be parsed, the page is retained with this reason
    /// so sibling pages are never lost.
    pub unverified_reason: Option<String>,
    clip_defs: Vec<ClipDef>,
}

/// Audit target geometry mode (exact TeX/venue physical dimensions; zero magic knobs).
#[derive(Debug, Clone, Copy)]
pub enum PdfVisualMode {
    /// Standalone cropped vector figure PDF that will be inserted via `adjustbox{max width=\linewidth}`.
    StandaloneFigure { target_width_cm: f64 },
    /// Full compiled manuscript PDF with known venue page margins and column layout.
    ManuscriptPage {
        two_column: bool,
        margin_left_pt: f64,
        margin_right_pt: f64,
        is_acl_review: bool,
    },
}

fn xml_unescape(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

/// Parse Poppler's `pdftotext -bbox-layout` XHTML/XML output into per-page word boxes.
pub fn parse_pdftotext_bbox_xml(xml: &str) -> Vec<PdfPageBoxes> {
    static PAGE_RE: OnceLock<Regex> = OnceLock::new();
    static WORD_RE: OnceLock<Regex> = OnceLock::new();
    let page_re = PAGE_RE.get_or_init(|| {
        Regex::new(r#"<page\s+width="([0-9.]+)"\s+height="([0-9.]+)">"#).expect("static regex")
    });
    let word_re = WORD_RE.get_or_init(|| {
        Regex::new(r#"<word\s+xMin="([0-9.eE+-]+)"\s+yMin="([0-9.eE+-]+)"\s+xMax="([0-9.eE+-]+)"\s+yMax="([0-9.eE+-]+)">([^<]*)</word>"#).expect("static regex")
    });

    let mut pages = Vec::new();
    let mut current: Option<PdfPageBoxes> = None;
    let mut line_id = 0usize;

    for raw_line in xml.lines() {
        let line = raw_line.trim();
        if let Some(cap) = page_re.captures(line) {
            if let Some(prev) = current.take() {
                pages.push(prev);
            }
            let width_pt = cap[1].parse::<f64>().unwrap_or(0.0);
            let height_pt = cap[2].parse::<f64>().unwrap_or(0.0);
            current = Some(PdfPageBoxes {
                page: pages.len() + 1,
                width_pt,
                height_pt,
                words: Vec::new(),
            });
        }
        if line.contains("<line ") || line.contains("<line>") {
            line_id += 1;
        }
        // Compact XML can place a word on the same line as either page tag.
        if let Some(page) = current.as_mut() {
            for cap in word_re.captures_iter(line) {
                let text = xml_unescape(cap[5].trim());
                if text.is_empty() {
                    continue;
                }
                let x_min = cap[1].parse::<f64>().unwrap_or(0.0);
                let y_min = cap[2].parse::<f64>().unwrap_or(0.0);
                let x_max = cap[3].parse::<f64>().unwrap_or(0.0);
                let y_max = cap[4].parse::<f64>().unwrap_or(0.0);
                page.words.push(PdfWordBox {
                    text,
                    x_min,
                    y_min,
                    x_max,
                    y_max,
                    line_id,
                });
            }
        }
        if line.contains("</page>") {
            if let Some(prev) = current.take() {
                pages.push(prev);
            }
        }
    }
    if let Some(prev) = current.take() {
        pages.push(prev);
    }
    pages
}

pub(super) fn parse_svg_number_str(s: &str) -> Option<f64> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    let normalized = if let Some(rest) = s.strip_prefix("-.") {
        format!("-0.{rest}")
    } else if let Some(rest) = s.strip_prefix("+.") {
        format!("+0.{rest}")
    } else if let Some(rest) = s.strip_prefix('.') {
        format!("0.{rest}")
    } else {
        s.to_string()
    };
    normalized.parse::<f64>().ok()
}

pub(super) fn parse_svg_len_pt(raw: &str) -> Option<f64> {
    let t = raw.trim();
    let t = t.strip_suffix("pt").unwrap_or(t);
    let t = t.strip_suffix("px").unwrap_or(t);
    t.trim().parse::<f64>().ok()
}

pub(super) fn apply_matrix(m: [f64; 6], x: f64, y: f64) -> (f64, f64) {
    let (a, b, c, d, e, f) = (m[0], m[1], m[2], m[3], m[4], m[5]);
    (a * x + c * y + e, b * x + d * y + f)
}

#[derive(Debug, Clone, Copy)]
pub(super) struct SvgPoint {
    pub(super) x: f64,
    pub(super) y: f64,
}

/// Build a fail-closed visual-geometry audit report for unavailable/failed SVG graphic extraction.
pub fn unverified_graphic_geometry_audit(reason: &str) -> Value {
    let blocker = format!("[pdf_graphic_geometry_unverified] {reason}");
    json!({
        "passed": false,
        "unverified": true,
        "error": reason,
        "graphic_pages_checked": 0,
        "total_graphic_overlaps": 0,
        "graphic_text_overlaps": [],
        "graphic_graphic_overlaps": [],
        "text_text_overlaps": [],
        "clipped_texts": [],
        "blocking_errors": [blocker],
    })
}

/// Fail-closed visual-geometry audit report for unavailable/unparseable `pdftotext` boxes.
pub fn unverified_visual_geometry_audit(reason: &str) -> Value {
    let blocker = format!("[pdf_visual_geometry_unverified] {reason}");
    json!({
        "passed": false,
        "unverified": true,
        "error": reason,
        "total_text_overlaps": 0,
        "text_overlaps": [],
        "margin_overflows": [],
        "tiny_font_words": [],
        "blocking_errors": [blocker],
    })
}

pub(super) fn rect_intersection_area(
    ax0: f64,
    ay0: f64,
    ax1: f64,
    ay1: f64,
    bx0: f64,
    by0: f64,
    bx1: f64,
    by1: f64,
) -> f64 {
    let ix = (ax1.min(bx1) - ax0.max(bx0)).max(0.0);
    let iy = (ay1.min(by1) - ay0.max(by0)).max(0.0);
    ix * iy
}

fn looks_like_math_script(small: &PdfWordBox, big: &PdfWordBox) -> bool {
    let small_chars = small.text.chars().count();
    if small_chars > 3 {
        return false;
    }
    let h_ratio = small.height() / big.height().max(1e-6);
    if h_ratio > 0.78 {
        return false;
    }
    // Superscript sits near the top edge of `big`; subscript sits near the bottom edge.
    let small_cy = 0.5 * (small.y_min + small.y_max);
    let big_span = big.height().max(1e-6);
    let rel_y = (small_cy - big.y_min) / big_span;
    rel_y < 0.35 || rel_y > 0.65
}

/// Deterministic quantitative visual geometry audit over Poppler `pdftotext -bbox-layout` XML.
/// Detects exact colliding word bounding boxes, sub-`\tiny` rendered typography (`< 4.5pt`
/// effective height after `adjustbox` scaling), margin intrusions, severe figure downscaling,
/// and sparse/unbalanced pages.
pub fn audit_pdf_visual_geometry(xml: &str, mode: PdfVisualMode) -> Value {
    const PT_PER_CM: f64 = 28.3465;
    // TeX 10pt/11pt `\tiny` is 5pt/6pt; anything below 4.5pt is strictly sub-`\tiny` and illegible.
    const MIN_LEGIBLE_FONT_PT: f64 = 4.5;

    let pages = parse_pdftotext_bbox_xml(xml);
    let mut text_overlaps: Vec<Value> = Vec::new();
    let mut total_text_overlaps = 0usize;
    let mut tiny_font_words: Vec<Value> = Vec::new();
    let mut margin_overflows: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut page_metrics: Vec<Value> = Vec::new();

    let total_pages = pages.len();
    for pg in &pages {
        let effective_scale = match mode {
            PdfVisualMode::StandaloneFigure { target_width_cm } => {
                let w_cm = pg.width_pt / PT_PER_CM;
                if w_cm > 0.1 {
                    (target_width_cm / w_cm).min(1.0)
                } else {
                    1.0
                }
            }
            PdfVisualMode::ManuscriptPage { .. } => 1.0,
        };

        if let PdfVisualMode::StandaloneFigure { target_width_cm } = mode {
            let w_cm = pg.width_pt / PT_PER_CM;
            let h_cm = pg.height_pt / PT_PER_CM;
            if effective_scale < 0.65 {
                warnings.push(format!(
                    "figure natural width {w_cm:.2}cm exceeds target {target_width_cm:.2}cm (adjustbox shrink factor {effective_scale:.2}x risks mismatched tiny typography)"
                ));
            }
            if h_cm > 0.1 && w_cm / h_cm > 5.0 {
                warnings.push(format!(
                    "figure aspect ratio {w_cm:.2}cm x {h_cm:.2}cm is unusually flat ({:.1}:1)",
                    w_cm / h_cm
                ));
            }
        }

        // 1. Pairwise word bounding-box overlap detection.
        let n = pg.words.len();
        let mut page_overlaps = 0usize;
        for i in 0..n {
            let a = &pg.words[i];
            if a.width() < 0.5 || a.height() < 0.5 {
                continue;
            }
            for b in pg.words.iter().skip(i + 1) {
                if b.width() < 0.5 || b.height() < 0.5 {
                    continue;
                }
                let ix = (a.x_max.min(b.x_max) - a.x_min.max(b.x_min)).max(0.0);
                if ix <= 1.2 {
                    continue;
                }
                let iy = (a.y_max.min(b.y_max) - a.y_min.max(b.y_min)).max(0.0);
                if iy <= 1.2 {
                    continue;
                }
                // Filter genuine inline math sub/superscripts, adjacent kerning on the same line,
                // and OpenType ascender/descender em-box leading between adjacent lines
                // (e.g. Inter/DejaVu hhea em-box height exceeds ink height by ~1.5x, causing
                // non-touching consecutive lines at normal line-height to touch by < 35%).
                let min_w = a.width().min(b.width());
                let min_h = a.height().min(b.height());
                if a.line_id == b.line_id {
                    if ix < 0.40 * min_w || iy < 0.40 * min_h {
                        continue;
                    }
                } else if iy < 0.35 * min_h {
                    continue;
                }
                if looks_like_math_script(a, b) || looks_like_math_script(b, a) {
                    continue;
                }
                let area_min = (a.width() * a.height())
                    .min(b.width() * b.height())
                    .max(1e-6);
                let ratio = (ix * iy) / area_min;
                if ratio >= 0.12 {
                    page_overlaps += 1;
                    total_text_overlaps += 1;
                    if text_overlaps.len() < 24 {
                        text_overlaps.push(json!({
                            "page": pg.page,
                            "word_a": a.text,
                            "word_b": b.text,
                            "overlap_ratio": (ratio * 100.0).round() / 100.0,
                        }));
                    }
                }
            }
        }

        // 2. Rendered font-size floor + margin intrusion + vertical fill / column balance.
        let mut min_y = f64::INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        let mut left_words = 0usize;
        let mut right_words = 0usize;

        for w in &pg.words {
            min_y = min_y.min(w.y_min);
            max_y = max_y.max(w.y_max);
            let eff_h = w.height() * effective_scale;
            if w.text.chars().count() >= 3
                && w.text.chars().any(|c| c.is_ascii_alphabetic())
                && eff_h > 0.2
                && eff_h < MIN_LEGIBLE_FONT_PT
                && tiny_font_words.len() < 16
            {
                tiny_font_words.push(json!({
                    "page": pg.page,
                    "word": w.text,
                    "effective_height_pt": (eff_h * 100.0).round() / 100.0,
                }));
            }

            if let PdfVisualMode::ManuscriptPage {
                two_column,
                margin_left_pt,
                margin_right_pt,
                is_acl_review,
            } = mode
            {
                let in_header_footer = pg.height_pt > 100.0
                    && (w.y_max < pg.height_pt * 0.06 || w.y_min > pg.height_pt * 0.94);
                if !in_header_footer {
                    if two_column {
                        let mid = pg.width_pt * 0.5;
                        let cx = 0.5 * (w.x_min + w.x_max);
                        if cx < mid {
                            left_words += 1;
                        } else {
                            right_words += 1;
                        }
                    }
                    // ACL's two-column review class numbers the outer edge
                    // of each column. Numbers crossing the text boundary
                    // still count as overflow.
                    let is_review_lineno = is_acl_review
                        && (w.x_max <= margin_left_pt + 2.0
                            || (two_column && w.x_min >= pg.width_pt - margin_right_pt - 2.0))
                        && w.text.chars().all(|c| c.is_ascii_digit());
                    if !is_review_lineno {
                        if w.x_max > pg.width_pt - margin_right_pt + 4.0 {
                            if margin_overflows.len() < 16 {
                                margin_overflows.push(json!({
                                    "page": pg.page,
                                    "side": "right",
                                    "word": w.text,
                                    "overflow_pt": ((w.x_max - (pg.width_pt - margin_right_pt)) * 10.0).round() / 10.0,
                                }));
                            }
                        } else if w.x_min < margin_left_pt - 4.0 && margin_overflows.len() < 16 {
                            margin_overflows.push(json!({
                                "page": pg.page,
                                "side": "left",
                                "word": w.text,
                                "overflow_pt": ((margin_left_pt - w.x_min) * 10.0).round() / 10.0,
                            }));
                        }
                    }
                }
            }
        }

        let vertical_fill = if pg.height_pt > 1.0 && min_y.is_finite() && max_y >= min_y {
            ((max_y - min_y) / pg.height_pt).clamp(0.0, 1.0)
        } else {
            0.0
        };
        if let PdfVisualMode::ManuscriptPage { two_column, .. } = mode {
            if pg.page < total_pages && pg.words.len() < 20 && vertical_fill < 0.35 {
                warnings.push(format!(
                    "page {} appears sparsely populated ({} words, {:.0}% height) — check for orphan float pages",
                    pg.page,
                    pg.words.len(),
                    vertical_fill * 100.0
                ));
            }
            page_metrics.push(json!({
                "page": pg.page,
                "width_pt": (pg.width_pt * 10.0).round() / 10.0,
                "height_pt": (pg.height_pt * 10.0).round() / 10.0,
                "word_count": pg.words.len(),
                "vertical_fill": (vertical_fill * 1000.0).round() / 1000.0,
                "overlaps": page_overlaps,
                "two_column": two_column,
                "left_col_words": left_words,
                "right_col_words": right_words,
            }));
        } else {
            page_metrics.push(json!({
                "page": pg.page,
                "width_cm": ((pg.width_pt / PT_PER_CM) * 100.0).round() / 100.0,
                "height_cm": ((pg.height_pt / PT_PER_CM) * 100.0).round() / 100.0,
                "effective_scale": (effective_scale * 1000.0).round() / 1000.0,
                "word_count": pg.words.len(),
                "overlaps": page_overlaps,
            }));
        }
    }

    let mut layout_findings: Vec<Value> = Vec::new();
    let mut layout_error_count = 0usize;
    if matches!(mode, PdfVisualMode::ManuscriptPage { .. }) {
        let mut lonely_pages: std::collections::HashSet<i64> = std::collections::HashSet::new();
        for finding in crate::tex_diagnostics::audit_pdf_layout_from_bbox_xml(xml) {
            let code = finding.get("code").and_then(Value::as_str).unwrap_or("");
            let sev = finding
                .get("severity")
                .and_then(Value::as_str)
                .unwrap_or("warning");
            if sev == "error" {
                layout_error_count += 1;
            }
            if code == "lonely_float_page" {
                if let Some(pg) = finding.get("line").and_then(Value::as_i64) {
                    lonely_pages.insert(pg);
                }
            }
            if let Some(msg) = finding.get("message").and_then(Value::as_str) {
                warnings.push(format!("[{code}] {msg}"));
            }
            layout_findings.push(finding);
        }
        if !lonely_pages.is_empty() {
            warnings.retain(|w| {
                !w.contains("appears sparsely populated")
                    || !lonely_pages
                        .iter()
                        .any(|pg| w.starts_with(&format!("page {pg} ")))
            });
        }
    }

    let mut blocking_errors: Vec<String> = Vec::with_capacity(
        text_overlaps.len() + margin_overflows.len() + tiny_font_words.len() + layout_error_count,
    );
    for ov in &text_overlaps {
        let page = ov.get("page").and_then(Value::as_u64).unwrap_or(0);
        let word_a = ov.get("word_a").and_then(Value::as_str).unwrap_or("");
        let word_b = ov.get("word_b").and_then(Value::as_str).unwrap_or("");
        let ratio = ov
            .get("overlap_ratio")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        blocking_errors.push(format!(
            "[text_overlap] page {page}: overlapping words {word_a:?} and {word_b:?} (overlap_ratio={ratio:.2})"
        ));
    }
    for mo in &margin_overflows {
        let page = mo.get("page").and_then(Value::as_u64).unwrap_or(0);
        let side = mo.get("side").and_then(Value::as_str).unwrap_or("margin");
        let word = mo.get("word").and_then(Value::as_str).unwrap_or("");
        let overflow_pt = mo.get("overflow_pt").and_then(Value::as_f64).unwrap_or(0.0);
        blocking_errors.push(format!(
            "[margin_overflow] page {page}: word {word:?} overflows {side} margin by {overflow_pt:.1}pt"
        ));
    }
    for tw in &tiny_font_words {
        let page = tw.get("page").and_then(Value::as_u64).unwrap_or(0);
        let word = tw.get("word").and_then(Value::as_str).unwrap_or("");
        let eff_pt = tw
            .get("effective_height_pt")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        blocking_errors.push(format!(
            "[tiny_font] page {page}: word {word:?} rendered at {eff_pt:.2}pt (below {MIN_LEGIBLE_FONT_PT:.1}pt floor)"
        ));
    }
    for finding in &layout_findings {
        if finding.get("severity").and_then(Value::as_str) == Some("error") {
            let code = finding
                .get("code")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("layout");
            let msg = finding.get("message").and_then(Value::as_str).unwrap_or("");
            if msg.is_empty() {
                blocking_errors.push(format!("[{code}] blocking layout error"));
            } else {
                blocking_errors.push(format!("[{code}] {msg}"));
            }
        }
    }

    let passed = blocking_errors.is_empty();

    json!({
        "passed": passed,
        "pages_checked": total_pages,
        "total_text_overlaps": total_text_overlaps,
        "text_overlaps": text_overlaps,
        "tiny_font_words": tiny_font_words,
        "margin_overflows": margin_overflows,
        "layout_findings": layout_findings,
        "blocking_errors": blocking_errors,
        "warnings": warnings,
        "pages": page_metrics,
    })
}
