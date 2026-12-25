//! Paint-order-aware ink occlusion and overlap auditing over parsed SVG pages.

use serde_json::{json, Value};

use super::geom2d::{
    clipped_shape_intersection_area, contours_bbox, contours_edges_cross,
    is_axis_aligned_rect_contour, point_in_any_contour, rect_contours, triangulate_contours,
    SignedTri,
};
use super::{
    parse_pdftotext_bbox_xml, rect_intersection_area, PdfClipState, PdfFillRule, PdfGlyphBox,
    PdfGraphicBox, PdfPageBoxes, PdfPageGraphics, PdfPoint, PdfStrokeBox,
};

fn subtract_axis_rect(
    sx0: f64,
    sy0: f64,
    sx1: f64,
    sy1: f64,
    cx0: f64,
    cy0: f64,
    cx1: f64,
    cy1: f64,
) -> Vec<(f64, f64, f64, f64)> {
    let ix0 = sx0.max(cx0);
    let iy0 = sy0.max(cy0);
    let ix1 = sx1.min(cx1);
    let iy1 = sy1.min(cy1);
    if ix1 <= ix0 || iy1 <= iy0 {
        return vec![(sx0, sy0, sx1, sy1)];
    }
    let mut out = Vec::new();
    if ix0 > sx0 {
        out.push((sx0, sy0, ix0, sy1));
    }
    if ix1 < sx1 {
        out.push((ix1, sy0, sx1, sy1));
    }
    if iy0 > sy0 {
        out.push((ix0, sy0, ix1, iy0));
    }
    if iy1 < sy1 {
        out.push((ix0, iy1, ix1, sy1));
    }
    out
}

fn stroke_visible_quads(stroke: &PdfStrokeBox, graphics: &[PdfGraphicBox]) -> Vec<Vec<PdfPoint>> {
    let mut quads = stroke.quads.clone();
    for g in graphics {
        if quads.is_empty() {
            break;
        }
        if g.order <= stroke.order
            || !g.fill_painted
            || !g.fill_measurable
            || g.masked
            || !g.fill_opaque
        {
            continue;
        }
        if !(g.x_min < stroke.x_max
            && stroke.x_min < g.x_max
            && g.y_min < stroke.y_max
            && stroke.y_min < g.y_max)
        {
            continue;
        }
        let occluder_rect = if g.fill_contours.len() == 1 {
            is_axis_aligned_rect_contour(&g.fill_contours[0])
        } else {
            None
        };
        let mut next = Vec::new();
        for quad in quads {
            if let Some((sx0, sy0, sx1, sy1)) = is_axis_aligned_rect_contour(&quad) {
                if let Some((cx0, cy0, cx1, cy1)) = occluder_rect {
                    for (a, b, c, d) in subtract_axis_rect(sx0, sy0, sx1, sy1, cx0, cy0, cx1, cy1) {
                        if c > a && d > b {
                            next.push(
                                rect_contours(a, b, c, d)
                                    .into_iter()
                                    .next()
                                    .unwrap_or_default(),
                            );
                        }
                    }
                    continue;
                }
            }
            let quad_contours = vec![quad.clone()];
            let inside = quad
                .iter()
                .all(|pt| point_in_any_contour(&g.fill_contours, g.fill_rule, *pt))
                && !contours_edges_cross(&quad_contours, &g.fill_contours);
            if !inside {
                next.push(quad);
            }
        }
        quads = next;
    }
    quads
}

/// Deterministic visible-ink, paint-order and clip aware audit over `mutool draw -F svg`
/// geometry (`<use data-text>` glyph outlines, filled shapes, axis-aligned stroked lines).
///
/// Detects with zero area threshold (any positive ink intersection counts):
/// - `graphic_text_overlaps`: fill/stroke painted after text covering glyph ink; text painted
///   after a non-containing fill; horizontal/vertical strokes crossing any label ink
/// - `text_text_overlaps`: distinct text runs whose glyph ink outlines intersect
/// - `graphic_graphic_overlaps`: later raster image over non-contained earlier art
/// - `graphic_text_clipped`: glyph ink cut by a clip-path or the page boundary
/// - `pdf_graphic_geometry_unverified`: unparseable page or geometry that cannot be measured
pub fn audit_pdf_graphic_overlaps(xml: &str, svg_pages: &[PdfPageGraphics]) -> Value {
    let pages = parse_pdftotext_bbox_xml(xml);
    let mut graphics_by_page: std::collections::HashMap<usize, &PdfPageGraphics> =
        std::collections::HashMap::new();
    for p in svg_pages {
        graphics_by_page.insert(p.page, p);
    }

    let mut graphic_text_overlaps: Vec<Value> = Vec::new();
    let mut graphic_graphic_overlaps: Vec<Value> = Vec::new();
    let mut text_text_overlaps: Vec<Value> = Vec::new();
    let mut clipped_texts: Vec<Value> = Vec::new();
    let mut blocking_errors: Vec<String> = Vec::new();
    let mut unverified = false;

    // Raster-over-graphic collisions: only a raster painted later can occlude earlier art.
    for gp in svg_pages {
        if gp.unverified_reason.is_some() {
            continue;
        }
        let n = gp.graphics.len();
        for i in 0..n {
            let a = &gp.graphics[i];
            if a.area() <= 0.0 {
                continue;
            }
            for j in (i + 1)..n {
                let b = &gp.graphics[j];
                if b.area() <= 0.0 {
                    continue;
                }
                if a.kind != "image" && b.kind != "image" {
                    continue;
                }
                if b.kind != "image" {
                    continue;
                }
                let inter = rect_intersection_area(
                    a.x_min, a.y_min, a.x_max, a.y_max, b.x_min, b.y_min, b.x_max, b.y_max,
                );
                if inter <= 0.0 {
                    continue;
                }
                if a.kind != "image"
                    && a.x_min <= b.x_min + 1e-9
                    && a.y_min <= b.y_min + 1e-9
                    && a.x_max + 1e-9 >= b.x_max
                    && a.y_max + 1e-9 >= b.y_max
                {
                    continue;
                }
                if a.masked || b.masked {
                    unverified = true;
                    blocking_errors.push(format!(
                        "[pdf_graphic_geometry_unverified] page {}: masked raster participates in a graphic overlap (area={:.2}pt^2); soft-mask alpha is not measurable from SVG geometry",
                        gp.page, inter
                    ));
                    continue;
                }
                let min_area = a.area().min(b.area()).max(1e-9);
                let ratio = inter / min_area;
                let item = json!({
                    "page": gp.page,
                    "graphic_a_kind": a.kind,
                    "graphic_b_kind": b.kind,
                    "overlap_area_pt2": (inter * 100.0).round() / 100.0,
                    "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                });
                blocking_errors.push(format!(
                    "[graphic_graphic_overlaps] page {}: later-painted {} overlaps {} (area={:.2}pt^2 ratio={:.3})",
                    gp.page, b.kind, a.kind, inter, ratio
                ));
                graphic_graphic_overlaps.push(item);
            }
        }
    }

    let xml_by_page: std::collections::HashMap<usize, &PdfPageBoxes> =
        pages.iter().map(|p| (p.page, p)).collect();
    for pg in &pages {
        if graphics_by_page.contains_key(&pg.page) {
            continue;
        }
        if pg.words.iter().any(|w| !w.text.trim().is_empty()) {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: text exists but mutool SVG graphics were not parsed",
                pg.page
            ));
        }
    }

    for gp in svg_pages {
        if let Some(reason) = &gp.unverified_reason {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: mutool SVG page could not be measured: {reason}",
                gp.page
            ));
            continue;
        }
        let pg_opt = xml_by_page.get(&gp.page).copied();
        if pg_opt.is_none()
            && (!gp.glyphs.is_empty() || !gp.graphics.is_empty() || !gp.strokes.is_empty())
        {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: mutool SVG content has no pdftotext bbox page to verify against",
                gp.page
            ));
        }
        let has_text = pg_opt
            .map(|pg| pg.words.iter().any(|w| !w.text.trim().is_empty()))
            .unwrap_or(false);
        if has_text && gp.glyphs.is_empty() {
            unverified = true;
            blocking_errors.push(format!(
                "[pdf_graphic_geometry_unverified] page {}: text exists but mutool SVG exposed no glyph geometry; cannot verify paint-order occlusion or clipping",
                gp.page
            ));
            continue;
        }
        for note in &gp.unmeasured_strokes {
            let overlaps_text = gp.glyphs.iter().any(|g| {
                g.clip_state != PdfClipState::FullyClipped
                    && note.x_min < g.x_max
                    && g.x_min < note.x_max
                    && note.y_min < g.y_max
                    && g.y_min < note.y_max
            });
            if overlaps_text {
                unverified = true;
                blocking_errors.push(format!(
                    "[pdf_graphic_geometry_unverified] page {}: {} (overlaps text bounds)",
                    gp.page, note.reason
                ));
            }
        }

        let run_glyph_total = |run_id: usize| -> usize {
            gp.glyphs
                .iter()
                .filter(|g| g.run_id == run_id && g.clip_state != PdfClipState::FullyClipped)
                .count()
                .max(1)
        };

        let mut glyph_tris_cache: Vec<Option<Vec<SignedTri>>> = vec![None; gp.glyphs.len()];
        let mut graphic_tris_cache: Vec<Option<Vec<SignedTri>>> = vec![None; gp.graphics.len()];
        let mut stroke_tris_cache: Vec<Option<Vec<SignedTri>>> = Vec::new();

        // Masked text has unmeasurable alpha: fail closed instead of treating it as visible ink.
        for (gi, glyph) in gp.glyphs.iter().enumerate() {
            if glyph.masked {
                unverified = true;
                blocking_errors.push(format!(
                    "[pdf_graphic_geometry_unverified] page {}: text {:?} is inside a soft mask (alpha not measurable; glyph {})",
                    gp.page, glyph.text, gi
                ));
            }
        }

        // Visible text-text ink collisions, including glyphs inside the same painted run
        // (overprinted/duplicate glyphs can be chained into one run). Zero area threshold.
        // Sweep along x_min so non-overlapping glyphs prune in O(G log G + K) instead of O(G^2).
        let mut text_pair_hits: std::collections::BTreeMap<(usize, usize), (f64, usize)> =
            std::collections::BTreeMap::new();
        let mut visible_glyph_idxs: Vec<usize> = gp
            .glyphs
            .iter()
            .enumerate()
            .filter_map(|(i, g)| {
                (!g.masked && g.clip_state != PdfClipState::FullyClipped).then_some(i)
            })
            .collect();
        visible_glyph_idxs.sort_by(|&a, &b| {
            gp.glyphs[a]
                .x_min
                .total_cmp(&gp.glyphs[b].x_min)
                .then_with(|| a.cmp(&b))
        });
        for pos_a in 0..visible_glyph_idxs.len() {
            let ga_i = visible_glyph_idxs[pos_a];
            let ga = &gp.glyphs[ga_i];
            for &gb_i in &visible_glyph_idxs[(pos_a + 1)..] {
                let gb = &gp.glyphs[gb_i];
                if gb.x_min >= ga.x_max {
                    break;
                }
                if ga.x_min >= gb.x_max || ga.y_min >= gb.y_max || gb.y_min >= ga.y_max {
                    continue;
                }
                let (lo, hi) = if ga_i < gb_i {
                    (ga_i, gb_i)
                } else {
                    (gb_i, ga_i)
                };
                let (left, right) = glyph_tris_cache.split_at_mut(hi);
                let g_lo = &gp.glyphs[lo];
                let g_hi = &gp.glyphs[hi];
                let ta = left[lo]
                    .get_or_insert_with(|| triangulate_contours(&g_lo.contours, g_lo.fill_rule));
                let tb = right[0]
                    .get_or_insert_with(|| triangulate_contours(&g_hi.contours, g_hi.fill_rule));
                let inter = clipped_shape_intersection_area(
                    ta,
                    tb,
                    &gp.clip_defs,
                    &g_lo.clip_idxs,
                    &g_hi.clip_idxs,
                );
                if inter > 0.0 {
                    let key = if ga.run_id <= gb.run_id {
                        (ga.run_id, gb.run_id)
                    } else {
                        (gb.run_id, ga.run_id)
                    };
                    let entry = text_pair_hits.entry(key).or_insert((0.0, 0));
                    entry.0 += inter;
                    entry.1 += 1;
                }
            }
        }
        for ((ra, rb), (area, hit_glyph_pairs)) in text_pair_hits {
            let (Some(a), Some(b)) = (
                gp.text_runs.iter().find(|r| r.run_id == ra),
                gp.text_runs.iter().find(|r| r.run_id == rb),
            ) else {
                continue;
            };
            let box_area = ((a.x_max - a.x_min) * (a.y_max - a.y_min))
                .min((b.x_max - b.x_min) * (b.y_max - b.y_min))
                .max(1e-9);
            let ratio = area / box_area;
            let item = json!({
                "page": gp.page,
                "text_a": a.text,
                "text_b": b.text,
                "word_a": a.text,
                "word_b": b.text,
                "overlap_area_pt2": (area * 10000.0).round() / 10000.0,
                "overlap_ratio": (ratio * 10000.0).round() / 10000.0,
                "glyph_pairs": hit_glyph_pairs,
            });
            blocking_errors.push(format!(
                "[text_text_overlaps] page {}: text {:?} overlaps text {:?} (ink area={:.4}pt^2, glyph_pairs={})",
                gp.page, a.text, b.text, area, hit_glyph_pairs
            ));
            text_text_overlaps.push(item);
        }

        // Fill-based graphic/text interactions: later fill occludes text; an earlier fill
        // partially overlapping a label is a text-on-graphic collision unless the fill is the
        // label's own backdrop (the run's center lies inside it, e.g. a card/panel/swatch).
        let run_centers: std::collections::HashMap<usize, PdfPoint> = gp
            .text_runs
            .iter()
            .map(|r| {
                (
                    r.run_id,
                    PdfPoint {
                        x: 0.5 * (r.x_min + r.x_max),
                        y: 0.5 * (r.y_min + r.y_max),
                    },
                )
            })
            .collect();
        let mut fill_hits: std::collections::BTreeMap<
            (usize, bool),
            (f64, std::collections::BTreeSet<usize>, String),
        > = std::collections::BTreeMap::new();
        let mut flagged_fill_unverified: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        let mut backdrop_cache: std::collections::HashMap<(usize, usize), bool> =
            std::collections::HashMap::new();
        for (gi, glyph) in gp.glyphs.iter().enumerate() {
            if glyph.clip_state == PdfClipState::FullyClipped || glyph.masked {
                continue;
            }
            for (gj, g) in gp.graphics.iter().enumerate() {
                if !g.fill_painted || g.area() <= 0.0 {
                    continue;
                }
                let after_text = g.order > glyph.order;
                if !after_text && g.order == glyph.order {
                    continue;
                }
                if !(g.x_min < glyph.x_max
                    && glyph.x_min < g.x_max
                    && g.y_min < glyph.y_max
                    && glyph.y_min < g.y_max)
                {
                    continue;
                }
                if g.masked || !g.fill_measurable {
                    if flagged_fill_unverified.insert(gj) {
                        unverified = true;
                        let why = if g.masked {
                            "inside a soft mask (alpha not measurable)"
                        } else {
                            "painted with a pattern/gradient fill (solid alpha not measurable)"
                        };
                        blocking_errors.push(format!(
                            "[pdf_graphic_geometry_unverified] page {}: {} overlaps text bounds and is {}",
                            gp.page, g.kind, why
                        ));
                    }
                    continue;
                }
                if !after_text {
                    let run_id = glyph.run_id;
                    let backdrop = *backdrop_cache.entry((run_id, gj)).or_insert_with(|| {
                        run_centers.get(&run_id).is_some_and(|c| {
                            point_in_any_contour(&g.fill_contours, g.fill_rule, *c)
                        })
                    });
                    if backdrop {
                        continue;
                    }
                }
                let gt = glyph_tris_cache[gi]
                    .get_or_insert_with(|| triangulate_contours(&glyph.contours, glyph.fill_rule));
                let ft = graphic_tris_cache[gj]
                    .get_or_insert_with(|| triangulate_contours(&g.fill_contours, g.fill_rule));
                let inter = clipped_shape_intersection_area(
                    gt,
                    ft,
                    &gp.clip_defs,
                    &glyph.clip_idxs,
                    &g.clip_idxs,
                );
                if inter > 0.0 {
                    let entry = fill_hits
                        .entry((glyph.run_id, after_text))
                        .or_insert_with(|| {
                            (0.0, std::collections::BTreeSet::new(), g.kind.clone())
                        });
                    entry.0 += inter;
                    entry.1.insert(gi);
                }
            }
        }
        for ((run_id, painted_after_text), (area, covered_glyphs, kind)) in fill_hits {
            let word = gp
                .text_runs
                .iter()
                .find(|r| r.run_id == run_id)
                .map(|r| r.text.clone())
                .unwrap_or_else(|| format!("glyph-run-{run_id}"));
            let total_glyphs = run_glyph_total(run_id);
            let ratio = covered_glyphs.len() as f64 / total_glyphs as f64;
            let item = json!({
                "page": gp.page,
                "graphic_kind": kind,
                "word": word,
                "overlap_area_pt2": (area * 100.0).round() / 100.0,
                "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                "painted_after_text": painted_after_text,
            });
            if painted_after_text {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: {} painted after text covers word {:?} (glyphs={}/{}, area={:.3}pt^2 ratio={:.3})",
                    gp.page, kind, word, covered_glyphs.len(), total_glyphs, area, ratio
                ));
            } else {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: text painted after {} overlaps word {:?} (glyphs={}/{}, area={:.3}pt^2 ratio={:.3})",
                    gp.page, kind, word, covered_glyphs.len(), total_glyphs, area, ratio
                ));
            }
            graphic_text_overlaps.push(item);
        }

        // Axis-aligned stroke collisions against visible glyph ink (visible ink, stroke width,
        // clip and paint order all applied; any label text, numeric or not). Later opaque fills
        // (e.g. opaque white label backing boxes) hide the earlier stroke portions.
        let mut visible_strokes: Vec<PdfStrokeBox> = Vec::new();
        for stroke in &gp.strokes {
            for quad in stroke_visible_quads(stroke, &gp.graphics) {
                let Some((x0, y0, x1, y1)) = contours_bbox(std::slice::from_ref(&quad)) else {
                    continue;
                };
                let mut visible = stroke.clone();
                if visible.orientation == "vertical" {
                    let x = 0.5 * (x0 + x1);
                    visible.centerline = [PdfPoint { x, y: y0 }, PdfPoint { x, y: y1 }];
                } else {
                    let y = 0.5 * (y0 + y1);
                    visible.centerline = [PdfPoint { x: x0, y }, PdfPoint { x: x1, y }];
                }
                visible.quads = vec![quad];
                visible.x_min = x0;
                visible.y_min = y0;
                visible.x_max = x1;
                visible.y_max = y1;
                visible_strokes.push(visible);
            }
        }
        stroke_tris_cache.resize(visible_strokes.len(), None);
        let mut stroke_hits: std::collections::BTreeMap<
            (usize, String, bool),
            (f64, std::collections::BTreeSet<usize>),
        > = std::collections::BTreeMap::new();
        let mut flagged_stroke_unverified: std::collections::HashSet<usize> =
            std::collections::HashSet::new();
        for (gi, glyph) in gp.glyphs.iter().enumerate() {
            if glyph.clip_state == PdfClipState::FullyClipped || glyph.masked {
                continue;
            }
            for (si, stroke) in visible_strokes.iter().enumerate() {
                if !(stroke.x_min < glyph.x_max
                    && glyph.x_min < stroke.x_max
                    && stroke.y_min < glyph.y_max
                    && glyph.y_min < stroke.y_max)
                {
                    continue;
                }
                let gt = glyph_tris_cache[gi]
                    .get_or_insert_with(|| triangulate_contours(&glyph.contours, glyph.fill_rule));
                let st = stroke_tris_cache[si].get_or_insert_with(|| {
                    triangulate_contours(&stroke.quads, PdfFillRule::EvenOdd)
                });
                let inter =
                    clipped_shape_intersection_area(gt, st, &gp.clip_defs, &glyph.clip_idxs, &[]);
                if inter > 0.0 {
                    if stroke.masked {
                        if flagged_stroke_unverified.insert(si) {
                            unverified = true;
                            blocking_errors.push(format!(
                                "[pdf_graphic_geometry_unverified] page {}: {} stroke crossing text is inside a soft mask (alpha not measurable)",
                                gp.page, stroke.orientation
                            ));
                        }
                        continue;
                    }
                    let after_text = stroke.order > glyph.order;
                    let entry = stroke_hits
                        .entry((glyph.run_id, stroke.orientation.clone(), after_text))
                        .or_insert_with(|| (0.0, std::collections::BTreeSet::new()));
                    entry.0 += inter;
                    entry.1.insert(gi);
                }
            }
        }
        for ((run_id, orientation, painted_after_text), (area, hit_glyphs)) in stroke_hits {
            let word = gp
                .text_runs
                .iter()
                .find(|r| r.run_id == run_id)
                .map(|r| r.text.clone())
                .unwrap_or_else(|| format!("glyph-run-{run_id}"));
            let total_glyphs = run_glyph_total(run_id);
            let ratio = hit_glyphs.len() as f64 / total_glyphs as f64;
            let graphic_kind = format!("{orientation}_stroke");
            let item = json!({
                "page": gp.page,
                "graphic_kind": graphic_kind,
                "word": word,
                "overlap_area_pt2": (area * 1000.0).round() / 1000.0,
                "overlap_ratio": (ratio * 1000.0).round() / 1000.0,
                "painted_after_text": painted_after_text,
            });
            if painted_after_text {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: {} stroke painted after text crosses word {:?} (glyphs={}/{}, ink area={:.4}pt^2 ratio={:.3})",
                    gp.page, orientation, word, hit_glyphs.len(), total_glyphs, area, ratio
                ));
            } else {
                blocking_errors.push(format!(
                    "[graphic_text_overlaps] page {}: {} stroke crosses word {:?} (glyphs={}/{}, ink area={:.4}pt^2 ratio={:.3})",
                    gp.page, orientation, word, hit_glyphs.len(), total_glyphs, area, ratio
                ));
            }
            graphic_text_overlaps.push(item);
        }

        // Clipping: glyph ink cut by a clip-path or page edge.
        for run in &gp.text_runs {
            let run_glyphs: Vec<&PdfGlyphBox> = gp
                .glyphs
                .iter()
                .filter(|g| g.run_id == run.run_id)
                .collect();
            if run_glyphs.is_empty() {
                continue;
            }
            let partial = run_glyphs
                .iter()
                .filter(|g| g.clip_state == PdfClipState::PartiallyClipped)
                .count();
            let hidden = run_glyphs
                .iter()
                .filter(|g| g.clip_state == PdfClipState::FullyClipped)
                .count();
            let clipped = partial + hidden;
            if clipped == 0 {
                continue;
            }
            let fully = hidden == run_glyphs.len();
            let item = json!({
                "page": gp.page,
                "word": run.text,
                "glyph_count": run_glyphs.len(),
                "clipped_glyphs": clipped,
                "fully_clipped": fully,
            });
            blocking_errors.push(format!(
                "[graphic_text_clipped] page {}: text {:?} is {} ({} of {} glyphs outside clip/page bounds)",
                gp.page,
                run.text,
                if fully { "completely clipped" } else { "clipped" },
                clipped,
                run_glyphs.len()
            ));
            clipped_texts.push(item);
        }
    }

    let passed = blocking_errors.is_empty();
    let total_graphic_overlaps = graphic_text_overlaps.len()
        + graphic_graphic_overlaps.len()
        + text_text_overlaps.len()
        + clipped_texts.len();
    json!({
        "passed": passed,
        "unverified": unverified,
        "graphic_pages_checked": svg_pages.len(),
        "total_graphic_overlaps": total_graphic_overlaps,
        "graphic_text_overlaps": graphic_text_overlaps,
        "graphic_graphic_overlaps": graphic_graphic_overlaps,
        "text_text_overlaps": text_text_overlaps,
        "clipped_texts": clipped_texts,
        "blocking_errors": blocking_errors,
    })
}
