//! 2D computational geometry, path flattening, triangulation, clipping, and
//! axis-aligned stroke extraction for MuPDF SVG page geometry.

use super::svg_parse::svg_attr;
use super::{
    apply_matrix, parse_svg_number_str, PdfClipState, PdfFillRule, PdfPoint, PdfUnmeasuredStroke,
    SvgPoint,
};

// ── Paint-order aware graphic/text geometry (mutool draw -F svg) ──────────────

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ClipShape {
    pub(super) contours: Vec<Vec<PdfPoint>>,
    pub(super) evenodd: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ClipDef {
    pub(super) shapes: Vec<ClipShape>,
    pub(super) bbox: (f64, f64, f64, f64),
    pub(super) axis_rect: bool,
}

impl ClipDef {
    fn contains(&self, p: PdfPoint) -> bool {
        self.shapes.iter().any(|s| shape_contains(s, p))
    }
}

fn cross2(a: PdfPoint, b: PdfPoint, c: PdfPoint) -> f64 {
    (b.x - a.x) * (c.y - a.y) - (b.y - a.y) * (c.x - a.x)
}

fn shape_contains(shape: &ClipShape, p: PdfPoint) -> bool {
    let rule = if shape.evenodd {
        PdfFillRule::EvenOdd
    } else {
        PdfFillRule::NonZero
    };
    point_in_contours_with_rule(&shape.contours, rule, p)
}

fn point_in_contours_with_rule(contours: &[Vec<PdfPoint>], rule: PdfFillRule, p: PdfPoint) -> bool {
    let mut winding = 0i32;
    let mut crossings = 0i32;
    for contour in contours {
        if contour.len() < 3 {
            continue;
        }
        for i in 0..contour.len() {
            let a = contour[i];
            let b = contour[(i + 1) % contour.len()];
            if a.y <= p.y {
                if b.y > p.y && cross2(a, b, p) > 0.0 {
                    winding += 1;
                }
            } else if b.y <= p.y && cross2(a, b, p) < 0.0 {
                winding -= 1;
            }
            if (a.y > p.y) != (b.y > p.y) {
                let x_at = a.x + (p.y - a.y) * (b.x - a.x) / (b.y - a.y);
                if x_at > p.x {
                    crossings += 1;
                }
            }
        }
    }
    if rule == PdfFillRule::EvenOdd {
        crossings % 2 != 0
    } else {
        winding != 0
    }
}

pub(super) fn contours_bbox(contours: &[Vec<PdfPoint>]) -> Option<(f64, f64, f64, f64)> {
    let mut bx: Option<(f64, f64, f64, f64)> = None;
    for contour in contours {
        for p in contour {
            if !p.x.is_finite() || !p.y.is_finite() {
                continue;
            }
            bx = Some(match bx {
                None => (p.x, p.y, p.x, p.y),
                Some((x0, y0, x1, y1)) => (x0.min(p.x), y0.min(p.y), x1.max(p.x), y1.max(p.y)),
            });
        }
    }
    bx
}

pub(super) fn is_axis_aligned_rect_contour(contour: &[PdfPoint]) -> Option<(f64, f64, f64, f64)> {
    let mut pts: Vec<PdfPoint> = contour.to_vec();
    if pts.len() > 1 {
        if let (Some(&first), Some(&last)) = (pts.first(), pts.last()) {
            if (first.x - last.x).abs() < 1e-9 && (first.y - last.y).abs() < 1e-9 {
                pts.pop();
            }
        }
    }
    if pts.len() != 4 {
        return None;
    }
    let (x0, y0, x1, y1) = contours_bbox(&[pts.clone()])?;
    if (x1 - x0) <= 0.0 || (y1 - y0) <= 0.0 {
        return None;
    }
    for p in &pts {
        if !((p.x - x0).abs() < 1e-6 || (p.x - x1).abs() < 1e-6)
            || !((p.y - y0).abs() < 1e-6 || (p.y - y1).abs() < 1e-6)
        {
            return None;
        }
    }
    Some((x0, y0, x1, y1))
}

pub(super) fn point_in_any_contour(
    contours: &[Vec<PdfPoint>],
    rule: PdfFillRule,
    p: PdfPoint,
) -> bool {
    point_in_contours_with_rule(contours, rule, p)
}

pub(super) fn parse_fill_rule_attrs(attrs: &str, ctx: &str) -> Result<Option<PdfFillRule>, String> {
    let Some(raw) = svg_attr(attrs, "fill-rule") else {
        return Ok(None);
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "nonzero" => Ok(Some(PdfFillRule::NonZero)),
        "evenodd" => Ok(Some(PdfFillRule::EvenOdd)),
        _ => Err(format!("{ctx} has unsupported fill-rule {raw:?}")),
    }
}

fn on_segment(a: PdfPoint, b: PdfPoint, p: PdfPoint) -> bool {
    p.x >= a.x.min(b.x) - 1e-7
        && p.x <= a.x.max(b.x) + 1e-7
        && p.y >= a.y.min(b.y) - 1e-7
        && p.y <= a.y.max(b.y) + 1e-7
}

fn segments_intersect(a: PdfPoint, b: PdfPoint, c: PdfPoint, d: PdfPoint) -> bool {
    let o1 = cross2(a, b, c);
    let o2 = cross2(a, b, d);
    let o3 = cross2(c, d, a);
    let o4 = cross2(c, d, b);
    let eps = 1e-7;
    if ((o1 > eps && o2 < -eps) || (o1 < -eps && o2 > eps))
        && ((o3 > eps && o4 < -eps) || (o3 < -eps && o4 > eps))
    {
        return true;
    }
    (o1.abs() <= eps && on_segment(a, b, c))
        || (o2.abs() <= eps && on_segment(a, b, d))
        || (o3.abs() <= eps && on_segment(c, d, a))
        || (o4.abs() <= eps && on_segment(c, d, b))
}

pub(super) fn contours_edges_cross(a: &[Vec<PdfPoint>], b: &[Vec<PdfPoint>]) -> bool {
    for ca in a {
        if ca.len() < 2 {
            continue;
        }
        for i in 0..ca.len() {
            let p0 = ca[i];
            let p1 = ca[(i + 1) % ca.len()];
            for cb in b {
                if cb.len() < 2 {
                    continue;
                }
                for j in 0..cb.len() {
                    let q0 = cb[j];
                    let q1 = cb[(j + 1) % cb.len()];
                    if segments_intersect(p0, p1, q0, q1) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn clip_state_against_def(
    contours: &[Vec<PdfPoint>],
    fill_rule: PdfFillRule,
    clip: &ClipDef,
) -> PdfClipState {
    let Some((gx0, gy0, gx1, gy1)) = contours_bbox(contours) else {
        return PdfClipState::Visible;
    };
    let (cx0, cy0, cx1, cy1) = clip.bbox;
    if gx1 <= cx0 || gx0 >= cx1 || gy1 <= cy0 || gy0 >= cy1 {
        return PdfClipState::FullyClipped;
    }
    if clip.axis_rect {
        if gx0 >= cx0 && gx1 <= cx1 && gy0 >= cy0 && gy1 <= cy1 {
            return PdfClipState::Visible;
        }
        return PdfClipState::PartiallyClipped;
    }
    let mut any_in = false;
    let mut any_out = false;
    for contour in contours {
        for p in contour {
            if clip.contains(*p) {
                any_in = true;
            } else {
                any_out = true;
            }
        }
    }
    let mut clip_contours: Vec<Vec<PdfPoint>> = Vec::new();
    for shape in &clip.shapes {
        clip_contours.extend(shape.contours.iter().cloned());
    }
    if contours_edges_cross(contours, &clip_contours) {
        return PdfClipState::PartiallyClipped;
    }
    let mut boundary_inside_glyph = false;
    for contour in &clip_contours {
        for p in contour {
            if point_in_any_contour(contours, fill_rule, *p) {
                boundary_inside_glyph = true;
                break;
            }
        }
        if boundary_inside_glyph {
            break;
        }
    }
    if boundary_inside_glyph {
        return PdfClipState::PartiallyClipped;
    }
    if any_in && !any_out {
        PdfClipState::Visible
    } else if any_in {
        PdfClipState::PartiallyClipped
    } else {
        PdfClipState::FullyClipped
    }
}

pub(super) fn clip_state_for_glyph(
    contours: &[Vec<PdfPoint>],
    fill_rule: PdfFillRule,
    clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> PdfClipState {
    let mut state = PdfClipState::Visible;
    let page_clip = ClipDef {
        shapes: Vec::new(),
        bbox: (0.0, 0.0, page_w, page_h),
        axis_rect: true,
    };
    for clip in clips.iter().copied().chain(std::iter::once(&page_clip)) {
        match clip_state_against_def(contours, fill_rule, clip) {
            PdfClipState::FullyClipped => return PdfClipState::FullyClipped,
            PdfClipState::PartiallyClipped => state = PdfClipState::PartiallyClipped,
            PdfClipState::Visible => {}
        }
    }
    state
}

fn push_distinct_point(out: &mut Vec<SvgPoint>, p: SvgPoint) {
    if let Some(last) = out.last() {
        if (last.x - p.x).abs() <= 1e-9 && (last.y - p.y).abs() <= 1e-9 {
            return;
        }
    }
    out.push(p);
}

fn sample_cubic(p0: SvgPoint, p1: SvgPoint, p2: SvgPoint, p3: SvgPoint, out: &mut Vec<SvgPoint>) {
    const SEGMENTS: usize = 12;
    for i in 1..=SEGMENTS {
        let t = i as f64 / SEGMENTS as f64;
        let mt = 1.0 - t;
        let x = mt * mt * mt * p0.x
            + 3.0 * mt * mt * t * p1.x
            + 3.0 * mt * t * t * p2.x
            + t * t * t * p3.x;
        let y = mt * mt * mt * p0.y
            + 3.0 * mt * mt * t * p1.y
            + 3.0 * mt * t * t * p2.y
            + t * t * t * p3.y;
        push_distinct_point(out, SvgPoint { x, y });
    }
}

fn sample_quad(p0: SvgPoint, p1: SvgPoint, p2: SvgPoint, out: &mut Vec<SvgPoint>) {
    const SEGMENTS: usize = 12;
    for i in 1..=SEGMENTS {
        let t = i as f64 / SEGMENTS as f64;
        let mt = 1.0 - t;
        let x = mt * mt * p0.x + 2.0 * mt * t * p1.x + t * t * p2.x;
        let y = mt * mt * p0.y + 2.0 * mt * t * p1.y + t * t * p2.y;
        push_distinct_point(out, SvgPoint { x, y });
    }
}

fn read_number_pub(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<f64> {
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || c == ',' {
            chars.next();
        } else {
            break;
        }
    }
    let mut s = String::new();
    let mut seen = false;
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() || c == '.' || ((c == '-' || c == '+') && !seen) {
            s.push(c);
            chars.next();
            seen = true;
        } else if (c == 'e' || c == 'E') && seen {
            let last = s.chars().last().unwrap_or('\0');
            if last == 'e' || last == 'E' || last == '-' || last == '+' {
                break;
            }
            s.push(c);
            chars.next();
        } else if (c == '-' || c == '+') && seen {
            let last = s.chars().last().unwrap_or('\0');
            if last != 'e' && last != 'E' {
                break;
            }
            s.push(c);
            chars.next();
        } else {
            break;
        }
    }
    if s.is_empty() || s == "-" || s == "+" || s == "." {
        None
    } else {
        parse_svg_number_str(&s)
    }
}

pub(super) fn flatten_svg_path(d: &str) -> Option<Vec<Vec<SvgPoint>>> {
    let mut chars = d.chars().peekable();
    let mut cmd = 'M';
    let mut cur = SvgPoint { x: 0.0, y: 0.0 };
    let mut start = cur;
    let mut prev_ctrl: Option<SvgPoint> = None;
    let mut finished: Vec<Vec<SvgPoint>> = Vec::new();
    let mut current: Vec<SvgPoint> = Vec::new();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || c == ',' {
            chars.next();
            continue;
        }
        if c.is_ascii_alphabetic() {
            cmd = c;
            chars.next();
        }
        let finish = |finished: &mut Vec<Vec<SvgPoint>>, current: &mut Vec<SvgPoint>| {
            if current.len() >= 2 {
                finished.push(std::mem::take(current));
            } else {
                current.clear();
            }
        };
        match cmd {
            'M' | 'm' => {
                let x = read_number_pub(&mut chars)?;
                let y = read_number_pub(&mut chars)?;
                finish(&mut finished, &mut current);
                let p = if cmd == 'M' {
                    SvgPoint { x, y }
                } else {
                    SvgPoint {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                };
                cur = p;
                start = p;
                current.push(p);
                prev_ctrl = None;
                cmd = if cmd == 'M' { 'L' } else { 'l' };
            }
            'L' | 'l' => {
                let x = read_number_pub(&mut chars)?;
                let y = read_number_pub(&mut chars)?;
                let p = if cmd == 'L' {
                    SvgPoint { x, y }
                } else {
                    SvgPoint {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                };
                if current.is_empty() {
                    current.push(cur);
                }
                push_distinct_point(&mut current, p);
                cur = p;
                prev_ctrl = None;
            }
            'H' | 'h' => {
                let x = read_number_pub(&mut chars)?;
                let p = SvgPoint {
                    x: if cmd == 'H' { x } else { cur.x + x },
                    y: cur.y,
                };
                if current.is_empty() {
                    current.push(cur);
                }
                push_distinct_point(&mut current, p);
                cur = p;
                prev_ctrl = None;
            }
            'V' | 'v' => {
                let y = read_number_pub(&mut chars)?;
                let p = SvgPoint {
                    x: cur.x,
                    y: if cmd == 'V' { y } else { cur.y + y },
                };
                if current.is_empty() {
                    current.push(cur);
                }
                push_distinct_point(&mut current, p);
                cur = p;
                prev_ctrl = None;
            }
            'C' | 'c' => {
                let (x1, y1) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x2, y2) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (p1, p2, p3) = if cmd == 'C' {
                    (
                        SvgPoint { x: x1, y: y1 },
                        SvgPoint { x: x2, y: y2 },
                        SvgPoint { x, y },
                    )
                } else {
                    (
                        SvgPoint {
                            x: cur.x + x1,
                            y: cur.y + y1,
                        },
                        SvgPoint {
                            x: cur.x + x2,
                            y: cur.y + y2,
                        },
                        SvgPoint {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                };
                if current.is_empty() {
                    current.push(cur);
                }
                sample_cubic(cur, p1, p2, p3, &mut current);
                cur = p3;
                prev_ctrl = Some(p2);
            }
            'S' | 's' => {
                let (x2, y2) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (p2, p3) = if cmd == 'S' {
                    (SvgPoint { x: x2, y: y2 }, SvgPoint { x, y })
                } else {
                    (
                        SvgPoint {
                            x: cur.x + x2,
                            y: cur.y + y2,
                        },
                        SvgPoint {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                };
                let p1 = prev_ctrl
                    .map(|pc| SvgPoint {
                        x: 2.0 * cur.x - pc.x,
                        y: 2.0 * cur.y - pc.y,
                    })
                    .unwrap_or(cur);
                if current.is_empty() {
                    current.push(cur);
                }
                sample_cubic(cur, p1, p2, p3, &mut current);
                cur = p3;
                prev_ctrl = Some(p2);
            }
            'Q' | 'q' => {
                let (x1, y1) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let (p1, p2) = if cmd == 'Q' {
                    (SvgPoint { x: x1, y: y1 }, SvgPoint { x, y })
                } else {
                    (
                        SvgPoint {
                            x: cur.x + x1,
                            y: cur.y + y1,
                        },
                        SvgPoint {
                            x: cur.x + x,
                            y: cur.y + y,
                        },
                    )
                };
                if current.is_empty() {
                    current.push(cur);
                }
                sample_quad(cur, p1, p2, &mut current);
                cur = p2;
                prev_ctrl = Some(p1);
            }
            'T' | 't' => {
                let (x, y) = (read_number_pub(&mut chars)?, read_number_pub(&mut chars)?);
                let p2 = if cmd == 'T' {
                    SvgPoint { x, y }
                } else {
                    SvgPoint {
                        x: cur.x + x,
                        y: cur.y + y,
                    }
                };
                let p1 = prev_ctrl
                    .map(|pc| SvgPoint {
                        x: 2.0 * cur.x - pc.x,
                        y: 2.0 * cur.y - pc.y,
                    })
                    .unwrap_or(cur);
                if current.is_empty() {
                    current.push(cur);
                }
                sample_quad(cur, p1, p2, &mut current);
                cur = p2;
                prev_ctrl = Some(p1);
            }
            'Z' | 'z' => {
                if !current.is_empty() {
                    push_distinct_point(&mut current, start);
                    finish(&mut finished, &mut current);
                }
                cur = start;
                prev_ctrl = None;
            }
            'A' | 'a' => return None,
            _ => return None,
        }
    }
    if current.len() >= 2 {
        finished.push(current);
    }
    Some(finished)
}

pub(super) fn transform_contours(
    contours: &[Vec<SvgPoint>],
    matrix: [f64; 6],
) -> Vec<Vec<PdfPoint>> {
    contours
        .iter()
        .map(|contour| {
            contour
                .iter()
                .map(|p| {
                    let (x, y) = apply_matrix(matrix, p.x, p.y);
                    PdfPoint { x, y }
                })
                .collect()
        })
        .collect()
}

fn signed_polygon_area(poly: &[PdfPoint]) -> f64 {
    if poly.len() < 3 {
        return 0.0;
    }
    let mut sum = 0.0;
    for i in 0..poly.len() {
        let a = poly[i];
        let b = poly[(i + 1) % poly.len()];
        sum += a.x * b.y - b.x * a.y;
    }
    sum / 2.0
}

/// A triangle with a signed winding contribution from its source contour.
///
/// `sign` is `+1` for filled polygons and `-1` for holes; `0` contributions are omitted.
/// Multiplying signs across two shapes reproduces the fill-rule indicator so nested holes
/// never double-count or masquerade as ink.
#[derive(Debug, Clone, Copy)]
pub(super) struct SignedTri {
    pts: [PdfPoint; 3],
    sign: f64,
}

fn clean_contour(contour: &[PdfPoint]) -> Vec<PdfPoint> {
    let mut poly: Vec<PdfPoint> = Vec::new();
    for p in contour {
        if let Some(last) = poly.last() {
            if (last.x - p.x).abs() <= 1e-9 && (last.y - p.y).abs() <= 1e-9 {
                continue;
            }
        }
        poly.push(*p);
    }
    if poly.len() >= 2 {
        if let (Some(&first), Some(&last)) = (poly.first(), poly.last()) {
            if (first.x - last.x).abs() <= 1e-9 && (first.y - last.y).abs() <= 1e-9 {
                poly.pop();
            }
        }
    }
    poly
}

fn triangulate_ccw_polygon(poly: &[PdfPoint]) -> Vec<[PdfPoint; 3]> {
    let mut poly = poly.to_vec();
    if signed_polygon_area(&poly) < 0.0 {
        poly.reverse();
    }
    let mut tris = Vec::new();
    let mut guard = 0usize;
    while poly.len() > 3 && guard < poly.len() * poly.len() + 8 {
        guard += 1;
        let n = poly.len();
        let mut found = false;
        for i in 0..n {
            let a = poly[(i + n - 1) % n];
            let b = poly[i];
            let c = poly[(i + 1) % n];
            if cross2(a, b, c) <= 1e-10 {
                continue;
            }
            let mut contains_other = false;
            for (j, p) in poly.iter().enumerate() {
                if j == (i + n - 1) % n || j == i || j == (i + 1) % n {
                    continue;
                }
                if ((p.x - a.x).abs() < 1e-9 && (p.y - a.y).abs() < 1e-9)
                    || ((p.x - b.x).abs() < 1e-9 && (p.y - b.y).abs() < 1e-9)
                    || ((p.x - c.x).abs() < 1e-9 && (p.y - c.y).abs() < 1e-9)
                {
                    continue;
                }
                if cross2(a, b, *p) >= -1e-9
                    && cross2(b, c, *p) >= -1e-9
                    && cross2(c, a, *p) >= -1e-9
                {
                    contains_other = true;
                    break;
                }
            }
            if contains_other {
                continue;
            }
            tris.push([a, b, c]);
            poly.remove(i);
            found = true;
            break;
        }
        if !found {
            break;
        }
    }
    if poly.len() == 3 {
        tris.push([poly[0], poly[1], poly[2]]);
    } else if poly.len() > 3 {
        for i in 1..poly.len() - 1 {
            tris.push([poly[0], poly[i], poly[i + 1]]);
        }
    }
    tris
}

pub(super) fn triangulate_contours(
    contours: &[Vec<PdfPoint>],
    fill_rule: PdfFillRule,
) -> Vec<SignedTri> {
    let cleaned: Vec<Vec<PdfPoint>> = contours
        .iter()
        .map(|c| clean_contour(c))
        .filter(|c| c.len() >= 3 && signed_polygon_area(c).abs() > 1e-12)
        .collect();
    let n = cleaned.len();
    let mut tris = Vec::new();
    for i in 0..n {
        let mut sign = match fill_rule {
            PdfFillRule::EvenOdd => 1.0,
            PdfFillRule::NonZero => 0.0,
        };
        if fill_rule == PdfFillRule::EvenOdd {
            let mut depth = 0usize;
            for j in 0..n {
                if i == j {
                    continue;
                }
                if point_in_contours_with_rule(
                    std::slice::from_ref(&cleaned[j]),
                    PdfFillRule::NonZero,
                    cleaned[i][0],
                ) {
                    depth += 1;
                }
            }
            if depth % 2 == 1 {
                sign = -1.0;
            }
        } else {
            let mut ancestor_winding = 0i32;
            for j in 0..n {
                if i == j {
                    continue;
                }
                if point_in_contours_with_rule(
                    std::slice::from_ref(&cleaned[j]),
                    PdfFillRule::NonZero,
                    cleaned[i][0],
                ) {
                    ancestor_winding += if signed_polygon_area(&cleaned[j]) >= 0.0 {
                        1
                    } else {
                        -1
                    };
                }
            }
            let own_sign = if signed_polygon_area(&cleaned[i]) >= 0.0 {
                1
            } else {
                -1
            };
            let before = ancestor_winding != 0;
            let after = ancestor_winding + own_sign != 0;
            sign = (after as i32 - before as i32) as f64;
        }
        if sign == 0.0 {
            continue;
        }
        for pts in triangulate_ccw_polygon(&cleaned[i]) {
            tris.push(SignedTri { pts, sign });
        }
    }
    tris
}

fn clip_polygon_halfplane(poly: &[PdfPoint], a: PdfPoint, b: PdfPoint) -> Vec<PdfPoint> {
    let mut out = Vec::new();
    if poly.is_empty() {
        return out;
    }
    for i in 0..poly.len() {
        let p = poly[i];
        let q = poly[(i + 1) % poly.len()];
        let sp = cross2(a, b, p);
        let sq = cross2(a, b, q);
        if sp >= 0.0 {
            out.push(p);
        }
        if (sp > 0.0 && sq < 0.0) || (sp < 0.0 && sq > 0.0) {
            let t = sp / (sp - sq);
            out.push(PdfPoint {
                x: p.x + (q.x - p.x) * t,
                y: p.y + (q.y - p.y) * t,
            });
        }
    }
    out
}

fn triangle_intersection_polygon(subject: [PdfPoint; 3], clip_tri: [PdfPoint; 3]) -> Vec<PdfPoint> {
    let mut tri = clip_tri;
    if signed_polygon_area(&tri) < 0.0 {
        tri.swap(1, 2);
    }
    let mut poly = subject.to_vec();
    for i in 0..3 {
        poly = clip_polygon_halfplane(&poly, tri[i], tri[(i + 1) % 3]);
        if poly.len() < 3 {
            return Vec::new();
        }
    }
    poly
}

fn clip_polygon_rect(poly: &[PdfPoint], x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<PdfPoint> {
    if poly.is_empty() || x1 <= x0 || y1 <= y0 {
        return Vec::new();
    }
    let ix = |a: PdfPoint, b: PdfPoint, x: f64| -> PdfPoint {
        let t = if (b.x - a.x).abs() < 1e-12 {
            0.0
        } else {
            (x - a.x) / (b.x - a.x)
        };
        PdfPoint {
            x,
            y: a.y + t * (b.y - a.y),
        }
    };
    let iy = |a: PdfPoint, b: PdfPoint, y: f64| -> PdfPoint {
        let t = if (b.y - a.y).abs() < 1e-12 {
            0.0
        } else {
            (y - a.y) / (b.y - a.y)
        };
        PdfPoint {
            x: a.x + t * (b.x - a.x),
            y,
        }
    };
    let clip_half = |input: &[PdfPoint],
                     inside: &dyn Fn(PdfPoint) -> bool,
                     inter: &dyn Fn(PdfPoint, PdfPoint) -> PdfPoint|
     -> Vec<PdfPoint> {
        let mut out = Vec::new();
        if input.is_empty() {
            return out;
        }
        for i in 0..input.len() {
            let a = input[i];
            let b = input[(i + 1) % input.len()];
            let (ia, ib) = (inside(a), inside(b));
            if ia {
                out.push(a);
            }
            if ia != ib {
                out.push(inter(a, b));
            }
        }
        out
    };
    let mut out = poly.to_vec();
    out = clip_half(&out, &|p| p.x >= x0, &|a, b| ix(a, b, x0));
    out = clip_half(&out, &|p| p.x <= x1, &|a, b| ix(a, b, x1));
    out = clip_half(&out, &|p| p.y >= y0, &|a, b| iy(a, b, y0));
    out = clip_half(&out, &|p| p.y <= y1, &|a, b| iy(a, b, y1));
    out
}

fn clip_poly_to_clips(mut poly: Vec<PdfPoint>, clips: &[&ClipDef]) -> Vec<PdfPoint> {
    for clip in clips {
        if clip.axis_rect {
            let (x0, y0, x1, y1) = clip.bbox;
            poly = clip_polygon_rect(&poly, x0, y0, x1, y1);
            if poly.len() < 3 {
                return Vec::new();
            }
        }
    }
    poly
}

pub(super) fn clipped_shape_intersection_area(
    a_tris: &[SignedTri],
    b_tris: &[SignedTri],
    clip_defs: &[ClipDef],
    a_clip_idxs: &[usize],
    b_clip_idxs: &[usize],
) -> f64 {
    let active_clips: Vec<&ClipDef> = a_clip_idxs
        .iter()
        .chain(b_clip_idxs.iter())
        .map(|idx| &clip_defs[*idx])
        .collect();
    let mut total = 0.0;
    for ta in a_tris {
        for tb in b_tris {
            let mut poly = triangle_intersection_polygon(ta.pts, tb.pts);
            if poly.len() < 3 {
                continue;
            }
            if !active_clips.is_empty() {
                poly = clip_poly_to_clips(poly, &active_clips);
                if poly.len() < 3 {
                    continue;
                }
                // Non-rectangular clips: require the overlap centroid to be inside every clip.
                let (mut cx, mut cy) = (0.0, 0.0);
                for p in &poly {
                    cx += p.x;
                    cy += p.y;
                }
                let centroid = PdfPoint {
                    x: cx / poly.len() as f64,
                    y: cy / poly.len() as f64,
                };
                if !active_clips.iter().all(|clip| clip.contains(centroid)) {
                    continue;
                }
            }
            let area = signed_polygon_area(&poly).abs();
            if area > 0.0 {
                total += ta.sign * tb.sign * area;
            }
        }
    }
    // Signed hole subtraction can leave floating-point cancellation dust on shapes that
    // do not actually intersect (area ~1e-10 pt^2). Keep zero-area contact clean without
    // introducing a perceptible area threshold (real tiny ink overlaps are >=1e-2 pt^2).
    if total > 1e-6 {
        total
    } else {
        0.0
    }
}

fn line_edge_intersection_t(p0: PdfPoint, p1: PdfPoint, c0: PdfPoint, c1: PdfPoint) -> Option<f64> {
    let dx = p1.x - p0.x;
    let dy = p1.y - p0.y;
    let ex = c1.x - c0.x;
    let ey = c1.y - c0.y;
    let denom = dx * ey - dy * ex;
    if denom.abs() <= 1e-12 {
        return None;
    }
    let wx = c0.x - p0.x;
    let wy = c0.y - p0.y;
    let t = (wx * ey - wy * ex) / denom;
    let u = (wx * dy - wy * dx) / denom;
    if (-1e-9..=1.0 + 1e-9).contains(&u) && (0.0..=1.0).contains(&t) {
        Some(t)
    } else {
        None
    }
}

fn clip_param_intervals(
    p0: PdfPoint,
    p1: PdfPoint,
    lo: f64,
    hi: f64,
    clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> Vec<(f64, f64)> {
    let mut cuts: Vec<f64> = vec![lo, hi];
    let add_t = |cuts: &mut Vec<f64>, t: f64| {
        if t > lo + 1e-10 && t < hi - 1e-10 {
            cuts.push(t);
        }
    };
    for clip in clips {
        for shape in &clip.shapes {
            for contour in &shape.contours {
                if contour.len() < 2 {
                    continue;
                }
                for i in 0..contour.len() {
                    if let Some(t) = line_edge_intersection_t(
                        p0,
                        p1,
                        contour[i],
                        contour[(i + 1) % contour.len()],
                    ) {
                        add_t(&mut cuts, t);
                    }
                }
            }
        }
    }
    let dx = p1.x - p0.x;
    let dy = p1.y - p0.y;
    if dx.abs() > 1e-12 {
        for x in [0.0, page_w] {
            let t = (x - p0.x) / dx;
            add_t(&mut cuts, t);
        }
    }
    if dy.abs() > 1e-12 {
        for y in [0.0, page_h] {
            let t = (y - p0.y) / dy;
            add_t(&mut cuts, t);
        }
    }
    cuts.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    cuts.dedup_by(|a, b| (*a - *b).abs() <= 1e-12);
    let mut out = Vec::new();
    for pair in cuts.windows(2) {
        let (a, b) = (pair[0], pair[1]);
        if b - a <= 1e-12 {
            continue;
        }
        let mid = 0.5 * (a + b);
        let pt = PdfPoint {
            x: p0.x + dx * mid,
            y: p0.y + dy * mid,
        };
        let inside_page = pt.x >= 0.0 && pt.x <= page_w && pt.y >= 0.0 && pt.y <= page_h;
        if inside_page && clips.iter().all(|clip| clip.contains(pt)) {
            out.push((a, b));
        }
    }
    out
}

fn dash_on_intervals(pattern: &[f64], offset: f64, start: f64, end: f64) -> Vec<(f64, f64)> {
    if pattern.is_empty() || pattern.iter().any(|v| *v < 0.0) {
        return Vec::new();
    }
    let pat: Vec<f64> = if pattern.len() % 2 == 1 {
        pattern.iter().chain(pattern.iter()).copied().collect()
    } else {
        pattern.to_vec()
    };
    let period: f64 = pat.iter().sum();
    if period <= 1e-12 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut cursor = -offset % period;
    if cursor > 0.0 {
        cursor -= period;
    }
    let mut guard = 0usize;
    while cursor < end && guard < 1_000_000 {
        guard += 1;
        for (i, &seg) in pat.iter().enumerate() {
            let seg_start = cursor;
            let seg_end = cursor + seg;
            if i % 2 == 0 && seg > 0.0 {
                let a = seg_start.max(start);
                let b = seg_end.min(end);
                if b > a {
                    out.push((a, b));
                }
            }
            cursor = seg_end;
            if cursor >= end {
                break;
            }
        }
        if cursor < end {
            // loop continues with cursor at period boundary
        }
    }
    out
}

pub(super) fn parse_stroke_dasharray(attrs: &str) -> Result<Option<Vec<f64>>, String> {
    let Some(raw) = svg_attr(attrs, "stroke-dasharray") else {
        return Ok(None);
    };
    let t = raw.trim();
    if t.is_empty() || t.eq_ignore_ascii_case("none") {
        return Ok(None);
    }
    let mut out = Vec::new();
    for tok in t.split(|c: char| c == ',' || c.is_whitespace()) {
        if tok.is_empty() {
            continue;
        }
        let v = parse_svg_number_str(tok)
            .ok_or_else(|| format!("invalid SVG stroke-dasharray value {raw:?}"))?;
        if v < 0.0 || !v.is_finite() {
            return Err(format!("invalid SVG stroke-dasharray value {raw:?}"));
        }
        out.push(v);
    }
    if out.is_empty() {
        return Err(format!("empty SVG stroke-dasharray value {raw:?}"));
    }
    Ok(Some(out))
}

pub(super) fn extract_visible_axis_strokes(
    local_contours: &[Vec<SvgPoint>],
    matrix: [f64; 6],
    stroke_width: f64,
    dasharray: Option<&[f64]>,
    dash_offset: f64,
    active_clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> (
    Vec<(String, f64, f64, f64, f64, f64, Vec<PdfPoint>)>,
    Vec<PdfUnmeasuredStroke>,
) {
    let mut out = Vec::new();
    let mut unmeasured: Vec<PdfUnmeasuredStroke> = Vec::new();
    let half = stroke_width.max(0.0) * 0.5;
    for contour in local_contours {
        let mut arc = 0.0f64;
        let mut previous_unmeasured = false;
        for pair in contour.windows(2) {
            let a = pair[0];
            let b = pair[1];
            let lx = b.x - a.x;
            let ly = b.y - a.y;
            let llen = (lx * lx + ly * ly).sqrt();
            if llen <= 1e-12 {
                continue;
            }
            let geom_ranges: Vec<(f64, f64)> = match dasharray {
                Some(pat) => {
                    let arcs = dash_on_intervals(pat, dash_offset, arc, arc + llen);
                    arcs.into_iter()
                        .map(|(s, e)| ((s - arc) / llen, (e - arc) / llen))
                        .filter(|(s, e)| *e > *s)
                        .collect()
                }
                None => vec![(0.0, 1.0)],
            };
            arc += llen;
            if geom_ranges.is_empty() {
                continue;
            }
            let nx = -ly / llen * half;
            let ny = lx / llen * half;
            let (pa_x, pa_y) = apply_matrix(matrix, a.x, a.y);
            let (pb_x, pb_y) = apply_matrix(matrix, b.x, b.y);
            let dx = pb_x - pa_x;
            let dy = pb_y - pa_y;
            let dlen = (dx * dx + dy * dy).sqrt();
            if dlen <= 1e-9 {
                continue;
            }
            // Near-axis strokes can carry tiny coordinate rounding from mutool's matrix.
            // Treat only materially slanted/curved segments as unmeasurable.
            let tol = (0.02 * dlen).max(1e-6);
            let (orientation, vertical) = if dx.abs() <= tol && dy.abs() > tol {
                ("vertical".to_string(), true)
            } else if dy.abs() <= tol && dx.abs() > tol {
                ("horizontal".to_string(), false)
            } else {
                let pad = (stroke_width.max(1.0) * matrix[0].abs().max(matrix[3].abs())).max(0.5);
                let (sx0, sx1) = (pa_x.min(pb_x) - pad, pa_x.max(pb_x) + pad);
                let (sy0, sy1) = (pa_y.min(pb_y) - pad, pa_y.max(pb_y) + pad);
                if previous_unmeasured {
                    if let Some(note) = unmeasured.last_mut() {
                        note.x_min = note.x_min.min(sx0);
                        note.y_min = note.y_min.min(sy0);
                        note.x_max = note.x_max.max(sx1);
                        note.y_max = note.y_max.max(sy1);
                    }
                } else {
                    unmeasured.push(PdfUnmeasuredStroke {
                            x_min: sx0,
                            y_min: sy0,
                            x_max: sx1,
                            y_max: sy1,
                            reason: format!(
                                "stroked path contains non-axis-aligned or curved segment ({:.4},{:.4})-({:.4},{:.4}); stroke ink is not measurable",
                                pa_x, pa_y, pb_x, pb_y
                            ),
                        });
                }
                previous_unmeasured = true;
                continue;
            };
            previous_unmeasured = false;
            let _ = vertical;
            let plus0 = apply_matrix(matrix, a.x + nx, a.y + ny);
            let plus1 = apply_matrix(matrix, b.x + nx, b.y + ny);
            let minus0 = apply_matrix(matrix, a.x - nx, a.y - ny);
            let minus1 = apply_matrix(matrix, b.x - nx, b.y - ny);
            let plus0 = PdfPoint {
                x: plus0.0,
                y: plus0.1,
            };
            let plus1 = PdfPoint {
                x: plus1.0,
                y: plus1.1,
            };
            let minus0 = PdfPoint {
                x: minus0.0,
                y: minus0.1,
            };
            let minus1 = PdfPoint {
                x: minus1.0,
                y: minus1.1,
            };
            let thickness = {
                let t0 = ((plus0.x - minus0.x).powi(2) + (plus0.y - minus0.y).powi(2)).sqrt();
                let t1 = ((plus1.x - minus1.x).powi(2) + (plus1.y - minus1.y).powi(2)).sqrt();
                if vertical {
                    t0
                } else {
                    t1
                }
            };
            let pa = PdfPoint { x: pa_x, y: pa_y };
            let pb = PdfPoint { x: pb_x, y: pb_y };
            let lerp_pt = |p: PdfPoint, q: PdfPoint, t: f64| PdfPoint {
                x: p.x + (q.x - p.x) * t,
                y: p.y + (q.y - p.y) * t,
            };
            for (t0, t1) in geom_ranges {
                let t0 = t0.clamp(0.0, 1.0);
                let t1 = t1.clamp(0.0, 1.0);
                if t1 - t0 <= 1e-12 {
                    continue;
                }
                let visible = clip_param_intervals(pa, pb, t0, t1, active_clips, page_w, page_h);
                for (c0, c1) in visible {
                    let mut quad = vec![
                        lerp_pt(plus0, plus1, c0),
                        lerp_pt(plus0, plus1, c1),
                        lerp_pt(minus0, minus1, c1),
                        lerp_pt(minus0, minus1, c0),
                    ];
                    quad = clip_polygon_rect(&quad, 0.0, 0.0, page_w, page_h);
                    for clip in active_clips {
                        if clip.axis_rect {
                            let (x0, y0, x1, y1) = clip.bbox;
                            quad = clip_polygon_rect(&quad, x0, y0, x1, y1);
                        }
                    }
                    if quad.len() < 3 {
                        continue;
                    }
                    let Some((x0, y0, x1, y1)) = contours_bbox(std::slice::from_ref(&quad)) else {
                        continue;
                    };
                    if (x1 - x0) <= 0.0 || (y1 - y0) <= 0.0 {
                        continue;
                    }
                    if signed_polygon_area(&quad).abs() <= 0.0 {
                        continue;
                    }
                    out.push((orientation.clone(), thickness, x0, y0, x1, y1, quad));
                }
            }
        }
    }
    (out, unmeasured)
}

pub(super) fn rect_contours(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<Vec<PdfPoint>> {
    vec![vec![
        PdfPoint { x: x0, y: y0 },
        PdfPoint { x: x1, y: y0 },
        PdfPoint { x: x1, y: y1 },
        PdfPoint { x: x0, y: y1 },
    ]]
}

/// Closed rectangle stroke contour (5 points) so `windows(2)` covers all 4 edges.
pub(super) fn rect_stroke_contours(x0: f64, y0: f64, x1: f64, y1: f64) -> Vec<Vec<SvgPoint>> {
    vec![vec![
        SvgPoint { x: x0, y: y0 },
        SvgPoint { x: x1, y: y0 },
        SvgPoint { x: x1, y: y1 },
        SvgPoint { x: x0, y: y1 },
        SvgPoint { x: x0, y: y0 },
    ]]
}

pub(super) fn mul_matrix(parent: [f64; 6], child: [f64; 6]) -> [f64; 6] {
    [
        parent[0] * child[0] + parent[2] * child[1],
        parent[1] * child[0] + parent[3] * child[1],
        parent[0] * child[2] + parent[2] * child[3],
        parent[1] * child[2] + parent[3] * child[3],
        parent[0] * child[4] + parent[2] * child[5] + parent[4],
        parent[1] * child[4] + parent[3] * child[5] + parent[5],
    ]
}
