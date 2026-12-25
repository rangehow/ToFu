//! Structural parser for `mutool draw -F svg` streams (`<defs>`, `<clipPath>`,
//! `<g>`, `<path>`, `<rect>`, `<image>`, `<use data-text>`, nested `<svg>`).

use std::sync::OnceLock;

use regex::Regex;

use super::geom2d::{
    clip_state_for_glyph, contours_bbox, extract_visible_axis_strokes, flatten_svg_path,
    is_axis_aligned_rect_contour, mul_matrix, parse_fill_rule_attrs, parse_stroke_dasharray,
    rect_contours, rect_stroke_contours, transform_contours, ClipDef, ClipShape,
};
use super::{
    apply_matrix, parse_svg_len_pt, PdfFillRule, PdfGlyphBox, PdfGraphicBox, PdfPageGraphics,
    PdfPoint, PdfStrokeBox, PdfTextRun, PdfUnmeasuredStroke, SvgPoint,
};

pub(super) fn svg_attr(attrs: &str, name: &str) -> Option<String> {
    let hay = attrs.as_bytes();
    let needle = name.as_bytes();
    let mut i = 0usize;
    while i + needle.len() <= hay.len() {
        if &hay[i..i + needle.len()] == needle {
            let before_ok = i == 0 || hay[i - 1].is_ascii_whitespace();
            let after_idx = i + needle.len();
            let after_ok = after_idx < hay.len()
                && (hay[after_idx].is_ascii_whitespace() || hay[after_idx] == b'=');
            if before_ok && after_ok {
                let mut j = after_idx;
                while j < hay.len() && hay[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < hay.len() && hay[j] == b'=' {
                    j += 1;
                    while j < hay.len() && hay[j].is_ascii_whitespace() {
                        j += 1;
                    }
                    if j < hay.len() && (hay[j] == b'"' || hay[j] == b'\'') {
                        let quote = hay[j];
                        j += 1;
                        let start = j;
                        while j < hay.len() && hay[j] != quote {
                            j += 1;
                        }
                        if j <= hay.len() {
                            return Some(attrs[start..j].to_string());
                        }
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn checked_svg_matrix(attrs: &str) -> Result<Option<[f64; 6]>, String> {
    let Some(raw) = svg_attr(attrs, "transform") else {
        return Ok(None);
    };
    let t = raw.trim();
    let inner = t
        .strip_prefix("matrix(")
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| {
            format!("unsupported SVG transform {raw:?} (only matrix() is measurable)")
        })?;
    let nums: Vec<f64> = inner
        .split(|c: char| c == ',' || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<f64>())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| format!("malformed SVG matrix transform {raw:?}"))?;
    if nums.len() != 6 || nums.iter().any(|v| !v.is_finite()) {
        return Err(format!("malformed SVG matrix transform {raw:?}"));
    }
    Ok(Some([nums[0], nums[1], nums[2], nums[3], nums[4], nums[5]]))
}

fn unescape_xml_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    while i < raw.len() {
        if bytes[i] == b'&' {
            if let Some(rel_end) = raw[i..].find(';') {
                let end = i + rel_end;
                let entity = &raw[i + 1..end];
                let decoded = match entity {
                    "quot" => Some('"'),
                    "apos" => Some('\''),
                    "lt" => Some('<'),
                    "gt" => Some('>'),
                    "amp" => Some('&'),
                    _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                        u32::from_str_radix(&entity[2..], 16)
                            .ok()
                            .and_then(char::from_u32)
                    }
                    _ if entity.starts_with('#') => {
                        entity[1..].parse::<u32>().ok().and_then(char::from_u32)
                    }
                    _ => None,
                };
                if let Some(ch) = decoded {
                    out.push(ch);
                    i = end + 1;
                    continue;
                }
            }
        }
        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}
#[derive(Debug, Clone)]
struct SvgGroupState {
    matrix: [f64; 6],
    clips: Vec<usize>,
    masked: bool,
    opacity: f64,
    fill_rule: PdfFillRule,
}

fn active_clip_bounds(
    clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> Option<(f64, f64, f64, f64)> {
    let mut b = (0.0f64, 0.0f64, page_w, page_h);
    for clip in clips {
        b.0 = b.0.max(clip.bbox.0);
        b.1 = b.1.max(clip.bbox.1);
        b.2 = b.2.min(clip.bbox.2);
        b.3 = b.3.min(clip.bbox.3);
    }
    if b.2 <= b.0 || b.3 <= b.1 {
        None
    } else {
        Some(b)
    }
}

fn parse_clip_defs(
    svg: &str,
) -> Result<(Vec<ClipDef>, std::collections::HashMap<String, usize>), String> {
    static CLIP_DEF_RE: OnceLock<Regex> = OnceLock::new();
    let re = CLIP_DEF_RE.get_or_init(|| {
        Regex::new(r#"(?is)<clipPath\b([^>]*)>(.*?)</clipPath>"#)
            .expect("static clipPath def regex")
    });
    let token_re =
        Regex::new(r#"(?s)<([a-zA-Z][a-zA-Z0-9:_-]*)\b([^>]*?)/?>"#).map_err(|e| e.to_string())?;
    let mut defs = Vec::new();
    let mut ids = std::collections::HashMap::new();
    for cap in re.captures_iter(svg) {
        let attrs = &cap[1];
        let inner = &cap[2];
        let id = svg_attr(attrs, "id")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "svg clipPath missing id".to_string())?;
        if let Some(units) = svg_attr(attrs, "clipPathUnits") {
            if units.trim() != "userSpaceOnUse" {
                return Err(format!(
                    "svg clipPath {id:?} uses unsupported clipPathUnits={units:?}"
                ));
            }
        }
        let clip_matrix = checked_svg_matrix(attrs)?.unwrap_or([1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let mut shapes = Vec::new();
        for tcap in token_re.captures_iter(inner) {
            let tag = &tcap[1];
            let tattrs = &tcap[2];
            match tag {
                "path" => {
                    let d = svg_attr(tattrs, "d")
                        .ok_or_else(|| format!("svg clipPath {id:?} path missing d"))?;
                    let local = flatten_svg_path(&d).ok_or_else(|| {
                        format!("svg clipPath {id:?} contains unsupported path geometry")
                    })?;
                    let tm = checked_svg_matrix(tattrs)?
                        .map(|m| mul_matrix(clip_matrix, m))
                        .unwrap_or(clip_matrix);
                    let contours = transform_contours(&local, tm);
                    if contours_bbox(&contours).is_none() {
                        return Err(format!("svg clipPath {id:?} path has empty geometry"));
                    }
                    let evenodd = svg_attr(tattrs, "clip-rule")
                        .or_else(|| svg_attr(tattrs, "fill-rule"))
                        .is_some_and(|v| v.eq_ignore_ascii_case("evenodd"));
                    shapes.push(ClipShape { contours, evenodd });
                }
                "rect" => {
                    let parse_attr = |name: &str, default: f64| -> Result<f64, String> {
                        match svg_attr(tattrs, name) {
                            Some(v) => v.trim().parse::<f64>().map_err(|_| {
                                format!("svg clipPath {id:?} rect has invalid {name}")
                            }),
                            None => Ok(default),
                        }
                    };
                    let x = parse_attr("x", 0.0)?;
                    let y = parse_attr("y", 0.0)?;
                    let w = parse_attr("width", 0.0)?;
                    let h = parse_attr("height", 0.0)?;
                    if w <= 0.0 || h <= 0.0 {
                        return Err(format!("svg clipPath {id:?} rect has non-positive size"));
                    }
                    let tm = checked_svg_matrix(tattrs)?
                        .map(|m| mul_matrix(clip_matrix, m))
                        .unwrap_or(clip_matrix);
                    let local = rect_contours(x, y, x + w, y + h);
                    let contours: Vec<Vec<PdfPoint>> = local
                        .iter()
                        .map(|c| {
                            c.iter()
                                .map(|p| {
                                    let (tx, ty) = apply_matrix(tm, p.x, p.y);
                                    PdfPoint { x: tx, y: ty }
                                })
                                .collect()
                        })
                        .collect();
                    let evenodd = svg_attr(tattrs, "clip-rule")
                        .or_else(|| svg_attr(tattrs, "fill-rule"))
                        .is_some_and(|v| v.eq_ignore_ascii_case("evenodd"));
                    shapes.push(ClipShape { contours, evenodd });
                }
                other => {
                    return Err(format!(
                        "svg clipPath {id:?} contains unsupported child <{other}>"
                    ));
                }
            }
        }
        if shapes.is_empty() {
            return Err(format!("svg clipPath {id:?} contains no measurable shapes"));
        }
        let mut bbox: Option<(f64, f64, f64, f64)> = None;
        for shape in &shapes {
            let Some((x0, y0, x1, y1)) = contours_bbox(&shape.contours) else {
                continue;
            };
            bbox = Some(match bbox {
                None => (x0, y0, x1, y1),
                Some((a, b, c, d)) => (a.min(x0), b.min(y0), c.max(x1), d.max(y1)),
            });
        }
        let bbox = bbox.ok_or_else(|| format!("svg clipPath {id:?} has no finite bbox"))?;
        let axis_rect = shapes.len() == 1
            && shapes[0].contours.len() == 1
            && is_axis_aligned_rect_contour(&shapes[0].contours[0]).is_some();
        let idx = defs.len();
        defs.push(ClipDef {
            shapes,
            bbox,
            axis_rect,
        });
        ids.insert(id, idx);
    }
    Ok((defs, ids))
}

#[derive(Debug, Clone)]
struct FontGlyphDef {
    contours: Vec<Vec<SvgPoint>>,
    fill_rule: PdfFillRule,
}

fn parse_font_glyph_paths(
    svg: &str,
) -> Result<std::collections::HashMap<String, FontGlyphDef>, String> {
    static DEFS_RE: OnceLock<Regex> = OnceLock::new();
    static PATH_RE: OnceLock<Regex> = OnceLock::new();
    static GROUP_RE: OnceLock<Regex> = OnceLock::new();
    let defs_re = DEFS_RE
        .get_or_init(|| Regex::new(r"(?is)<defs\b[^>]*>(.*?)</defs>").expect("static defs regex"));
    let path_re = PATH_RE
        .get_or_init(|| Regex::new(r"(?s)<path\b([^>]*?)/?>").expect("static defs path regex"));
    let group_re = GROUP_RE.get_or_init(|| {
        Regex::new(r"(?is)<g\b([^>]*)>(.*?)</g>").expect("static defs glyph group regex")
    });
    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut out = std::collections::HashMap::new();
    for dcap in defs_re.captures_iter(svg) {
        let defs = &dcap[1];
        for pcap in path_re.captures_iter(defs) {
            let attrs = &pcap[1];
            let Some(id) = svg_attr(attrs, "id") else {
                continue;
            };
            if !id.starts_with("font_") || out.contains_key(&id) {
                continue;
            }
            let Some(d) = svg_attr(attrs, "d") else {
                continue;
            };
            let local = flatten_svg_path(&d)
                .ok_or_else(|| format!("svg font glyph {id:?} has unsupported path geometry"))?;
            let tm = checked_svg_matrix(attrs)?.unwrap_or(identity);
            let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg font glyph {id:?}"))?
                .unwrap_or(PdfFillRule::NonZero);
            let contours: Vec<Vec<SvgPoint>> = local
                .iter()
                .map(|c| {
                    c.iter()
                        .map(|p| {
                            let (x, y) = apply_matrix(tm, p.x, p.y);
                            SvgPoint { x, y }
                        })
                        .collect()
                })
                .collect();
            out.insert(
                id,
                FontGlyphDef {
                    contours,
                    fill_rule,
                },
            );
        }
        // Mutool emits Type3/embedded glyphs as `<g id="font_N_M"><path transform=... d=.../></g>`
        // rather than a direct `<path id="font_N_M">`; resolve both definition forms.
        for gcap in group_re.captures_iter(defs) {
            let gattrs = &gcap[1];
            let inner = &gcap[2];
            let Some(id) = svg_attr(gattrs, "id") else {
                continue;
            };
            if !id.starts_with("font_") || out.contains_key(&id) {
                continue;
            }
            let outer_tm = checked_svg_matrix(gattrs)?.unwrap_or(identity);
            let group_rule = parse_fill_rule_attrs(gattrs, &format!("svg font glyph {id:?}"))?;
            let mut contours_all: Vec<Vec<SvgPoint>> = Vec::new();
            let mut fill_rule = group_rule.unwrap_or(PdfFillRule::NonZero);
            for pcap in path_re.captures_iter(inner) {
                let pattrs = &pcap[1];
                let Some(d) = svg_attr(pattrs, "d") else {
                    continue;
                };
                if let Some(rule) =
                    parse_fill_rule_attrs(pattrs, &format!("svg font glyph {id:?} path"))?
                {
                    fill_rule = rule;
                }
                let local = flatten_svg_path(&d).ok_or_else(|| {
                    format!("svg font glyph {id:?} has unsupported path geometry")
                })?;
                let tm = checked_svg_matrix(pattrs)?
                    .map(|m| mul_matrix(outer_tm, m))
                    .unwrap_or(outer_tm);
                for c in local {
                    let contour: Vec<SvgPoint> = c
                        .iter()
                        .map(|p| {
                            let (x, y) = apply_matrix(tm, p.x, p.y);
                            SvgPoint { x, y }
                        })
                        .collect();
                    contours_all.push(contour);
                }
            }
            if !contours_all.is_empty() {
                out.insert(
                    id,
                    FontGlyphDef {
                        contours: contours_all,
                        fill_rule,
                    },
                );
            }
        }
    }
    Ok(out)
}

fn parse_svg_len_f64(raw: &str) -> Result<f64, String> {
    parse_svg_len_pt(raw).ok_or_else(|| format!("invalid SVG length {raw:?}"))
}

fn svg_attr_f64(attrs: &str, name: &str, default: f64, ctx: &str) -> Result<f64, String> {
    match svg_attr(attrs, name) {
        Some(v) => v
            .trim()
            .parse::<f64>()
            .map_err(|_| format!("{ctx} has invalid {name} {v:?}")),
        None => Ok(default),
    }
}

fn parse_strokes_for_path(
    page: usize,
    order: usize,
    masked: bool,
    local: &[Vec<SvgPoint>],
    matrix: [f64; 6],
    attrs: &str,
    active_clips: &[&ClipDef],
    page_w: f64,
    page_h: f64,
) -> Result<(Vec<PdfStrokeBox>, Vec<PdfUnmeasuredStroke>), String> {
    let ctx = format!("svg page {page} stroked path");
    let Some(raw_stroke) = svg_attr(attrs, "stroke") else {
        return Ok((Vec::new(), Vec::new()));
    };
    let paint = raw_stroke.trim();
    if paint.eq_ignore_ascii_case("none") {
        return Ok((Vec::new(), Vec::new()));
    }
    let stroke_width = svg_attr_f64(attrs, "stroke-width", 1.0, &ctx)?;
    if !stroke_width.is_finite() || stroke_width <= 0.0 {
        return Ok((Vec::new(), Vec::new()));
    }
    if paint.to_ascii_lowercase().starts_with("url(") {
        let mut bbox: Option<(f64, f64, f64, f64)> = None;
        for contour in local {
            for p in contour {
                let (x, y) = apply_matrix(matrix, p.x, p.y);
                bbox = Some(match bbox {
                    None => (x, y, x, y),
                    Some((x0, y0, x1, y1)) => (x0.min(x), y0.min(y), x1.max(x), y1.max(y)),
                });
            }
        }
        let pad = (stroke_width * matrix[0].abs().max(matrix[3].abs())).max(0.5);
        let (x_min, y_min, x_max, y_max) = bbox.unwrap_or((0.0, 0.0, 0.0, 0.0));
        return Ok((
            Vec::new(),
            vec![PdfUnmeasuredStroke {
                x_min: x_min - pad,
                y_min: y_min - pad,
                x_max: x_max + pad,
                y_max: y_max + pad,
                reason: format!(
                    "stroked path uses non-solid stroke paint {raw_stroke:?} (gradient/pattern not measurable)"
                ),
            }],
        ));
    }
    let dash = parse_stroke_dasharray(attrs)?;
    let dash_offset = svg_attr_f64(attrs, "stroke-dashoffset", 0.0, &ctx)?;
    let (quads, unmeasured) = extract_visible_axis_strokes(
        local,
        matrix,
        stroke_width,
        dash.as_deref(),
        dash_offset,
        active_clips,
        page_w,
        page_h,
    );
    let mut out = Vec::new();
    for (orientation, thickness, x_min, y_min, x_max, y_max, quad) in quads {
        let centerline = if orientation == "vertical" {
            let x = 0.5 * (x_min + x_max);
            [PdfPoint { x, y: y_min }, PdfPoint { x, y: y_max }]
        } else {
            let y = 0.5 * (y_min + y_max);
            [PdfPoint { x: x_min, y }, PdfPoint { x: x_max, y }]
        };
        out.push(PdfStrokeBox {
            page,
            order,
            orientation,
            x_min,
            y_min,
            x_max,
            y_max,
            thickness,
            quads: vec![quad],
            centerline,
            masked,
        });
    }
    Ok((out, unmeasured.into_iter().collect()))
}

fn parse_svg_page_geometry(
    body: &str,
    page: usize,
    page_w: f64,
    page_h: f64,
) -> Result<PdfPageGraphics, String> {
    static DEFS_RE: OnceLock<Regex> = OnceLock::new();
    static CLIP_RE: OnceLock<Regex> = OnceLock::new();
    static MASK_RE: OnceLock<Regex> = OnceLock::new();
    static PATTERN_RE: OnceLock<Regex> = OnceLock::new();
    static SYMBOL_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_RE: OnceLock<Regex> = OnceLock::new();
    let defs_re = DEFS_RE.get_or_init(|| {
        Regex::new(r"(?is)<defs\b[^>]*>.*?</defs>").expect("static svg defs regex")
    });
    let clip_re = CLIP_RE.get_or_init(|| {
        Regex::new(r"(?is)<clipPath\b[^>]*>.*?</clipPath>").expect("static svg clipPath regex")
    });
    let mask_re = MASK_RE.get_or_init(|| {
        Regex::new(r"(?is)<mask\b[^>]*>.*?</mask>").expect("static svg mask regex")
    });
    let pattern_re = PATTERN_RE.get_or_init(|| {
        Regex::new(r"(?is)<pattern\b[^>]*>.*?</pattern>").expect("static svg pattern regex")
    });
    let symbol_re = SYMBOL_RE.get_or_init(|| {
        Regex::new(r"(?is)<(?:symbol|marker)\b[^>]*>.*?</(?:symbol|marker)>")
            .expect("static svg symbol regex")
    });
    let token_re = TOKEN_RE.get_or_init(|| {
        Regex::new(r"(?s)<(/?)([a-zA-Z][a-zA-Z0-9:_-]*)\b([^>]*?)(/?)>")
            .expect("static svg token regex")
    });

    let (clip_defs, clip_ids) = parse_clip_defs(body)?;
    let font_paths = parse_font_glyph_paths(body)?;
    let without_defs = defs_re.replace_all(body, " ");
    let without_clips = clip_re.replace_all(&without_defs, " ");
    let without_masks = mask_re.replace_all(&without_clips, " ");
    let without_patterns = pattern_re.replace_all(&without_masks, " ");
    let visible = symbol_re.replace_all(&without_patterns, " ");

    let mut graphics: Vec<PdfGraphicBox> = Vec::new();
    let mut glyphs: Vec<PdfGlyphBox> = Vec::new();
    let mut runs: Vec<PdfTextRun> = Vec::new();
    let mut strokes: Vec<PdfStrokeBox> = Vec::new();
    let mut unmeasured_strokes: Vec<PdfUnmeasuredStroke> = Vec::new();
    let mut run_meta: Option<(usize, PdfPoint, PdfPoint, f64)> = None;
    let mut order = 0usize;
    let identity = [1.0, 0.0, 0.0, 1.0, 0.0, 0.0];
    let mut stack = vec![SvgGroupState {
        matrix: identity,
        clips: Vec::new(),
        masked: false,
        opacity: 1.0,
        fill_rule: PdfFillRule::NonZero,
    }];

    for cap in token_re.captures_iter(&visible) {
        let closing = !cap[1].is_empty();
        let tag = &cap[2];
        let attrs = &cap[3];
        let self_closing = !cap[4].is_empty();
        if closing {
            match tag {
                "g" | "svg" => {
                    if stack.len() <= 1 {
                        return Err(format!("svg page {page} has unbalanced closing </{tag}>"));
                    }
                    stack.pop();
                }
                "path" | "rect" | "image" | "use" => {}
                other => {
                    return Err(format!(
                        "svg page {page} has unsupported closing </{other}>"
                    ));
                }
            }
            continue;
        }
        match tag {
            "defs" | "clipPath" | "mask" | "pattern" | "symbol" | "marker" => {
                if !self_closing {
                    // Definitions are stripped before tokenization; reaching here means unsupported nesting.
                    return Err(format!(
                        "svg page {page} has unsupported visible definition <{tag}>"
                    ));
                }
                continue;
            }
            "g" | "svg" => {
                let Some(parent) = stack.last() else {
                    return Err(format!("svg page {page} missing root group state"));
                };
                let own = checked_svg_matrix(attrs).map_err(|e| format!("page {page}: {e}"))?;
                let mut matrix = own
                    .map(|m| mul_matrix(parent.matrix, m))
                    .unwrap_or(parent.matrix);
                if tag == "svg" {
                    let sx = match svg_attr(attrs, "x") {
                        Some(v) => parse_svg_len_f64(&v)?,
                        None => 0.0,
                    };
                    let sy = match svg_attr(attrs, "y") {
                        Some(v) => parse_svg_len_f64(&v)?,
                        None => 0.0,
                    };
                    if sx != 0.0 || sy != 0.0 {
                        matrix = mul_matrix(matrix, [1.0, 0.0, 0.0, 1.0, sx, sy]);
                    }
                }
                let mut clips = parent.clips.clone();
                if let Some(raw) = svg_attr(attrs, "clip-path") {
                    let t = raw.trim();
                    let id = t
                        .strip_prefix("url(#")
                        .and_then(|s| s.strip_suffix(')'))
                        .ok_or_else(|| {
                            format!("svg page {page} has unsupported clip-path {raw:?}")
                        })?;
                    let idx = *clip_ids.get(id).ok_or_else(|| {
                        format!("svg page {page} references undefined clipPath {id:?}")
                    })?;
                    clips.push(idx);
                }
                let masked = parent.masked || svg_attr(attrs, "mask").is_some();
                let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg page {page} group"))?
                    .unwrap_or(parent.fill_rule);
                let group_opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} group has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                if !self_closing {
                    stack.push(SvgGroupState {
                        matrix,
                        clips,
                        masked,
                        opacity: parent.opacity * group_opacity,
                        fill_rule,
                    });
                }
                continue;
            }
            "path" | "rect" | "image" | "use" => {}
            other => {
                return Err(format!(
                    "svg page {page} contains unsupported painted element <{other}>"
                ));
            }
        }
        let Some(parent) = stack.last() else {
            return Err(format!("svg page {page} missing root group state"));
        };
        let own = checked_svg_matrix(attrs).map_err(|e| format!("page {page}: {e}"))?;
        let matrix = own
            .map(|m| mul_matrix(parent.matrix, m))
            .unwrap_or(parent.matrix);
        let mut active_clip_idxs = parent.clips.clone();
        if let Some(raw) = svg_attr(attrs, "clip-path") {
            let t = raw.trim();
            let id = t
                .strip_prefix("url(#")
                .and_then(|s| s.strip_suffix(')'))
                .ok_or_else(|| format!("svg page {page} has unsupported clip-path {raw:?}"))?;
            let idx = *clip_ids
                .get(id)
                .ok_or_else(|| format!("svg page {page} references undefined clipPath {id:?}"))?;
            active_clip_idxs.push(idx);
        }
        let active_clips: Vec<&ClipDef> = active_clip_idxs
            .iter()
            .map(|idx| &clip_defs[*idx])
            .collect();
        let is_masked = parent.masked || svg_attr(attrs, "mask").is_some();
        match tag {
            "path" => {
                let d = svg_attr(attrs, "d")
                    .ok_or_else(|| format!("svg page {page} path missing d attribute"))?;
                let fill_raw = svg_attr(attrs, "fill");
                let fill_lower = fill_raw.as_deref().map(|s| s.trim().to_ascii_lowercase());
                let has_stroke = svg_attr(attrs, "stroke")
                    .is_some_and(|s| !s.trim().eq_ignore_ascii_case("none"));
                let ctx = format!("svg page {page} path");
                let fill_rule = parse_fill_rule_attrs(attrs, &ctx)?.unwrap_or(parent.fill_rule);
                let opacity = svg_attr_f64(attrs, "opacity", 1.0, &ctx)?;
                let fill_opacity = svg_attr_f64(attrs, "fill-opacity", 1.0, &ctx)?;
                let stroke_opacity = svg_attr_f64(attrs, "stroke-opacity", 1.0, &ctx)?;
                let local = flatten_svg_path(&d).ok_or_else(|| {
                    format!("svg page {page} path has unsupported/empty geometry")
                })?;
                if has_stroke && parent.opacity * opacity * stroke_opacity > 0.0 {
                    let (path_strokes, path_unmeasured) = parse_strokes_for_path(
                        page,
                        order,
                        is_masked,
                        &local,
                        matrix,
                        attrs,
                        &active_clips,
                        page_w,
                        page_h,
                    )?;
                    strokes.extend(path_strokes);
                    unmeasured_strokes.extend(path_unmeasured);
                }
                if fill_lower.as_deref() == Some("none") {
                    order += 1;
                    continue;
                }
                let fill_alpha = parent.opacity * opacity * fill_opacity;
                if fill_alpha <= 0.0 {
                    order += 1;
                    continue;
                }
                let contours = transform_contours(&local, matrix);
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let Some((clip_x0, clip_y0, clip_x1, clip_y1)) =
                    active_clip_bounds(&active_clips, page_w, page_h)
                else {
                    order += 1;
                    continue;
                };
                let cx_min = x_min.max(clip_x0);
                let cy_min = y_min.max(clip_y0);
                let cx_max = x_max.min(clip_x1);
                let cy_max = y_max.min(clip_y1);
                if cx_max <= cx_min || cy_max <= cy_min {
                    order += 1;
                    continue;
                }
                let fill_measurable = !fill_lower.as_deref().is_some_and(|f| f.starts_with("url("));
                graphics.push(PdfGraphicBox {
                    page,
                    x_min: cx_min,
                    y_min: cy_min,
                    x_max: cx_max,
                    y_max: cy_max,
                    kind: "path".into(),
                    order,
                    fill_painted: true,
                    fill_measurable,
                    masked: is_masked,
                    fill_opaque: fill_alpha >= 1.0 - 1e-9,
                    fill_contours: contours,
                    fill_rule,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            "rect" => {
                let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg page {page} rect"))?
                    .unwrap_or(parent.fill_rule);
                let x = match svg_attr(attrs, "x") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let y = match svg_attr(attrs, "y") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let w = parse_svg_len_f64(
                    &svg_attr(attrs, "width")
                        .ok_or_else(|| format!("svg page {page} rect missing width"))?,
                )?;
                let h = parse_svg_len_f64(
                    &svg_attr(attrs, "height")
                        .ok_or_else(|| format!("svg page {page} rect missing height"))?,
                )?;
                let fill_lower = svg_attr(attrs, "fill").map(|s| s.trim().to_ascii_lowercase());
                let has_stroke = svg_attr(attrs, "stroke")
                    .is_some_and(|s| !s.trim().eq_ignore_ascii_case("none"));
                let ctx = format!("svg page {page} rect");
                let opacity = svg_attr_f64(attrs, "opacity", 1.0, &ctx)?;
                let fill_opacity = svg_attr_f64(attrs, "fill-opacity", 1.0, &ctx)?;
                let stroke_opacity = svg_attr_f64(attrs, "stroke-opacity", 1.0, &ctx)?;
                if w <= 0.0 || h <= 0.0 {
                    order += 1;
                    continue;
                }
                if has_stroke && parent.opacity * opacity * stroke_opacity > 0.0 {
                    let stroke_local = rect_stroke_contours(x, y, x + w, y + h);
                    let (rect_strokes, rect_unmeasured) = parse_strokes_for_path(
                        page,
                        order,
                        is_masked,
                        &stroke_local,
                        matrix,
                        attrs,
                        &active_clips,
                        page_w,
                        page_h,
                    )?;
                    strokes.extend(rect_strokes);
                    unmeasured_strokes.extend(rect_unmeasured);
                }
                if fill_lower.as_deref() == Some("none") {
                    order += 1;
                    continue;
                }
                let fill_alpha = parent.opacity * opacity * fill_opacity;
                if fill_alpha <= 0.0 {
                    order += 1;
                    continue;
                }
                let local = rect_contours(x, y, x + w, y + h);
                let contours: Vec<Vec<PdfPoint>> = local
                    .iter()
                    .map(|c| {
                        c.iter()
                            .map(|p| {
                                let (tx, ty) = apply_matrix(matrix, p.x, p.y);
                                PdfPoint { x: tx, y: ty }
                            })
                            .collect()
                    })
                    .collect();
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let Some((clip_x0, clip_y0, clip_x1, clip_y1)) =
                    active_clip_bounds(&active_clips, page_w, page_h)
                else {
                    order += 1;
                    continue;
                };
                let cx_min = x_min.max(clip_x0);
                let cy_min = y_min.max(clip_y0);
                let cx_max = x_max.min(clip_x1);
                let cy_max = y_max.min(clip_y1);
                if cx_max <= cx_min || cy_max <= cy_min {
                    order += 1;
                    continue;
                }
                let fill_measurable = !fill_lower.as_deref().is_some_and(|f| f.starts_with("url("));
                graphics.push(PdfGraphicBox {
                    page,
                    x_min: cx_min,
                    y_min: cy_min,
                    x_max: cx_max,
                    y_max: cy_max,
                    kind: "rect".into(),
                    order,
                    fill_painted: true,
                    fill_measurable,
                    masked: is_masked,
                    fill_opaque: fill_alpha >= 1.0 - 1e-9,
                    fill_contours: contours,
                    fill_rule,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            "image" => {
                let x = match svg_attr(attrs, "x") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let y = match svg_attr(attrs, "y") {
                    Some(v) => parse_svg_len_f64(&v)?,
                    None => 0.0,
                };
                let w = parse_svg_len_f64(
                    &svg_attr(attrs, "width")
                        .ok_or_else(|| format!("svg page {page} image missing numeric width"))?,
                )?;
                let h = parse_svg_len_f64(
                    &svg_attr(attrs, "height")
                        .ok_or_else(|| format!("svg page {page} image missing numeric height"))?,
                )?;
                let opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} image has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                let image_alpha = parent.opacity * opacity;
                if image_alpha <= 0.0 || w <= 0.0 || h <= 0.0 {
                    order += 1;
                    continue;
                }
                let local = rect_contours(x, y, x + w, y + h);
                let contours: Vec<Vec<PdfPoint>> = local
                    .iter()
                    .map(|c| {
                        c.iter()
                            .map(|p| {
                                let (tx, ty) = apply_matrix(matrix, p.x, p.y);
                                PdfPoint { x: tx, y: ty }
                            })
                            .collect()
                    })
                    .collect();
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let Some((clip_x0, clip_y0, clip_x1, clip_y1)) =
                    active_clip_bounds(&active_clips, page_w, page_h)
                else {
                    order += 1;
                    continue;
                };
                let cx_min = x_min.max(clip_x0);
                let cy_min = y_min.max(clip_y0);
                let cx_max = x_max.min(clip_x1);
                let cy_max = y_max.min(clip_y1);
                if cx_max <= cx_min || cy_max <= cy_min {
                    order += 1;
                    continue;
                }
                graphics.push(PdfGraphicBox {
                    page,
                    x_min: cx_min,
                    y_min: cy_min,
                    x_max: cx_max,
                    y_max: cy_max,
                    kind: "image".into(),
                    order,
                    fill_painted: true,
                    fill_measurable: true,
                    masked: is_masked,
                    fill_opaque: image_alpha >= 1.0 - 1e-9,
                    fill_contours: contours,
                    fill_rule: PdfFillRule::NonZero,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            "use" => {
                let raw_text = svg_attr(attrs, "data-text").ok_or_else(|| {
                    format!("svg page {page} <use> without data-text (vector symbol unsupported)")
                })?;
                let text = unescape_xml_text(&raw_text);
                if text.is_empty() || text.chars().all(|c| c.is_whitespace()) {
                    run_meta = None;
                    order += 1;
                    continue;
                }
                if svg_attr(attrs, "fill").is_some_and(|f| f.trim().eq_ignore_ascii_case("none")) {
                    run_meta = None;
                    order += 1;
                    continue;
                }
                let text_opacity = match svg_attr(attrs, "opacity") {
                    Some(v) => v
                        .trim()
                        .parse::<f64>()
                        .map_err(|_| format!("svg page {page} text has invalid opacity {v:?}"))?,
                    None => 1.0,
                };
                let text_fill_opacity = match svg_attr(attrs, "fill-opacity") {
                    Some(v) => v.trim().parse::<f64>().map_err(|_| {
                        format!("svg page {page} text has invalid fill-opacity {v:?}")
                    })?,
                    None => 1.0,
                };
                if parent.opacity * text_opacity * text_fill_opacity <= 0.0 {
                    run_meta = None;
                    order += 1;
                    continue;
                }
                let href = svg_attr(attrs, "xlink:href")
                    .or_else(|| svg_attr(attrs, "href"))
                    .ok_or_else(|| format!("svg page {page} text use missing xlink:href"))?;
                let id = href
                    .strip_prefix('#')
                    .ok_or_else(|| format!("svg page {page} unsupported use href {href:?}"))?;
                let glyph_def = font_paths.get(id).ok_or_else(|| {
                    format!("svg page {page} text glyph {id:?} missing from <defs>")
                })?;
                let fill_rule = parse_fill_rule_attrs(attrs, &format!("svg page {page} text"))?
                    .unwrap_or(glyph_def.fill_rule);
                let glyph_masked = is_masked || parent.masked;
                let mut use_matrix = own.unwrap_or(identity);
                if own.is_none() {
                    let ux = match svg_attr(attrs, "x") {
                        Some(v) => parse_svg_len_f64(&v)?,
                        None => 0.0,
                    };
                    let uy = match svg_attr(attrs, "y") {
                        Some(v) => parse_svg_len_f64(&v)?,
                        None => 0.0,
                    };
                    use_matrix = [1.0, 0.0, 0.0, 1.0, ux, uy];
                }
                let matrix = mul_matrix(parent.matrix, use_matrix);
                let contours = transform_contours(&glyph_def.contours, matrix);
                let Some((x_min, y_min, x_max, y_max)) = contours_bbox(&contours) else {
                    order += 1;
                    continue;
                };
                let clip_state =
                    clip_state_for_glyph(&contours, fill_rule, &active_clips, page_w, page_h);
                let origin = {
                    let (ox, oy) = apply_matrix(matrix, 0.0, 0.0);
                    PdfPoint { x: ox, y: oy }
                };
                let dir_len = (matrix[0] * matrix[0] + matrix[1] * matrix[1]).sqrt();
                let dir = if dir_len > 1e-9 {
                    PdfPoint {
                        x: matrix[0] / dir_len,
                        y: matrix[1] / dir_len,
                    }
                } else {
                    PdfPoint { x: 1.0, y: 0.0 }
                };
                let cont_run_id = run_meta.and_then(|(rid, prev_o, prev_d, prev_s)| {
                    let dx = origin.x - prev_o.x;
                    let dy = origin.y - prev_o.y;
                    let along = dx * prev_d.x + dy * prev_d.y;
                    let perp = (dx * prev_d.y - dy * prev_d.x).abs();
                    let dot = dir.x * prev_d.x + dir.y * prev_d.y;
                    let size_ok = (dir_len - prev_s).abs() <= 0.02 * prev_s.max(1e-6);
                    (dot > 0.9995
                        && perp <= 0.35 * prev_s
                        && along >= -0.05 * prev_s
                        && along <= 1.05 * prev_s
                        && size_ok
                        && runs.get(rid).is_some())
                    .then_some(rid)
                });
                let run_id = match cont_run_id {
                    Some(rid) => rid,
                    None => {
                        let rid = runs.len();
                        runs.push(PdfTextRun {
                            run_id: rid,
                            page,
                            order,
                            text: String::new(),
                            x_min,
                            y_min,
                            x_max,
                            y_max,
                        });
                        rid
                    }
                };
                if let Some(run) = runs.get_mut(run_id) {
                    run.text.push_str(&text);
                    run.x_min = run.x_min.min(x_min);
                    run.y_min = run.y_min.min(y_min);
                    run.x_max = run.x_max.max(x_max);
                    run.y_max = run.y_max.max(y_max);
                }
                run_meta = Some((run_id, origin, dir, dir_len));
                glyphs.push(PdfGlyphBox {
                    page,
                    order,
                    run_id,
                    text,
                    x_min,
                    y_min,
                    x_max,
                    y_max,
                    contours,
                    fill_rule,
                    masked: glyph_masked,
                    clip_state,
                    clip_idxs: active_clip_idxs.clone(),
                });
                order += 1;
            }
            _ => {}
        }
    }
    if stack.len() != 1 {
        return Err(format!("svg page {page} has unclosed <g> groups"));
    }
    Ok(PdfPageGraphics {
        page,
        width_pt: page_w,
        height_pt: page_h,
        graphics,
        glyphs,
        text_runs: runs,
        strokes,
        unmeasured_strokes,
        unverified_reason: None,
        clip_defs,
    })
}

fn is_svg_open_tag(bytes: &[u8], pos: usize) -> bool {
    pos + 4 <= bytes.len()
        && bytes[pos] == b'<'
        && bytes[pos + 1..pos + 4].eq_ignore_ascii_case(b"svg")
        && (pos + 4 == bytes.len()
            || matches!(bytes[pos + 4], b' ' | b'\t' | b'\r' | b'\n' | b'>' | b'/'))
}

fn is_svg_close_tag(bytes: &[u8], pos: usize) -> bool {
    pos + 5 <= bytes.len()
        && bytes[pos] == b'<'
        && bytes[pos + 1] == b'/'
        && bytes[pos + 2..pos + 5].eq_ignore_ascii_case(b"svg")
        && (pos + 5 == bytes.len() || matches!(bytes[pos + 5], b' ' | b'\t' | b'\r' | b'\n' | b'>'))
}

fn scan_tag_end(bytes: &[u8], start: usize) -> Option<(usize, bool)> {
    let mut k = start;
    let mut quote: Option<u8> = None;
    while k < bytes.len() {
        let b = bytes[k];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            let self_closing = k > start && bytes[k - 1] == b'/';
            return Some((k, self_closing));
        }
        k += 1;
    }
    None
}

/// Extract top-level `<svg ...>...</svg>` blocks using balanced tag depth
/// scanning so nested `<svg>` elements never truncate the enclosing page.
fn extract_top_level_svg_blocks(svg: &str) -> Result<Vec<(&str, &str)>, String> {
    let bytes = svg.as_bytes();
    let n = bytes.len();
    let mut blocks = Vec::new();
    let mut i = 0usize;

    while i < n {
        if bytes[i] != b'<' {
            i += 1;
            continue;
        }
        if bytes[i..].starts_with(b"<!--") {
            let Some(end) = svg[i + 4..].find("-->") else {
                return Err("mutool draw -F svg output has unclosed XML comment".to_string());
            };
            i = i + 4 + end + 3;
            continue;
        }
        if is_svg_open_tag(bytes, i) {
            let attrs_start = i + 4;
            let (tag_end, self_closing) = scan_tag_end(bytes, attrs_start).ok_or_else(|| {
                "mutool draw -F svg output has unclosed <svg> start tag".to_string()
            })?;
            let attrs_end = if self_closing { tag_end - 1 } else { tag_end };
            let attrs = &svg[attrs_start..attrs_end];
            if self_closing {
                blocks.push((attrs, ""));
                i = tag_end + 1;
                continue;
            }
            let body_start = tag_end + 1;
            let mut j = body_start;
            let mut depth = 1usize;
            while j < n && depth > 0 {
                if bytes[j] != b'<' {
                    j += 1;
                    continue;
                }
                if bytes[j..].starts_with(b"<!--") {
                    let Some(end) = svg[j + 4..].find("-->") else {
                        return Err(
                            "mutool draw -F svg output has unclosed XML comment".to_string()
                        );
                    };
                    j = j + 4 + end + 3;
                    continue;
                }
                if is_svg_open_tag(bytes, j) {
                    let (nested_end, nested_sc) = scan_tag_end(bytes, j + 4).ok_or_else(|| {
                        "mutool draw -F svg output has unclosed nested <svg> start tag".to_string()
                    })?;
                    if !nested_sc {
                        depth += 1;
                    }
                    j = nested_end + 1;
                    continue;
                }
                if is_svg_close_tag(bytes, j) {
                    let (close_end, _) = scan_tag_end(bytes, j + 5).ok_or_else(|| {
                        "mutool draw -F svg output has unclosed </svg> end tag".to_string()
                    })?;
                    depth -= 1;
                    if depth == 0 {
                        blocks.push((attrs, &svg[body_start..j]));
                        i = close_end + 1;
                        break;
                    }
                    j = close_end + 1;
                    continue;
                }
                j += 1;
            }
            if depth > 0 {
                return Err("mutool draw -F svg output has unclosed <svg> element".to_string());
            }
            continue;
        }
        i += 1;
    }

    Ok(blocks)
}

/// Parse `mutool draw -F svg` output into per-page graphic bounding boxes.
///
/// Accepts either a single SVG document (one page) or concatenated SVG documents.
/// Returns an error for malformed/unparseable input so callers can fail closed
/// with `pdf_graphic_geometry_unverified`.
pub fn parse_mutool_svg_graphics(svg: &str) -> Result<Vec<PdfPageGraphics>, String> {
    let trimmed = svg.trim();
    if trimmed.is_empty() {
        return Err("mutool draw -F svg returned empty output".to_string());
    }
    let blocks = extract_top_level_svg_blocks(svg)?;
    let mut pages = Vec::with_capacity(blocks.len());
    for (idx, (attrs, body)) in blocks.into_iter().enumerate() {
        let page = idx + 1;
        let width_pt = svg_attr(attrs, "width").and_then(|v| parse_svg_len_pt(&v));
        let height_pt = svg_attr(attrs, "height").and_then(|v| parse_svg_len_pt(&v));
        let page_result = match (width_pt, height_pt) {
            (Some(w), Some(h)) if w > 0.0 && h > 0.0 => parse_svg_page_geometry(body, page, w, h),
            _ => Err(format!(
                "svg page {page} has missing/invalid width or height"
            )),
        };
        let (width_pt, height_pt) = (width_pt.unwrap_or(0.0), height_pt.unwrap_or(0.0));
        match page_result {
            Ok(p) => {
                pages.push(p);
            }
            Err(err) => {
                pages.push(PdfPageGraphics {
                    page,
                    width_pt,
                    height_pt,
                    graphics: Vec::new(),
                    glyphs: Vec::new(),
                    text_runs: Vec::new(),
                    strokes: Vec::new(),
                    unmeasured_strokes: Vec::new(),
                    unverified_reason: Some(err),
                    clip_defs: Vec::new(),
                });
            }
        }
    }
    if pages.is_empty() {
        return Err("mutool draw -F svg output contained no <svg> page root".to_string());
    }
    Ok(pages)
}
