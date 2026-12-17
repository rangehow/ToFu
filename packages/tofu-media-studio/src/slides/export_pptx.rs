//! Pure-Rust native OOXML PPTX exporter (`packages/tofu-media-studio/src`).
//!
//! Generates complete, editable PowerPoint/WPS/LibreOffice OOXML `.pptx`
//! packages directly via `super::ooxml::ZipWriter` (zero `python-pptx`, zero
//! `lxml`, zero `unsafe`):
//!   * Fixed-geometry text boxes (`noAutofit` / `normAutofit fontScale="100000"`
//!     / `spAutoFit`), exact point line-pitch (`spcPts`), zero paragraph
//!     inheritance, Latin+EA+CS typefaces, rich runs, hyperlinks, sub/sup.
//!   * Preset and custom SVG-path autoshapes, solid/alpha/gradient fills,
//!     dashed/dotted borders, outer shadows, rotation, opacity.
//!   * Straight two-point native connectors (`p:cxnSp`) and smooth/polyline
//!     freeforms with DrawingML `headEnd`/`tailEnd` arrowheads.
//!   * Embedded raster/SVG images with contain/cover crop math and `cropShape`.
//!   * Native editable tables (`a:tbl`) with sparse row/col span merges,
//!     exact `tcPr` border order (`lnL/lnR/lnT/lnB`), and theme-resolved styles.
//!   * Native editable category charts (column/bar/line/pie/area/doughnut/radar)
//!     with explicit readable text colors, series palette, `invertIfNegative=0`,
//!     negative-bar low category labels, legend, and data labels.
//!   * Speaker notes (`notesSlideN.xml`), PresentationML transitions/morph/timing
//!     via `super::motion::build_deck_plan`, and TrueType `.fntdata` font embedding.

use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

use super::components::expand_page_components;
use super::export_helpers::{sample_smooth_line, sample_svg_path};
use super::motion::{build_deck_motion_plan, MORPH_NAME_PREFIX};
use super::ooxml::{
    atomic_write_bytes, detect_image_ext, probe_image_size, xml_escape, ZipWriter, OOXML_FULL_SCALE,
};
use super::pptd::{
    cell_content, chart_series_palette, element_backdrop_color, readable_text_colors,
    resolve_color, resolve_media, shared_value_max, table_rows, table_style, text_style,
};
use super::render_html::cell_style;
use super::richtext::parse_rich_text;
use crate::common::{py_str_or_empty, RpcError, RpcResult};

const EMU_PER_PT: f64 = 12700.0;

fn emu(v: f64) -> i64 {
    (v * EMU_PER_PT).round() as i64
}

fn f64_val(v: Option<&Value>, default: f64) -> f64 {
    match v {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(default),
        Some(Value::String(s)) => s.trim().parse::<f64>().unwrap_or(default),
        _ => default,
    }
}

fn parse_rgb_alpha(hex_color: &str) -> (String, f64) {
    let raw = hex_color.trim();
    let s = if raw.starts_with('#') { raw } else { "#000000" };
    let (rgb_part, alpha) = if s.len() == 9 {
        let a = u8::from_str_radix(&s[7..9], 16)
            .map(|b| (b as f64) / 255.0)
            .unwrap_or(1.0);
        (&s[1..7], a)
    } else if s.len() == 7 {
        (&s[1..7], 1.0)
    } else {
        ("000000", 1.0)
    };
    if rgb_part.len() == 6 && rgb_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        (rgb_part.to_ascii_uppercase(), alpha)
    } else {
        ("000000".to_string(), alpha)
    }
}

fn solid_fill_xml(hex_color: &str, extra_alpha: f64) -> String {
    let (rgb, a) = parse_rgb_alpha(hex_color);
    let eff = (a * extra_alpha).clamp(0.0, 1.0);
    if eff < 0.999 {
        format!(
            "<a:solidFill><a:srgbClr val=\"{rgb}\"><a:alpha val=\"{}\"/></a:srgbClr></a:solidFill>",
            (eff * OOXML_FULL_SCALE as f64) as i64
        )
    } else {
        format!("<a:solidFill><a:srgbClr val=\"{rgb}\"/></a:solidFill>")
    }
}

fn gradient_fill_xml(fill: &Value, theme: &Value) -> String {
    let mut stops_xml = String::new();
    if let Some(stops) = fill.get("stops").and_then(Value::as_array) {
        for stop in stops {
            if !stop.is_object() {
                continue;
            }
            let pos = f64_val(stop.get("position"), 0.0).clamp(0.0, 1.0);
            let pos_val = (pos * 100000.0) as i64;
            let resolved =
                resolve_color(stop.get("color").unwrap_or(&Value::Null), theme, "#000000");
            let (rgb, alpha) = parse_rgb_alpha(&resolved);
            if alpha < 0.999 {
                stops_xml.push_str(&format!(
                    "<a:gs pos=\"{pos_val}\"><a:srgbClr val=\"{rgb}\"><a:alpha val=\"{}\"/></a:srgbClr></a:gs>",
                    (alpha * 100000.0) as i64
                ));
            } else {
                stops_xml.push_str(&format!(
                    "<a:gs pos=\"{pos_val}\"><a:srgbClr val=\"{rgb}\"/></a:gs>"
                ));
            }
        }
    }
    let dir_xml = if fill.get("gradientType").and_then(Value::as_str) == Some("radial") {
        "<a:path path=\"circle\"><a:fillToRect l=\"50000\" t=\"50000\" r=\"50000\" b=\"50000\"/></a:path>"
            .to_string()
    } else {
        let ang = (f64_val(fill.get("angle"), 0.0) * 60000.0) as i64;
        format!("<a:lin ang=\"{ang}\" scaled=\"1\"/>")
    };
    format!("<a:gradFill><a:gsLst>{stops_xml}</a:gsLst>{dir_xml}</a:gradFill>")
}

fn fill_xml(fill: Option<&Value>, theme: &Value, opacity: f64) -> String {
    let Some(f) = fill.filter(|v| v.is_object()) else {
        return "<a:noFill/>".to_string();
    };
    match f.get("type").and_then(Value::as_str) {
        Some("solid") => {
            let color = resolve_color(f.get("color").unwrap_or(&Value::Null), theme, "#000000");
            solid_fill_xml(&color, opacity)
        }
        Some("gradient") => gradient_fill_xml(f, theme),
        Some("image") => solid_fill_xml("#888888", opacity),
        _ => "<a:noFill/>".to_string(),
    }
}

fn border_ln_xml(border: Option<&Value>, theme: &Value, arrow: Option<&Value>) -> String {
    let mut inner = String::new();
    let mut w_attr = String::new();
    if let Some(b) = border.filter(|v| v.is_object()) {
        let color = resolve_color(b.get("color").unwrap_or(&Value::Null), theme, "#000000");
        let w = emu(f64_val(b.get("width"), 1.0));
        w_attr = format!(" w=\"{w}\"");
        inner.push_str(&solid_fill_xml(&color, 1.0));
        match b.get("style").and_then(Value::as_str) {
            Some("dash") => inner.push_str("<a:prstDash val=\"dash\"/>"),
            Some("dot") => inner.push_str("<a:prstDash val=\"sysDot\"/>"),
            _ => {}
        }
    } else {
        inner.push_str("<a:noFill/>");
    }
    if let Some(arr) = arrow.and_then(Value::as_array) {
        if arr.first().is_some_and(is_truthy) {
            inner.push_str("<a:headEnd type=\"triangle\"/>");
        }
        if arr.get(1).is_some_and(is_truthy) {
            inner.push_str("<a:tailEnd type=\"triangle\"/>");
        }
    }
    format!("<a:ln{w_attr}>{inner}</a:ln>")
}

fn is_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn shadow_xml(shadow: Option<&Value>, theme: &Value) -> String {
    let Some(sh) = shadow.filter(|v| v.is_object()) else {
        return String::new();
    };
    let blur = f64_val(sh.get("blur"), 6.0);
    let (ox, oy) = match sh.get("offset").and_then(Value::as_array) {
        Some(arr) if arr.len() >= 2 => (f64_val(arr.first(), 0.0), f64_val(arr.get(1), 0.0)),
        _ => (0.0, 0.0),
    };
    let dist = ox.hypot(oy);
    let deg = oy.atan2(ox).to_degrees();
    let dir = ((deg * 60000.0) as i64).rem_euclid(21600000);
    let resolved = resolve_color(sh.get("color").unwrap_or(&Value::Null), theme, "#00000040");
    let (rgb, alpha) = parse_rgb_alpha(&resolved);
    let alpha_val = (alpha * 100000.0) as i64;
    format!(
        "<a:effectLst><a:outerShdw blurRad=\"{}\" dist=\"{}\" dir=\"{dir}\">\
         <a:srgbClr val=\"{rgb}\"><a:alpha val=\"{alpha_val}\"/></a:srgbClr>\
         </a:outerShdw></a:effectLst>",
        emu(blur),
        emu(dist)
    )
}

fn resolve_font_family(raw: &str, font_map: &HashMap<String, String>) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return font_map
            .get("")
            .cloned()
            .unwrap_or_else(|| "MiSans".to_string());
    }
    font_map
        .get(trimmed)
        .cloned()
        .unwrap_or_else(|| trimmed.to_string())
}

fn raw_family_from_val(v: Option<&Value>) -> String {
    match v {
        Some(Value::Object(m)) => m
            .get("ea")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                m.get("latin")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("")
            .to_string(),
        Some(Value::String(s)) => s.clone(),
        _ => String::new(),
    }
}

fn prst_shape_name(name: &str) -> &'static str {
    match name {
        "rect" => "rect",
        "roundRect" => "roundRect",
        "ellipse" => "ellipse",
        "triangle" => "triangle",
        "diamond" => "diamond",
        "homePlate" => "homePlate",
        "chevron" => "chevron",
        "donut" => "donut",
        "star5" => "star5",
        "rightArrow" => "rightArrow",
        "leftArrow" => "leftArrow",
        "upArrow" => "upArrow",
        "downArrow" => "downArrow",
        "leftRightArrow" => "leftRightArrow",
        "pentagon" => "pentagon",
        "hexagon" => "hexagon",
        "parallelogram" => "parallelogram",
        "trapezoid" => "trapezoid",
        "cross" => "plus",
        "heart" => "heart",
        "lightningBolt" => "lightningBolt",
        "cloud" => "cloud",
        "bracketPair" => "bracketPair",
        "bracePair" => "bracePair",
        "round1Rect" => "round1Rect",
        "round2SameRect" => "round2SameRect",
        "wedgeRectCallout" => "wedgeRectCallout",
        _ => "rect",
    }
}

fn bounds_from_el(el: &Value) -> Result<[f64; 4], String> {
    let arr = el
        .get("bounds")
        .and_then(Value::as_array)
        .ok_or_else(|| "element missing bounds".to_string())?;
    if arr.len() < 4 {
        return Err("element bounds must have 4 numbers".to_string());
    }
    Ok([
        f64_val(arr.first(), 0.0),
        f64_val(arr.get(1), 0.0),
        f64_val(arr.get(2), 0.0),
        f64_val(arr.get(3), 0.0),
    ])
}

fn rot_attr(el: &Value) -> String {
    let r = f64_val(el.get("rotation"), 0.0);
    if r.abs() > 1e-6 {
        let deg60k = (r * 60000.0).round() as i64;
        format!(" rot=\"{deg60k}\"")
    } else {
        String::new()
    }
}

struct SlideRelAlloc {
    next_id: usize,
    rels: Vec<(String, String, String, bool)>, // (rId, type_uri, target, external)
}

impl SlideRelAlloc {
    fn new(layout_target: &str) -> Self {
        Self {
            next_id: 2,
            rels: vec![(
                "rId1".to_string(),
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout"
                    .to_string(),
                layout_target.to_string(),
                false,
            )],
        }
    }

    fn add(&mut self, rel_type: &str, target: &str, external: bool) -> String {
        let rid = format!("rId{}", self.next_id);
        self.next_id += 1;
        self.rels.push((
            rid.clone(),
            rel_type.to_string(),
            target.to_string(),
            external,
        ));
        rid
    }

    fn to_xml(&self) -> String {
        let mut items = String::new();
        for (id, ty, target, external) in &self.rels {
            let mode = if *external {
                " TargetMode=\"External\""
            } else {
                ""
            };
            items.push_str(&format!(
                "<Relationship Id=\"{id}\" Type=\"{ty}\" Target=\"{}\"{mode}/>",
                xml_escape(target)
            ));
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
             <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
             {items}</Relationships>"
        )
    }
}

/// Build `<p:txBody>` (for shapes/textboxes) or `<a:txBody>` (for table cells),
/// returning `(xml, visible_paragraph_indices)`.
fn build_tx_body(
    tag_name: &str,
    content: &Value,
    theme: &Value,
    font_map: &HashMap<String, String>,
    slide_rels: &mut SlideRelAlloc,
) -> (String, Vec<i64>) {
    let st = text_style(content, theme);
    let raw_text = py_str_or_empty(content.get("text"));
    let paragraphs = parse_rich_text(&Value::String(raw_text), theme);

    let wrap = content.get("wrap").and_then(Value::as_bool).unwrap_or(true);
    let wrap_attr = if wrap { "square" } else { "none" };

    let fit = content
        .get("fit")
        .and_then(Value::as_str)
        .unwrap_or("none")
        .trim()
        .to_ascii_lowercase();
    let autofit_xml = match fit.as_str() {
        "resize" => "<a:spAutoFit/>".to_string(),
        "shrink" => format!("<a:normAutofit fontScale=\"{OOXML_FULL_SCALE}\"/>"),
        _ => "<a:noAutofit/>".to_string(),
    };

    let (halign, valign) = match content.get("align").and_then(Value::as_array) {
        Some(arr) => (
            arr.first()
                .and_then(Value::as_str)
                .unwrap_or("left")
                .to_string(),
            arr.get(1)
                .and_then(Value::as_str)
                .unwrap_or("top")
                .to_string(),
        ),
        None => ("left".to_string(), "top".to_string()),
    };
    let anchor = match valign.as_str() {
        "middle" => "ctr",
        "bottom" => "b",
        _ => "t",
    };

    let st_font_size = f64_val(st.get("fontSize"), 18.0);
    let st_bold = st.get("bold").and_then(Value::as_bool).unwrap_or(false);
    let st_italic = st.get("italic").and_then(Value::as_bool).unwrap_or(false);
    let st_color = st
        .get("color")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("#000000");
    let st_fam_raw = raw_family_from_val(st.get("fontFamily"));
    let st_lh_px = f64_val(st.get("lineHeightPx"), 0.0);
    let st_lh = f64_val(st.get("lineHeight"), 1.0);
    let st_mt = f64_val(st.get("marginTop"), 0.0);
    let st_ls = f64_val(st.get("letterSpacing"), 0.0);

    let mut paras_xml = String::new();
    let mut visible_paras = Vec::new();

    if paragraphs.is_empty() {
        let algn_attr = align_xml_attr(&halign);
        let lh_px = if st_lh_px > 0.0 {
            st_lh_px
        } else {
            st_lh * st_font_size
        };
        let spc_pts = (lh_px * 100.0).round() as i64;
        let mt_pts = (st_mt * 100.0).round() as i64;
        paras_xml.push_str(&format!(
            "<a:p><a:pPr{algn_attr}><a:lnSpc><a:spcPts val=\"{spc_pts}\"/></a:lnSpc>\
             <a:spcBef><a:spcPts val=\"{mt_pts}\"/></a:spcBef>\
             <a:spcAft><a:spcPts val=\"0\"/></a:spcAft></a:pPr>\
             <a:endParaRPr lang=\"zh-CN\"/></a:p>"
        ));
    } else {
        for (pi, para) in paragraphs.iter().enumerate() {
            let pa = if !para.align.is_empty() {
                para.align.as_str()
            } else {
                halign.as_str()
            };
            let algn_attr = align_xml_attr(pa);
            let mut lh_px = if para.line_height_px > 0.0 {
                para.line_height_px
            } else {
                st_lh_px
            };
            if lh_px <= 0.0 {
                let lh = if para.line_height > 0.0 {
                    para.line_height
                } else if st_lh > 0.0 {
                    st_lh
                } else {
                    1.0
                };
                let max_sz = para
                    .runs
                    .iter()
                    .map(|r| {
                        if r.font_size > 0.0 {
                            r.font_size
                        } else {
                            st_font_size
                        }
                    })
                    .fold(0.0f64, f64::max);
                let eff_sz = if max_sz > 0.0 { max_sz } else { st_font_size };
                lh_px = lh * eff_sz;
            }
            let spc_pts = (lh_px * 100.0).round() as i64;
            let mt = if para.margin_top > 0.0 {
                para.margin_top
            } else {
                st_mt
            };
            let mt_pts = (mt * 100.0).round() as i64;

            let prefix = if para.list_kind == "ol" {
                format!("{}. ", para.list_index)
            } else if !para.list_kind.is_empty() {
                "• ".to_string()
            } else {
                String::new()
            };

            let mut runs_xml = String::new();
            let mut para_visible = String::new();
            for (ri, run) in para.runs.iter().enumerate() {
                let full_text = if ri == 0 && !prefix.is_empty() {
                    format!("{prefix}{}", run.text)
                } else {
                    run.text.clone()
                };
                para_visible.push_str(&full_text);

                let sz = if run.font_size > 0.0 {
                    run.font_size
                } else {
                    st_font_size
                };
                let sz_val = (sz * 100.0).round() as i64;
                let bold = run.bold || st_bold;
                let italic = run.italic || st_italic;
                let color_raw = if !run.color.is_empty() {
                    run.color.as_str()
                } else {
                    st_color
                };
                let color_resolved =
                    resolve_color(&Value::String(color_raw.to_string()), theme, color_raw);
                let (rgb, _alpha) = parse_rgb_alpha(&color_resolved);
                let fam_raw = if !run.font_family.is_empty() {
                    run.font_family.as_str()
                } else {
                    st_fam_raw.as_str()
                };
                let fam = xml_escape(&resolve_font_family(fam_raw, font_map));

                let mut rpr_attrs = format!(" lang=\"zh-CN\" sz=\"{sz_val}\"");
                if bold {
                    rpr_attrs.push_str(" b=\"1\"");
                }
                if italic {
                    rpr_attrs.push_str(" i=\"1\"");
                }
                if run.underline {
                    rpr_attrs.push_str(" u=\"sng\"");
                }
                if st_ls.abs() > 1e-6 {
                    rpr_attrs.push_str(&format!(" spc=\"{}\"", (st_ls * 100.0) as i64));
                }
                if run.sup {
                    rpr_attrs.push_str(" baseline=\"30000\"");
                } else if run.sub {
                    rpr_attrs.push_str(" baseline=\"-25000\"");
                }

                let hlink_xml = if !run.link.is_empty() {
                    let rid = slide_rels.add(
                        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink",
                        &run.link,
                        true,
                    );
                    format!("<a:hlinkClick r:id=\"{rid}\"/>")
                } else {
                    String::new()
                };

                let rpr = format!(
                    "<a:rPr{rpr_attrs}><a:solidFill><a:srgbClr val=\"{rgb}\"/></a:solidFill>\
                     <a:latin typeface=\"{fam}\"/><a:ea typeface=\"{fam}\"/><a:cs typeface=\"{fam}\"/>\
                     {hlink_xml}</a:rPr>"
                );

                let pieces: Vec<&str> = full_text.split('\n').collect();
                for (piece_idx, piece) in pieces.iter().enumerate() {
                    if !piece.is_empty() || pieces.len() == 1 {
                        runs_xml
                            .push_str(&format!("<a:r>{rpr}<a:t>{}</a:t></a:r>", xml_escape(piece)));
                    }
                    if piece_idx + 1 < pieces.len() {
                        runs_xml.push_str(&format!("<a:br>{rpr}</a:br>"));
                    }
                }
            }
            if !para_visible.trim().is_empty() {
                visible_paras.push(pi as i64);
            }
            paras_xml.push_str(&format!(
                "<a:p><a:pPr{algn_attr}><a:lnSpc><a:spcPts val=\"{spc_pts}\"/></a:lnSpc>\
                 <a:spcBef><a:spcPts val=\"{mt_pts}\"/></a:spcBef>\
                 <a:spcAft><a:spcPts val=\"0\"/></a:spcAft></a:pPr>{runs_xml}</a:p>"
            ));
        }
    }

    let xml = format!(
        "<{tag_name}><a:bodyPr wrap=\"{wrap_attr}\" lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\" \
         anchor=\"{anchor}\">{autofit_xml}</a:bodyPr><a:lstStyle/>{paras_xml}</{tag_name}>"
    );
    (xml, visible_paras)
}

fn align_xml_attr(algn: &str) -> &'static str {
    match algn {
        "left" => " algn=\"l\"",
        "center" => " algn=\"ctr\"",
        "right" => " algn=\"r\"",
        "justify" => " algn=\"just\"",
        _ => "",
    }
}

struct EmittedShape {
    element_id: String,
    spid: i64,
    is_sp: bool,
    paragraphs: Vec<i64>,
    xml: String,
    name_placeholder: String,
    base_name: String,
}

fn build_freeform_sp(
    spid: i64,
    name_token: &str,
    points_pt: &[(f64, f64)],
    close: bool,
    el: &Value,
    theme: &Value,
) -> Result<String, String> {
    if points_pt.len() < 2 {
        return Err("freeform requires at least two points".to_string());
    }
    let min_x = points_pt.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let min_y = points_pt.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_x = points_pt
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_y = points_pt
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);
    let w_pt = (max_x - min_x).max(0.01);
    let h_pt = (max_y - min_y).max(0.01);
    let x_emu = emu(min_x);
    let y_emu = emu(min_y);
    let w_emu = emu(w_pt).max(1);
    let h_emu = emu(h_pt).max(1);

    let mut path_cmds = String::new();
    for (idx, &(px, py)) in points_pt.iter().enumerate() {
        let rx = emu(px - min_x);
        let ry = emu(py - min_y);
        if idx == 0 {
            path_cmds.push_str(&format!(
                "<a:moveTo><a:pt x=\"{rx}\" y=\"{ry}\"/></a:moveTo>"
            ));
        } else {
            path_cmds.push_str(&format!("<a:lnTo><a:pt x=\"{rx}\" y=\"{ry}\"/></a:lnTo>"));
        }
    }
    if close {
        path_cmds.push_str("<a:close/>");
    }
    let fill = if close {
        fill_xml(el.get("fill"), theme, 1.0)
    } else {
        "<a:noFill/>".to_string()
    };
    let ln = border_ln_xml(el.get("border"), theme, el.get("arrow"));
    let shd = shadow_xml(el.get("shadow"), theme);
    Ok(format!(
        "<p:sp><p:nvSpPr><p:cNvPr id=\"{spid}\" name=\"{name_token}\"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>\
         <p:spPr><a:xfrm><a:off x=\"{x_emu}\" y=\"{y_emu}\"/><a:ext cx=\"{w_emu}\" cy=\"{h_emu}\"/></a:xfrm>\
         <a:custGeom><a:avLst/><a:gdLst/><a:ahLst/><a:cxnLst/><a:rect l=\"l\" t=\"t\" r=\"r\" b=\"b\"/>\
         <a:pathLst><a:path w=\"{w_emu}\" h=\"{h_emu}\">{path_cmds}</a:path></a:pathLst></a:custGeom>\
         {fill}{ln}{shd}</p:spPr></p:sp>"
    ))
}

struct MediaRegistry {
    next_id: usize,
    by_path: HashMap<String, String>, // abs_path -> "ppt/media/imageN.ext"
    parts: Vec<(String, Vec<u8>)>,    // ("ppt/media/imageN.ext", bytes)
    extensions: BTreeSet<String>,     // extensions needing Content_Types Default
    sizes: HashMap<String, (u32, u32)>, // abs_path -> (w, h)
}

impl MediaRegistry {
    fn new() -> Self {
        Self {
            next_id: 1,
            by_path: HashMap::new(),
            parts: Vec::new(),
            extensions: BTreeSet::new(),
            sizes: HashMap::new(),
        }
    }

    fn register(&mut self, abs_path: &str) -> Result<(String, (u32, u32)), String> {
        if let Some(part) = self.by_path.get(abs_path) {
            let sz = self.sizes.get(abs_path).copied().unwrap_or((0, 0));
            return Ok((part.clone(), sz));
        }
        let bytes =
            std::fs::read(abs_path).map_err(|e| format!("cannot read image {abs_path}: {e}"))?;
        if bytes.is_empty() {
            return Err(format!("empty image file: {abs_path}"));
        }
        let ext = detect_image_ext(abs_path, &bytes);
        let ext_no_dot = ext.trim_start_matches('.');
        let part = format!("ppt/media/image{}.{ext_no_dot}", self.next_id);
        self.next_id += 1;
        let sz = probe_image_size(&bytes).unwrap_or((0, 0));
        self.extensions.insert(ext_no_dot.to_string());
        self.by_path.insert(abs_path.to_string(), part.clone());
        self.sizes.insert(abs_path.to_string(), sz);
        self.parts.push((part.clone(), bytes));
        Ok((part, sz))
    }
}

fn build_picture_xml(
    spid: i64,
    name_token: &str,
    el: &Value,
    src_path: &str,
    media_reg: &mut MediaRegistry,
    slide_rels: &mut SlideRelAlloc,
) -> Result<String, String> {
    let [x, y, w, h] = bounds_from_el(el)?;
    let (media_part, (iw_u, ih_u)) = media_reg.register(src_path)?;
    let rel_target = format!("../{}", media_part.trim_start_matches("ppt/"));
    let rid = slide_rels.add(
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image",
        &rel_target,
        false,
    );

    let fit = el
        .get("fit")
        .and_then(|v| v.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("cover");
    let crop = el.get("crop");
    let mut cl = f64_val(crop.and_then(|c| c.get("left")), 0.0);
    let mut cr = f64_val(crop.and_then(|c| c.get("right")), 0.0);
    let mut ct = f64_val(crop.and_then(|c| c.get("top")), 0.0);
    let mut cb = f64_val(crop.and_then(|c| c.get("bottom")), 0.0);

    let iw = iw_u as f64;
    let ih = ih_u as f64;
    let (mut px, mut py, mut pw, mut ph) = (x, y, w, h);

    if fit == "contain" {
        let rw = iw * (1.0 - cl - cr);
        let rh = ih * (1.0 - ct - cb);
        if iw > 0.0 && ih > 0.0 && rw > 0.0 && rh > 0.0 {
            let scale = (w / rw).min(h / rh);
            pw = rw * scale;
            ph = rh * scale;
            px = x + (w - pw) / 2.0;
            py = y + (h - ph) / 2.0;
        }
    } else if fit == "cover"
        && iw > 0.0
        && ih > 0.0
        && (1.0 - cl - cr) > 0.0
        && (1.0 - ct - cb) > 0.0
        && h > 0.0
    {
        let region_w = iw * (1.0 - cl - cr);
        let region_h = ih * (1.0 - ct - cb);
        let target = w / h;
        let region = region_w / region_h;
        if region > target {
            let keep_w_frac = region_h * target / iw;
            let extra = (1.0 - cl - cr) - keep_w_frac;
            cl += extra / 2.0;
            cr += extra / 2.0;
        } else {
            let keep_h_frac = region_w / target / ih;
            let extra = (1.0 - ct - cb) - keep_h_frac;
            ct += extra / 2.0;
            cb += extra / 2.0;
        }
    }

    // Keep the existing contain/cover clamp. A stretched crop can use the
    // full precision of srcRect, down to one visible DrawingML unit.
    let max_inset = if fit == "fill" { 1.0 } else { 0.99 };
    let [l, t, r, b] = [cl, ct, cr, cb]
        .map(|side| (side.clamp(0.0, max_inset) * OOXML_FULL_SCALE as f64).round() as i64);
    let empty_region = l + r >= OOXML_FULL_SCALE || t + b >= OOXML_FULL_SCALE;
    let src_rect_xml = if [l, t, r, b] == [0; 4] || (fit == "fill" && empty_region) {
        String::new()
    } else {
        format!("<a:srcRect l=\"{l}\" t=\"{t}\" r=\"{r}\" b=\"{b}\"/>")
    };

    let cs = el.get("cropShape");
    let cs_name = cs
        .and_then(|v| v.get("shapeName"))
        .and_then(Value::as_str)
        .unwrap_or("rect");
    let prst = match cs_name {
        "roundRect" => "roundRect",
        "ellipse" => "ellipse",
        "triangle" => "triangle",
        "diamond" => "diamond",
        _ => "rect",
    };
    let mut av_lst = String::new();
    if prst != "rect" {
        if let Some(adjs) = cs
            .and_then(|v| v.get("adjustments"))
            .and_then(Value::as_array)
        {
            for (i, adj) in adjs.iter().enumerate() {
                let val = f64_val(Some(adj), 0.0) as i64;
                av_lst.push_str(&format!("<a:gd name=\"adj{}\" fmla=\"val {val}\"/>", i + 1));
            }
        }
    }
    let rot = rot_attr(el);
    Ok(format!(
        "<p:pic><p:nvPicPr><p:cNvPr id=\"{spid}\" name=\"{name_token}\"/>\
         <p:cNvPicPr><a:picLocks noChangeAspect=\"1\"/></p:cNvPicPr><p:nvPr/></p:nvPicPr>\
         <p:blipFill><a:blip r:embed=\"{rid}\"/>{src_rect_xml}\
         <a:stretch><a:fillRect/></a:stretch></p:blipFill>\
         <p:spPr><a:xfrm{rot}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm>\
         <a:prstGeom prst=\"{prst}\"><a:avLst>{av_lst}</a:avLst></a:prstGeom></p:spPr></p:pic>",
        emu(px),
        emu(py),
        emu(pw),
        emu(ph)
    ))
}

fn build_table_xml(
    spid: i64,
    name_token: &str,
    el: &Value,
    theme: &Value,
    font_map: &HashMap<String, String>,
    slide_rels: &mut SlideRelAlloc,
) -> Result<String, String> {
    let [x, y, w, h] = bounds_from_el(el)?;
    let rows = table_rows(el);
    let n_rows = rows.len();
    let n_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    if n_rows == 0 || n_cols == 0 {
        return Err("native table has no cells".to_string());
    }

    let mut grid: Vec<Vec<Option<Value>>> = vec![vec![None; n_cols]; n_rows];
    let mut covered: HashSet<(usize, usize)> = HashSet::new();
    let mut h_merged: HashSet<(usize, usize)> = HashSet::new();
    let mut v_merged: HashSet<(usize, usize)> = HashSet::new();

    for (ri, row) in rows.iter().enumerate() {
        let mut ci = 0usize;
        for cell in row {
            while covered.contains(&(ri, ci)) {
                ci += 1;
            }
            if ci >= n_cols {
                break;
            }
            let rs = cell
                .get("rowSpan")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            let cs = cell
                .get("colSpan")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            grid[ri][ci] = Some(cell.clone());
            for dr in 0..rs {
                for dc in 0..cs {
                    if (dr != 0 || dc != 0) && ri + dr < n_rows && ci + dc < n_cols {
                        covered.insert((ri + dr, ci + dc));
                        if dc > 0 {
                            h_merged.insert((ri + dr, ci + dc));
                        }
                        if dr > 0 {
                            v_merged.insert((ri + dr, ci + dc));
                        }
                    }
                }
            }
            ci += cs;
        }
    }

    let cw: Vec<f64> = match el.get("columnWidths").and_then(Value::as_array) {
        Some(arr) if arr.len() >= n_cols => arr
            .iter()
            .take(n_cols)
            .map(|v| f64_val(Some(v), 1.0 / (n_cols as f64)))
            .collect(),
        _ => vec![1.0 / (n_cols as f64); n_cols],
    };
    let rh: Vec<f64> = match el.get("rowHeights").and_then(Value::as_array) {
        Some(arr) if arr.len() >= n_rows => arr
            .iter()
            .take(n_rows)
            .map(|v| f64_val(Some(v), 1.0 / (n_rows as f64)))
            .collect(),
        _ => vec![1.0 / (n_rows as f64); n_rows],
    };

    let mut grid_cols_xml = String::new();
    for width_frac in &cw {
        grid_cols_xml.push_str(&format!("<a:gridCol w=\"{}\"/>", emu(w * width_frac)));
    }

    let tstyle = table_style(el.get("style").unwrap_or(&Value::Null), theme);
    let mut trs_xml = String::new();
    for ri in 0..n_rows {
        let mut tcs_xml = String::new();
        for (ci, cell_slot) in grid[ri].iter().enumerate() {
            if covered.contains(&(ri, ci)) && cell_slot.is_none() {
                let mut attrs = String::new();
                if h_merged.contains(&(ri, ci)) {
                    attrs.push_str(" hMerge=\"1\"");
                }
                if v_merged.contains(&(ri, ci)) {
                    attrs.push_str(" vMerge=\"1\"");
                }
                tcs_xml.push_str(&format!(
                    "<a:tc{attrs}><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>"
                ));
                continue;
            }
            let cell_data = cell_slot.clone().unwrap_or_else(|| json!({}));
            let rs = cell_data
                .get("rowSpan")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            let cs = cell_data
                .get("colSpan")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1) as usize;
            let mut tc_attrs = String::new();
            if rs > 1 {
                tc_attrs.push_str(&format!(" rowSpan=\"{rs}\""));
            }
            if cs > 1 {
                tc_attrs.push_str(&format!(" gridSpan=\"{cs}\""));
            }

            let st = cell_style(&cell_data, ri, ci, n_rows, n_cols, &tstyle, theme);
            let cc = cell_content(&cell_data);
            let mut content_map = Map::new();
            content_map.insert(
                "text".to_string(),
                Value::String(py_str_or_empty(cc.get("text"))),
            );
            let align_val = cc
                .get("align")
                .filter(|v| !v.is_null())
                .or_else(|| st.get("align").filter(|v| !v.is_null()))
                .cloned()
                .unwrap_or_else(|| json!(["center", "middle"]));
            content_map.insert("align".to_string(), align_val.clone());
            if let Some(fit_v) = cc.get("fit").filter(|v| !v.is_null()) {
                content_map.insert("fit".to_string(), fit_v.clone());
            }
            content_map.insert("wrap".to_string(), json!(true));
            for key in [
                "color",
                "fontSize",
                "fontFamily",
                "bold",
                "italic",
                "lineHeight",
                "letterSpacing",
            ] {
                if let Some(v) = st.get(key) {
                    content_map.insert(key.to_string(), v.clone());
                }
            }
            let (tx_xml, _) = build_tx_body(
                "a:txBody",
                &Value::Object(content_map),
                theme,
                font_map,
                slide_rels,
            );

            // Cell borders (lnL, lnR, lnT, lnB MUST come first inside tcPr)
            let default_border = json!({"style": "solid", "width": 1, "color": "$hairline"});
            let border = match st.get("border") {
                Some(Value::Null) | None => Some(&default_border),
                Some(v) if v.is_object() => Some(v),
                _ => None,
            };
            let mut tc_pr_inner = String::new();
            if let Some(b) = border {
                let b_color =
                    resolve_color(b.get("color").unwrap_or(&Value::Null), theme, "#000000");
                let b_w = emu(f64_val(b.get("width"), 1.0));
                let fill_s = solid_fill_xml(&b_color, 1.0);
                let dash_s = match b.get("style").and_then(Value::as_str) {
                    Some("dash") => "<a:prstDash val=\"dash\"/>",
                    Some("dot") => "<a:prstDash val=\"sysDot\"/>",
                    _ => "",
                };
                for ln_tag in ["a:lnL", "a:lnR", "a:lnT", "a:lnB"] {
                    tc_pr_inner.push_str(&format!(
                        "<{ln_tag} w=\"{b_w}\" cap=\"flat\">{fill_s}{dash_s}</{ln_tag}>"
                    ));
                }
            }
            // Cell fill
            let fill_s = match st.get("fill") {
                Some(f) if f.get("type").and_then(Value::as_str) == Some("solid") => {
                    let c = resolve_color(f.get("color").unwrap_or(&Value::Null), theme, "#000000");
                    solid_fill_xml(&c, 1.0)
                }
                _ => "<a:noFill/>".to_string(),
            };
            tc_pr_inner.push_str(&fill_s);
            let valign = align_val
                .as_array()
                .and_then(|a| a.get(1))
                .and_then(Value::as_str)
                .unwrap_or("middle");
            let anchor = match valign {
                "top" => "t",
                "bottom" => "b",
                _ => "ctr",
            };
            tcs_xml.push_str(&format!(
                "<a:tc{tc_attrs}>{tx_xml}<a:tcPr anchor=\"{anchor}\" marL=\"0\" marR=\"0\" marT=\"0\" marB=\"0\">{tc_pr_inner}</a:tcPr></a:tc>"
            ));
        }
        trs_xml.push_str(&format!("<a:tr h=\"{}\">{tcs_xml}</a:tr>", emu(h * rh[ri])));
    }

    Ok(format!(
        "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{spid}\" name=\"{name_token}\"/>\
         <p:cNvGraphicFramePr><a:graphicFrameLocks noGrp=\"1\"/></p:cNvGraphicFramePr><p:nvPr/></p:nvGraphicFramePr>\
         <p:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></p:xfrm>\
         <a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/table\">\
         <a:tbl><a:tblPr firstRow=\"0\" bandRow=\"0\"/><a:tblGrid>{grid_cols_xml}</a:tblGrid>{trs_xml}</a:tbl>\
         </a:graphicData></a:graphic></p:graphicFrame>",
        emu(x),
        emu(y),
        emu(w),
        emu(h)
    ))
}

fn chart_tx_pr(
    size_pt: Option<f64>,
    rgb: &str,
    font: Option<&str>,
    bold_italic_false: bool,
) -> String {
    let mut attrs = String::new();
    if let Some(sz) = size_pt {
        attrs.push_str(&format!(" sz=\"{}\"", (sz * 100.0).round() as i64));
    }
    if bold_italic_false {
        attrs.push_str(" b=\"0\" i=\"0\"");
    }
    let fonts_xml = if let Some(fam) = font {
        let f = xml_escape(fam);
        format!("<a:latin typeface=\"{f}\"/><a:ea typeface=\"{f}\"/><a:cs typeface=\"{f}\"/>")
    } else {
        String::new()
    };
    format!(
        "<c:txPr><a:bodyPr/><a:lstStyle/><a:p><a:pPr><a:defRPr{attrs}>\
         <a:solidFill><a:srgbClr val=\"{rgb}\"/></a:solidFill>{fonts_xml}\
         </a:defRPr></a:pPr><a:endParaRPr lang=\"zh-CN\"/></a:p></c:txPr>"
    )
}

fn build_chart_xml(
    el: &Value,
    theme: &Value,
    backdrop: &str,
    shared_peak: Option<f64>,
    chart_font: &str,
) -> Result<String, String> {
    let [_, _, _, h] = bounds_from_el(el)?;
    let ctype = el
        .get("chartType")
        .and_then(Value::as_str)
        .unwrap_or("column");
    let data = el.get("data").unwrap_or(&Value::Null);
    let cats: Vec<String> = data
        .get("categories")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().map(|v| py_str_or_empty(Some(v))).collect())
        .unwrap_or_default();
    let series: Vec<&Value> = data
        .get("series")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter(|s| s.is_object()).collect())
        .unwrap_or_default();
    if cats.is_empty() || series.is_empty() {
        return Err("native chart has no categories or series".to_string());
    }
    let opts = el.get("options").unwrap_or(&Value::Null);
    let (text_col, muted_col) = readable_text_colors(theme, backdrop);
    let (text_rgb, _) = parse_rgb_alpha(&text_col);
    let (muted_rgb, _) = parse_rgb_alpha(&muted_col);
    let hairline = resolve_color(&Value::String("$hairline".to_string()), theme, "#D8D5CE");
    let (hairline_rgb, _) = parse_rgb_alpha(&hairline);
    let pal = chart_series_palette(theme, backdrop);

    let mut cat_pts = String::new();
    for (ci, cat) in cats.iter().enumerate() {
        cat_pts.push_str(&format!(
            "<c:pt idx=\"{ci}\"><c:v>{}</c:v></c:pt>",
            xml_escape(cat)
        ));
    }
    let cat_xml = format!(
        "<c:cat><c:strLit><c:ptCount val=\"{}\"/>{cat_pts}</c:strLit></c:cat>",
        cats.len()
    );

    let has_negative = series.iter().any(|s| {
        s.get("values")
            .and_then(Value::as_array)
            .is_some_and(|vals| vals.iter().any(|v| f64_val(Some(v), 0.0) < 0.0))
    });

    let is_pie_like = matches!(ctype, "pie" | "doughnut");
    let supports_invert = matches!(ctype, "column" | "bar" | "area");

    let mut ser_xml = String::new();
    for (si, ser) in series.iter().enumerate() {
        let sname = py_str_or_empty(ser.get("name"));
        let color_hex = match ser.get("color").filter(|v| !v.is_null()) {
            Some(c) => resolve_color(c, theme, "#16283C"),
            None => pal[si % pal.len().max(1)].clone(),
        };
        let (ser_rgb, _) = parse_rgb_alpha(&color_hex);

        let vals = ser
            .get("values")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut val_pts = String::new();
        for (vi, v) in vals.iter().enumerate() {
            let num = f64_val(Some(v), 0.0);
            val_pts.push_str(&format!("<c:pt idx=\"{vi}\"><c:v>{num}</c:v></c:pt>"));
        }
        let invert_xml = if supports_invert {
            "<c:invertIfNegative val=\"0\"/>"
        } else {
            ""
        };
        let sp_pr = format!(
            "<c:spPr><a:solidFill><a:srgbClr val=\"{ser_rgb}\"/></a:solidFill>\
             <a:ln><a:solidFill><a:srgbClr val=\"{ser_rgb}\"/></a:solidFill></a:ln></c:spPr>"
        );
        ser_xml.push_str(&format!(
            "<c:ser><c:idx val=\"{si}\"/><c:order val=\"{si}\"/>\
             <c:tx><c:v>{}</c:v></c:tx>{sp_pr}{invert_xml}{cat_xml}\
             <c:val><c:numLit><c:formatCode>General</c:formatCode><c:ptCount val=\"{}\"/>{val_pts}</c:numLit></c:val>\
             </c:ser>",
            xml_escape(&sname),
            vals.len()
        ));
    }

    let dlbls_xml = if opts.get("dataLabels").is_some_and(is_truthy) {
        let d_sz = (h * 0.036).max(9.0);
        let tx_pr = chart_tx_pr(Some(d_sz), &text_rgb, None, false);
        format!(
            "<c:dLbls>{tx_pr}<c:showLegendKey val=\"0\"/><c:showVal val=\"1\"/>\
             <c:showCatName val=\"0\"/><c:showSerName val=\"0\"/><c:showPercent val=\"0\"/>\
             <c:showBubbleSize val=\"0\"/></c:dLbls>"
        )
    } else {
        String::new()
    };

    const CAT_AX_ID: i64 = 1001;
    const VAL_AX_ID: i64 = 1002;
    let ax_ids = format!("<c:axId val=\"{CAT_AX_ID}\"/><c:axId val=\"{VAL_AX_ID}\"/>");

    let plot_chart_xml = match ctype {
        "bar" => format!(
            "<c:barChart><c:barDir val=\"bar\"/><c:grouping val=\"clustered\"/>\
             <c:varyColors val=\"0\"/>{ser_xml}{dlbls_xml}{ax_ids}</c:barChart>"
        ),
        "line" => format!(
            "<c:lineChart><c:grouping val=\"standard\"/><c:varyColors val=\"0\"/>\
             {ser_xml}{dlbls_xml}{ax_ids}</c:lineChart>"
        ),
        "area" => format!(
            "<c:areaChart><c:grouping val=\"standard\"/><c:varyColors val=\"0\"/>\
             {ser_xml}{dlbls_xml}{ax_ids}</c:areaChart>"
        ),
        "pie" => format!("<c:pieChart><c:varyColors val=\"1\"/>{ser_xml}{dlbls_xml}</c:pieChart>"),
        "doughnut" => format!(
            "<c:doughnutChart><c:varyColors val=\"1\"/>{ser_xml}{dlbls_xml}\
             <c:holeSize val=\"50\"/></c:doughnutChart>"
        ),
        "radar" => format!(
            "<c:radarChart><c:radarStyle val=\"marker\"/><c:varyColors val=\"0\"/>\
             {ser_xml}{dlbls_xml}{ax_ids}</c:radarChart>"
        ),
        _ => format!(
            "<c:barChart><c:barDir val=\"col\"/><c:grouping val=\"clustered\"/>\
             <c:varyColors val=\"0\"/>{ser_xml}{dlbls_xml}{ax_ids}</c:barChart>"
        ),
    };

    let axes_xml = if is_pie_like {
        String::new()
    } else {
        let tick_sz = (h * 0.04).max(9.0);
        let ax_tx_pr = chart_tx_pr(Some(tick_sz), &muted_rgb, None, false);
        let ax_sp_pr = format!(
            "<c:spPr><a:ln><a:solidFill><a:srgbClr val=\"{hairline_rgb}\"/></a:solidFill></a:ln></c:spPr>"
        );
        let (cat_pos, val_pos) = if ctype == "bar" {
            ("l", "b")
        } else {
            ("b", "l")
        };
        let cat_tick_pos = if has_negative { "low" } else { "nextTo" };
        let val_scaling = match shared_peak {
            Some(pk) if pk > 0.0 => format!(
                "<c:scaling><c:orientation val=\"minMax\"/><c:max val=\"{}\"/><c:min val=\"0\"/></c:scaling>",
                pk * 1.12
            ),
            _ => "<c:scaling><c:orientation val=\"minMax\"/></c:scaling>".to_string(),
        };
        format!(
            "<c:catAx><c:axId val=\"{CAT_AX_ID}\"/><c:scaling><c:orientation val=\"minMax\"/></c:scaling>\
             <c:delete val=\"0\"/><c:axPos val=\"{cat_pos}\"/><c:majorTickMark val=\"out\"/>\
             <c:minorTickMark val=\"none\"/><c:tickLblPos val=\"{cat_tick_pos}\"/>\
             {ax_sp_pr}{ax_tx_pr}<c:crossAx val=\"{VAL_AX_ID}\"/><c:crosses val=\"autoZero\"/>\
             <c:auto val=\"1\"/><c:lblAlgn val=\"ctr\"/><c:lblOffset val=\"100\"/></c:catAx>\
             <c:valAx><c:axId val=\"{VAL_AX_ID}\"/>{val_scaling}\
             <c:delete val=\"0\"/><c:axPos val=\"{val_pos}\"/><c:majorTickMark val=\"out\"/>\
             <c:minorTickMark val=\"none\"/><c:tickLblPos val=\"nextTo\"/>\
             {ax_sp_pr}{ax_tx_pr}<c:crossAx val=\"{CAT_AX_ID}\"/><c:crosses val=\"autoZero\"/></c:valAx>"
        )
    };

    let show_legend = opts
        .get("legend")
        .and_then(Value::as_bool)
        .unwrap_or(series.len() > 1);
    let legend_xml = if show_legend {
        let leg_sz = (h * 0.036).max(9.0);
        let leg_tx_pr = chart_tx_pr(Some(leg_sz), &muted_rgb, None, false);
        format!("<c:legend><c:legendPos val=\"b\"/><c:overlay val=\"0\"/>{leg_tx_pr}</c:legend>")
    } else {
        String::new()
    };

    let root_tx_pr = chart_tx_pr(None, &text_rgb, Some(chart_font), true);
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <c:chartSpace xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" \
         xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
         <c:date1904 val=\"0\"/>\
         <c:chart><c:autoTitleDeleted val=\"1\"/>\
         <c:plotArea><c:layout/>{plot_chart_xml}{axes_xml}</c:plotArea>\
         {legend_xml}<c:dispBlanksAs val=\"gap\"/></c:chart>{root_tx_pr}</c:chartSpace>"
    ))
}

struct BuiltSlide {
    bg_xml: String,
    shapes: Vec<EmittedShape>,
    rels: SlideRelAlloc,
    motion_val: Value,
    elements_val: Vec<Value>,
    notes: String,
}

pub fn write_pptx_package(payload: &Value) -> RpcResult<Value> {
    let out_path = payload
        .get("out_path")
        .and_then(Value::as_str)
        .ok_or_else(|| RpcError::value_error("out_path is required"))?;
    let deck = payload
        .get("deck")
        .ok_or_else(|| RpcError::value_error("deck is required"))?;
    let width = f64_val(deck.get("width"), 1280.0);
    let height = f64_val(deck.get("height"), 720.0);
    let deck_root = deck.get("root").and_then(Value::as_str).unwrap_or("");
    let theme = deck.get("theme").unwrap_or(&Value::Null);
    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("deck.pages must be an array"))?;
    let transitions = payload
        .get("transition")
        .and_then(Value::as_str)
        .unwrap_or("fade")
        == "fade";
    let chart_font = payload
        .get("chart_font")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("MiSans");

    let mut font_map: HashMap<String, String> = HashMap::new();
    if let Some(m) = payload.get("font_map").and_then(Value::as_object) {
        for (k, v) in m {
            if let Some(s) = v.as_str() {
                font_map.insert(k.clone(), s.to_string());
            }
        }
    }
    let mut resolved_assets: HashMap<String, String> = HashMap::new();
    if let Some(m) = payload.get("resolved_assets").and_then(Value::as_object) {
        for (k, v) in m {
            if let Some(s) = v.as_str() {
                resolved_assets.insert(k.clone(), s.to_string());
            }
        }
    }

    let mut media_reg = MediaRegistry::new();
    let mut chart_parts: Vec<(String, String)> = Vec::new();
    let mut built_slides: Vec<BuiltSlide> = Vec::with_capacity(pages.len());

    for (pi, page) in pages.iter().enumerate() {
        let mut next_spid: i64 = 2;
        let mut rels = SlideRelAlloc::new("../slideLayouts/slideLayout1.xml");
        let mut shapes: Vec<EmittedShape> = Vec::new();

        let bg = page.get("background").filter(|v| v.is_object());
        let bg_type = bg
            .and_then(|b| b.get("type"))
            .and_then(Value::as_str)
            .unwrap_or("solid");
        let bg_xml = if bg_type == "solid" {
            let default_bg_token = Value::String("$bg".to_string());
            let raw_color = bg.and_then(|b| b.get("color")).unwrap_or(&default_bg_token);
            let color = resolve_color(raw_color, theme, "#FFFFFF");
            let fill = solid_fill_xml(&color, 1.0);
            format!("<p:bg><p:bgPr>{fill}<a:effectLst/></p:bgPr></p:bg>")
        } else {
            let spid = next_spid;
            next_spid += 1;
            let name_ph = format!("__NAME_PH_{spid}__");
            if bg_type == "image" {
                let raw_src = py_str_or_empty(bg.and_then(|b| b.get("src")));
                let local_src = resolve_image_source(&raw_src, deck_root, &resolved_assets);
                if local_src.is_empty() || !Path::new(&local_src).is_file() {
                    return Err(RpcError::runtime_error(format!(
                        "page {} background: required image is missing or could not be resolved",
                        pi + 1
                    )));
                }
                let bg_el = json!({
                    "bounds": [0.0, 0.0, width, height],
                    "fit": bg.and_then(|b| b.get("fit")).cloned().unwrap_or_else(|| json!({"mode": "cover"})),
                    "crop": bg.and_then(|b| b.get("crop")).cloned().unwrap_or_else(|| json!({})),
                    "elementId": "__background__",
                });
                let xml = build_picture_xml(
                    spid,
                    &name_ph,
                    &bg_el,
                    &local_src,
                    &mut media_reg,
                    &mut rels,
                )
                .map_err(|e| RpcError::runtime_error(format!("page {} background: {e}", pi + 1)))?;
                shapes.push(EmittedShape {
                    element_id: "__background__".to_string(),
                    spid,
                    is_sp: false,
                    paragraphs: Vec::new(),
                    xml,
                    name_placeholder: name_ph,
                    base_name: "__background__".to_string(),
                });
            } else {
                let fill = fill_xml(bg, theme, 1.0);
                let xml = format!(
                    "<p:sp><p:nvSpPr><p:cNvPr id=\"{spid}\" name=\"{name_ph}\"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>\
                     <p:spPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm>\
                     <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom>{fill}<a:ln><a:noFill/></a:ln></p:spPr></p:sp>",
                    emu(width),
                    emu(height)
                );
                shapes.push(EmittedShape {
                    element_id: "__background__".to_string(),
                    spid,
                    is_sp: true,
                    paragraphs: Vec::new(),
                    xml,
                    name_placeholder: name_ph,
                    base_name: "__background__".to_string(),
                });
            }
            String::new()
        };

        let page_elements = expand_page_components(page).map_err(|e| {
            RpcError::runtime_error(format!("page {}: component expansion failed: {e}", pi + 1))
        })?;
        let default_bg = json!({"type": "solid", "color": "$bg"});
        let page_bg_val = page
            .get("background")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or(default_bg);

        for el in &page_elements {
            if !el.is_object() {
                return Err(RpcError::runtime_error(format!(
                    "page {}: invalid element",
                    pi + 1
                )));
            }
            let eid = py_str_or_empty(el.get("elementId"));
            let etype = el.get("elementType").and_then(Value::as_str).unwrap_or("");
            let spid = next_spid;
            next_spid += 1;
            let name_ph = format!("__NAME_PH_{spid}__");

            let elem_res: Result<EmittedShape, String> = match etype {
                "text" => {
                    let [x, y, w, h] = bounds_from_el(el).map_err(RpcError::runtime_error)?;
                    let base_name = if eid.is_empty() {
                        "text".to_string()
                    } else {
                        eid.clone()
                    };
                    let (tx_xml, vis_paras) = build_tx_body(
                        "p:txBody",
                        el.get("content").unwrap_or(&Value::Null),
                        theme,
                        &font_map,
                        &mut rels,
                    );
                    let rot = rot_attr(el);
                    let xml = format!(
                        "<p:sp><p:nvSpPr><p:cNvPr id=\"{spid}\" name=\"{name_ph}\"/>\
                         <p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr>\
                         <p:spPr><a:xfrm{rot}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm>\
                         <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:noFill/></p:spPr>{tx_xml}</p:sp>",
                        emu(x),
                        emu(y),
                        emu(w),
                        emu(h)
                    );
                    Ok(EmittedShape {
                        element_id: eid.clone(),
                        spid,
                        is_sp: true,
                        paragraphs: vis_paras,
                        xml,
                        name_placeholder: name_ph,
                        base_name,
                    })
                }
                "shape" => {
                    let [x, y, w, h] = bounds_from_el(el).map_err(RpcError::runtime_error)?;
                    let base_name = if eid.is_empty() {
                        "shape".to_string()
                    } else {
                        eid.clone()
                    };
                    let sname = el
                        .get("shapeName")
                        .and_then(Value::as_str)
                        .unwrap_or("rect");
                    if sname == "custom" {
                        let d = py_str_or_empty(el.get("path"));
                        let (vbw, vbh) = match el.get("viewBox").and_then(Value::as_array) {
                            Some(arr) if arr.len() >= 2 => {
                                (f64_val(arr.first(), w), f64_val(arr.get(1), h))
                            }
                            _ => (w, h),
                        };
                        let raw_pts = sample_svg_path(&d, 12);
                        if raw_pts.len() < 2 {
                            return Err(RpcError::runtime_error(format!(
                                "page {} element {eid}: element produced no native slide object",
                                pi + 1
                            )));
                        }
                        let sx = if vbw != 0.0 { w / vbw } else { 1.0 };
                        let sy = if vbh != 0.0 { h / vbh } else { 1.0 };
                        let scaled: Vec<(f64, f64)> = raw_pts
                            .iter()
                            .map(|p| (p[0] * sx + x, p[1] * sy + y))
                            .collect();
                        let xml = build_freeform_sp(spid, &name_ph, &scaled, true, el, theme)
                            .map_err(RpcError::runtime_error)?;
                        Ok(EmittedShape {
                            element_id: eid.clone(),
                            spid,
                            is_sp: true,
                            paragraphs: Vec::new(),
                            xml,
                            name_placeholder: name_ph,
                            base_name,
                        })
                    } else {
                        let prst = prst_shape_name(sname);
                        let mut av_lst = String::new();
                        if !matches!(prst, "rect" | "ellipse" | "diamond") {
                            if let Some(adjs) = el.get("adjustments").and_then(Value::as_array) {
                                let single = adjs.len() == 1;
                                for (i, adj) in adjs.iter().enumerate() {
                                    let val = f64_val(Some(adj), 0.0).round() as i64;
                                    let gd_name = if single {
                                        "adj".to_string()
                                    } else {
                                        format!("adj{}", i + 1)
                                    };
                                    av_lst.push_str(&format!(
                                        "<a:gd name=\"{gd_name}\" fmla=\"val {val}\"/>"
                                    ));
                                }
                            }
                        }
                        let opacity = el
                            .get("opacity")
                            .and_then(Value::as_f64)
                            .unwrap_or(1.0)
                            .clamp(0.0, 1.0);
                        let fill = fill_xml(el.get("fill"), theme, opacity);
                        let ln = border_ln_xml(el.get("border"), theme, None);
                        let shd = shadow_xml(el.get("shadow"), theme);
                        let rot = rot_attr(el);
                        let xml = format!(
                            "<p:sp><p:nvSpPr><p:cNvPr id=\"{spid}\" name=\"{name_ph}\"/>\
                             <p:cNvSpPr/><p:nvPr/></p:nvSpPr>\
                             <p:spPr><a:xfrm{rot}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm>\
                             <a:prstGeom prst=\"{prst}\"><a:avLst>{av_lst}</a:avLst></a:prstGeom>\
                             {fill}{ln}{shd}</p:spPr></p:sp>",
                            emu(x),
                            emu(y),
                            emu(w),
                            emu(h)
                        );
                        Ok(EmittedShape {
                            element_id: eid.clone(),
                            spid,
                            is_sp: true,
                            paragraphs: Vec::new(),
                            xml,
                            name_placeholder: name_ph,
                            base_name,
                        })
                    }
                }
                "line" => {
                    let [x, y, w, h] = bounds_from_el(el).map_err(RpcError::runtime_error)?;
                    let base_name = if eid.is_empty() {
                        "line".to_string()
                    } else {
                        eid.clone()
                    };
                    let (vbw, vbh) = match el.get("viewBox").and_then(Value::as_array) {
                        Some(arr) if arr.len() >= 2 => {
                            let vw = f64_val(arr.first(), w);
                            let vh = f64_val(arr.get(1), h);
                            (
                                if vw != 0.0 { vw } else { w },
                                if vh != 0.0 { vh } else { h },
                            )
                        }
                        _ => (w, h),
                    };
                    let mut pts: Vec<[f64; 2]> = Vec::new();
                    for tok in py_str_or_empty(el.get("points")).split_whitespace() {
                        if let Some((px_s, py_s)) = tok.split_once(',') {
                            if let (Ok(px), Ok(py)) = (px_s.parse::<f64>(), py_s.parse::<f64>()) {
                                pts.push([px, py]);
                            }
                        }
                    }
                    if pts.len() < 2 {
                        Err("native line has fewer than two valid points".to_string())
                    } else {
                        if el.get("curve").and_then(Value::as_str).unwrap_or("round") == "smooth"
                            && pts.len() >= 3
                        {
                            pts = sample_smooth_line(&pts);
                        }
                        let sx = if vbw != 0.0 { w / vbw } else { 1.0 };
                        let sy = if vbh != 0.0 { h / vbh } else { 1.0 };
                        let scaled: Vec<(f64, f64)> =
                            pts.iter().map(|p| (p[0] * sx + x, p[1] * sy + y)).collect();
                        if scaled.len() == 2 {
                            let (x1, y1) = scaled[0];
                            let (x2, y2) = scaled[1];
                            let ox = x1.min(x2);
                            let oy = y1.min(y2);
                            let cx = (x2 - x1).abs();
                            let cy = (y2 - y1).abs();
                            let mut flips = String::new();
                            if x2 < x1 {
                                flips.push_str(" flipH=\"1\"");
                            }
                            if y2 < y1 {
                                flips.push_str(" flipV=\"1\"");
                            }
                            let ln = border_ln_xml(el.get("border"), theme, el.get("arrow"));
                            let xml = format!(
                                "<p:cxnSp><p:nvCxnSpPr><p:cNvPr id=\"{spid}\" name=\"{name_ph}\"/>\
                                 <p:cNvCxnSpPr/><p:nvPr/></p:nvCxnSpPr>\
                                 <p:spPr><a:xfrm{flips}><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm>\
                                 <a:prstGeom prst=\"line\"><a:avLst/></a:prstGeom>{ln}</p:spPr></p:cxnSp>",
                                emu(ox),
                                emu(oy),
                                emu(cx),
                                emu(cy)
                            );
                            Ok(EmittedShape {
                                element_id: eid.clone(),
                                spid,
                                is_sp: false,
                                paragraphs: Vec::new(),
                                xml,
                                name_placeholder: name_ph,
                                base_name,
                            })
                        } else {
                            let xml = build_freeform_sp(spid, &name_ph, &scaled, false, el, theme)
                                .map_err(RpcError::runtime_error)?;
                            Ok(EmittedShape {
                                element_id: eid.clone(),
                                spid,
                                is_sp: true,
                                paragraphs: Vec::new(),
                                xml,
                                name_placeholder: name_ph,
                                base_name,
                            })
                        }
                    }
                }
                "image" => {
                    let base_name = if eid.is_empty() {
                        "image".to_string()
                    } else {
                        eid.clone()
                    };
                    let raw_src = py_str_or_empty(el.get("src"));
                    let local_src = resolve_image_source(&raw_src, deck_root, &resolved_assets);
                    if local_src.is_empty() {
                        Err("required remote image could not be materialised".to_string())
                    } else {
                        let xml = build_picture_xml(
                            spid,
                            &name_ph,
                            el,
                            &local_src,
                            &mut media_reg,
                            &mut rels,
                        )
                        .map_err(RpcError::runtime_error)?;
                        Ok(EmittedShape {
                            element_id: eid.clone(),
                            spid,
                            is_sp: false,
                            paragraphs: Vec::new(),
                            xml,
                            name_placeholder: name_ph,
                            base_name,
                        })
                    }
                }
                "icon" => {
                    let base_name = if eid.is_empty() {
                        "icon".to_string()
                    } else {
                        eid.clone()
                    };
                    let icon_name = py_str_or_empty(el.get("iconName"));
                    let fill = el.get("fill").filter(|v| v.is_object());
                    let color = match fill {
                        Some(f) => {
                            resolve_color(f.get("color").unwrap_or(&Value::Null), theme, "#111111")
                        }
                        None => "#111111".to_string(),
                    };
                    let key = format!("icon:{icon_name}:{color}");
                    let png = resolved_assets.get(&key).cloned().unwrap_or_default();
                    if png.is_empty() {
                        Err(format!(
                            "required icon could not be rasterised: {icon_name}"
                        ))
                    } else {
                        let icon_el = json!({
                            "bounds": el.get("bounds").cloned().unwrap_or_else(|| json!([0, 0, 24, 24])),
                            "fit": {"mode": "fill"},
                        });
                        let xml = build_picture_xml(
                            spid,
                            &name_ph,
                            &icon_el,
                            &png,
                            &mut media_reg,
                            &mut rels,
                        )
                        .map_err(RpcError::runtime_error)?;
                        Ok(EmittedShape {
                            element_id: eid.clone(),
                            spid,
                            is_sp: false,
                            paragraphs: Vec::new(),
                            xml,
                            name_placeholder: name_ph,
                            base_name,
                        })
                    }
                }
                "table" => {
                    let base_name = if eid.is_empty() {
                        "table".to_string()
                    } else {
                        eid.clone()
                    };
                    let xml = build_table_xml(spid, &name_ph, el, theme, &font_map, &mut rels)
                        .map_err(RpcError::runtime_error)?;
                    Ok(EmittedShape {
                        element_id: eid.clone(),
                        spid,
                        is_sp: false,
                        paragraphs: Vec::new(),
                        xml,
                        name_placeholder: name_ph,
                        base_name,
                    })
                }
                "chart" => {
                    let [x, y, w, h] = bounds_from_el(el).map_err(RpcError::runtime_error)?;
                    let base_name = if eid.is_empty() {
                        "chart".to_string()
                    } else {
                        eid.clone()
                    };
                    let backdrop = element_backdrop_color(&page_bg_val, &page_elements, el, theme);
                    let peak = shared_value_max(&page_elements, el);
                    let chart_xml = build_chart_xml(el, theme, &backdrop, peak, chart_font)
                        .map_err(RpcError::runtime_error)?;
                    let chart_num = chart_parts.len() + 1;
                    let chart_part = format!("ppt/charts/chart{chart_num}.xml");
                    chart_parts.push((chart_part, chart_xml));
                    let rid = rels.add(
                        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/chart",
                        &format!("../charts/chart{chart_num}.xml"),
                        false,
                    );
                    let xml = format!(
                        "<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id=\"{spid}\" name=\"{name_ph}\"/>\
                         <p:cNvGraphicFramePr><a:graphicFrameLocks noGrp=\"1\"/></p:cNvGraphicFramePr><p:nvPr/></p:nvGraphicFramePr>\
                         <p:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{}\" cy=\"{}\"/></p:xfrm>\
                         <a:graphic><a:graphicData uri=\"http://schemas.openxmlformats.org/drawingml/2006/chart\">\
                         <c:chart xmlns:c=\"http://schemas.openxmlformats.org/drawingml/2006/chart\" r:id=\"{rid}\"/>\
                         </a:graphicData></a:graphic></p:graphicFrame>",
                        emu(x),
                        emu(y),
                        emu(w),
                        emu(h)
                    );
                    Ok(EmittedShape {
                        element_id: eid.clone(),
                        spid,
                        is_sp: false,
                        paragraphs: Vec::new(),
                        xml,
                        name_placeholder: name_ph,
                        base_name,
                    })
                }
                other => Err(format!("unsupported element type: '{other}'")),
            };

            match elem_res {
                Ok(shape) => shapes.push(shape),
                Err(e) => {
                    return Err(RpcError::runtime_error(format!(
                        "page {} element {eid}: {e}",
                        pi + 1
                    )));
                }
            }
        }

        let notes = py_str_or_empty(page.get("notes"));
        built_slides.push(BuiltSlide {
            bg_xml,
            shapes,
            rels,
            motion_val: page.get("motion").cloned().unwrap_or(Value::Null),
            elements_val: page_elements,
            notes,
        });
    }

    // Build PresentationML motion plan (transitions, morph shared IDs, timing XML)
    let mut motion_input: Vec<Value> = Vec::with_capacity(built_slides.len());
    for slide in &built_slides {
        let mut shapes_by_id: Map<String, Value> = Map::new();
        for sh in &slide.shapes {
            if sh.element_id == "__background__" {
                continue;
            }
            let entry = shapes_by_id
                .entry(sh.element_id.clone())
                .or_insert_with(|| Value::Array(Vec::new()));
            if let Some(arr) = entry.as_array_mut() {
                arr.push(json!({
                    "spid": sh.spid,
                    "is_sp": sh.is_sp,
                    "paragraphs": sh.paragraphs,
                }));
            }
        }
        let el_ids: Vec<Value> = slide
            .elements_val
            .iter()
            .filter(|e| e.is_object())
            .map(|e| json!({"elementId": e.get("elementId").cloned().unwrap_or(Value::Null)}))
            .collect();
        motion_input.push(json!({
            "motion": slide.motion_val,
            "elements": el_ids,
            "shapes_by_id": Value::Object(shapes_by_id),
        }));
    }
    let motion_plan = build_deck_motion_plan(&motion_input, transitions);
    let motion_slides = motion_plan
        .get("slides")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Apply `!!` morph prefix to shared shapes on slide[i] and slide[i-1]
    let mut morph_ids_per_slide: Vec<HashSet<String>> = vec![HashSet::new(); built_slides.len()];
    for (idx, spec) in motion_slides.iter().enumerate() {
        if spec.get("continues").and_then(Value::as_bool) == Some(true) && idx > 0 {
            if let Some(shared) = spec.get("morph_shared_ids").and_then(Value::as_array) {
                for id_v in shared {
                    if let Some(eid) = id_v.as_str() {
                        morph_ids_per_slide[idx].insert(eid.to_string());
                        morph_ids_per_slide[idx - 1].insert(eid.to_string());
                    }
                }
            }
        }
    }

    // Embedded fonts (passed as [{family, slots: [{tag, path, glyphs}]}])
    let embedded_fonts = payload
        .get("embedded_fonts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // Assemble ZIP package
    let mut zip = ZipWriter::new();
    let has_notes = built_slides.iter().any(|s| !s.notes.is_empty());

    // Build presentation rels
    let mut pres_rels: Vec<(String, String, String)> = vec![
        (
            "rId1".to_string(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster"
                .to_string(),
            "slideMasters/slideMaster1.xml".to_string(),
        ),
        (
            "rId2".to_string(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/presProps"
                .to_string(),
            "presProps.xml".to_string(),
        ),
        (
            "rId3".to_string(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/viewProps"
                .to_string(),
            "viewProps.xml".to_string(),
        ),
        (
            "rId4".to_string(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme".to_string(),
            "theme/theme1.xml".to_string(),
        ),
        (
            "rId5".to_string(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/tableStyles"
                .to_string(),
            "tableStyles.xml".to_string(),
        ),
    ];
    let mut next_pres_rid: usize = 6;
    let notes_master_rid = if has_notes {
        let rid = format!("rId{next_pres_rid}");
        next_pres_rid += 1;
        pres_rels.push((
            rid.clone(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesMaster"
                .to_string(),
            "notesMasters/notesMaster1.xml".to_string(),
        ));
        Some(rid)
    } else {
        None
    };

    let mut sld_id_lst = String::new();
    let mut ct_overrides: Vec<(String, &'static str)> = vec![
        (
            "/ppt/presentation.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
        ),
        (
            "/ppt/slideMasters/slideMaster1.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml",
        ),
        (
            "/ppt/slideLayouts/slideLayout1.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml",
        ),
        (
            "/ppt/theme/theme1.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.theme+xml",
        ),
        (
            "/ppt/presProps.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.presProps+xml",
        ),
        (
            "/ppt/viewProps.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.viewProps+xml",
        ),
        (
            "/ppt/tableStyles.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.tableStyles+xml",
        ),
    ];
    if has_notes {
        ct_overrides.push((
            "/ppt/notesMasters/notesMaster1.xml".to_string(),
            "application/vnd.openxmlformats-officedocument.presentationml.notesMaster+xml",
        ));
    }

    // Write slides + notes
    let mut notes_num = 0usize;
    for (idx, slide) in built_slides.iter_mut().enumerate() {
        let slide_num = idx + 1;
        let pres_rid = format!("rId{next_pres_rid}");
        next_pres_rid += 1;
        pres_rels.push((
            pres_rid.clone(),
            "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide".to_string(),
            format!("slides/slide{slide_num}.xml"),
        ));
        sld_id_lst.push_str(&format!(
            "<p:sldId id=\"{}\" r:id=\"{pres_rid}\"/>",
            256 + idx
        ));
        ct_overrides.push((
            format!("/ppt/slides/slide{slide_num}.xml"),
            "application/vnd.openxmlformats-officedocument.presentationml.slide+xml",
        ));

        if !slide.notes.is_empty() {
            notes_num += 1;
            let npart = format!("ppt/notesSlides/notesSlide{notes_num}.xml");
            let nrels = format!("ppt/notesSlides/_rels/notesSlide{notes_num}.xml.rels");
            slide.rels.add(
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesSlide",
                &format!("../notesSlides/notesSlide{notes_num}.xml"),
                false,
            );
            ct_overrides.push((
                format!("/{npart}"),
                "application/vnd.openxmlformats-officedocument.presentationml.notesSlide+xml",
            ));
            let nxml = notes_slide_xml(&slide.notes);
            let nrels_xml = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
                 <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
                 <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/notesMaster\" Target=\"../notesMasters/notesMaster1.xml\"/>\
                 <Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide\" Target=\"../slides/slide{slide_num}.xml\"/>\
                 </Relationships>"
            );
            zip.add_file(&npart, nxml.as_bytes())
                .map_err(RpcError::runtime_error)?;
            zip.add_file(&nrels, nrels_xml.as_bytes())
                .map_err(RpcError::runtime_error)?;
        }

        let morph_set = &morph_ids_per_slide[idx];
        let mut shapes_xml = String::new();
        for sh in &slide.shapes {
            let final_name = if morph_set.contains(&sh.element_id) {
                format!("{MORPH_NAME_PREFIX}{}", sh.element_id)
            } else {
                sh.base_name.clone()
            };
            shapes_xml.push_str(
                &sh.xml
                    .replace(&sh.name_placeholder, &xml_escape(&final_name)),
            );
        }

        let spec = motion_slides.get(idx);
        let trans_xml = spec
            .and_then(|s| s.get("transition_xml"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let timing_xml = spec
            .and_then(|s| s.get("timing_xml"))
            .and_then(Value::as_str)
            .unwrap_or("");

        let slide_xml = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
             <p:sld xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
             xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" \
             xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
             <p:cSld>{}<p:spTree>\
             <p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
             <p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/>\
             <a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>\
             {shapes_xml}</p:spTree></p:cSld>\
             <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr>{trans_xml}{timing_xml}</p:sld>",
            slide.bg_xml
        );
        zip.add_file(
            &format!("ppt/slides/slide{slide_num}.xml"),
            slide_xml.as_bytes(),
        )
        .map_err(RpcError::runtime_error)?;
        zip.add_file(
            &format!("ppt/slides/_rels/slide{slide_num}.xml.rels"),
            slide.rels.to_xml().as_bytes(),
        )
        .map_err(RpcError::runtime_error)?;
    }

    // Write charts
    for (part, xml) in &chart_parts {
        ct_overrides.push((
            format!("/{part}"),
            "application/vnd.openxmlformats-officedocument.drawingml.chart+xml",
        ));
        zip.add_file(part, xml.as_bytes())
            .map_err(RpcError::runtime_error)?;
    }

    // Write media parts
    for (part, bytes) in &media_reg.parts {
        zip.add_file(part, bytes).map_err(RpcError::runtime_error)?;
    }

    // Embed fonts (.fntdata)
    let mut font_entries_xml = String::new();
    let mut has_fntdata = false;
    let mut total_font_parts = 0usize;
    let mut total_font_bytes = 0usize;
    let mut total_font_glyphs = 0usize;
    let mut embedded_families: Vec<String> = Vec::new();
    let mut embedded_slots_set: BTreeSet<String> = BTreeSet::new();
    let mut any_subset = false;

    for entry in &embedded_fonts {
        let fam = entry.get("family").and_then(Value::as_str).unwrap_or("");
        if fam.is_empty() {
            continue;
        }
        let Some(slots) = entry.get("slots").and_then(Value::as_array) else {
            continue;
        };
        let mut slot_tags = String::new();
        for slot in slots {
            let tag = slot.get("tag").and_then(Value::as_str).unwrap_or("");
            let path = slot.get("path").and_then(Value::as_str).unwrap_or("");
            if tag.is_empty() || path.is_empty() {
                continue;
            }
            let font_bytes = std::fs::read(path)
                .map_err(|e| RpcError::runtime_error(format!("cannot read font {path}: {e}")))?;
            let rid = format!("rId{next_pres_rid}");
            next_pres_rid += 1;
            let fnum = next_pres_rid;
            let part = format!("ppt/fonts/font{fnum}.fntdata");
            zip.add_file(&part, &font_bytes)
                .map_err(RpcError::runtime_error)?;
            pres_rels.push((
                rid.clone(),
                "http://schemas.openxmlformats.org/officeDocument/2006/relationships/font"
                    .to_string(),
                format!("fonts/font{fnum}.fntdata"),
            ));
            slot_tags.push_str(&format!("<p:{tag} r:id=\"{rid}\"/>"));
            has_fntdata = true;
            total_font_parts += 1;
            total_font_bytes += font_bytes.len();
            total_font_glyphs += slot.get("glyphs").and_then(Value::as_u64).unwrap_or(0) as usize;
            if slot.get("subset").and_then(Value::as_bool).unwrap_or(false) {
                any_subset = true;
            }
            embedded_slots_set.insert(format!("{fam}:{tag}"));
        }
        if !slot_tags.is_empty() {
            embedded_families.push(fam.to_string());
            font_entries_xml.push_str(&format!(
                "<p:embeddedFont><p:font typeface=\"{}\"/>{slot_tags}</p:embeddedFont>",
                xml_escape(fam)
            ));
        }
    }

    // Write static package scaffolding
    let mut ct_defaults: BTreeMap<String, &'static str> = BTreeMap::new();
    ct_defaults.insert(
        "rels".to_string(),
        "application/vnd.openxmlformats-package.relationships+xml",
    );
    ct_defaults.insert("xml".to_string(), "application/xml");
    for ext in &media_reg.extensions {
        let mime = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "svg" => "image/svg+xml",
            _ => "application/octet-stream",
        };
        ct_defaults.insert(ext.clone(), mime);
    }
    if has_fntdata {
        ct_defaults.insert("fntdata".to_string(), "application/x-fontdata");
    }
    let mut ct_body = String::new();
    for (ext, mime) in &ct_defaults {
        ct_body.push_str(&format!(
            "<Default Extension=\"{ext}\" ContentType=\"{mime}\"/>"
        ));
    }
    for (pn, mime) in &ct_overrides {
        ct_body.push_str(&format!(
            "<Override PartName=\"{pn}\" ContentType=\"{mime}\"/>"
        ));
    }
    let ct_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
         {ct_body}</Types>"
    );
    zip.add_file("[Content_Types].xml", ct_xml.as_bytes())
        .map_err(RpcError::runtime_error)?;

    let root_rels_xml = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
        <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
        <Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument\" Target=\"ppt/presentation.xml\"/>\
        </Relationships>";
    zip.add_file("_rels/.rels", root_rels_xml.as_bytes())
        .map_err(RpcError::runtime_error)?;

    let mut pres_rels_body = String::new();
    for (id, ty, target) in &pres_rels {
        pres_rels_body.push_str(&format!(
            "<Relationship Id=\"{id}\" Type=\"{ty}\" Target=\"{}\"/>",
            xml_escape(target)
        ));
    }
    let pres_rels_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
         {pres_rels_body}</Relationships>"
    );
    zip.add_file("ppt/_rels/presentation.xml.rels", pres_rels_xml.as_bytes())
        .map_err(RpcError::runtime_error)?;

    let embed_attrs = if has_fntdata {
        " embedTrueTypeFonts=\"1\" saveSubsetFonts=\"1\""
    } else {
        " saveSubsetFonts=\"1\""
    };
    let notes_master_lst = match notes_master_rid {
        Some(ref rid) => {
            format!("<p:notesMasterIdLst><p:notesMasterId r:id=\"{rid}\"/></p:notesMasterIdLst>")
        }
        None => String::new(),
    };
    let embedded_lst = if has_fntdata {
        format!("<p:embeddedFontLst>{font_entries_xml}</p:embeddedFontLst>")
    } else {
        String::new()
    };
    let pres_xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <p:presentation xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
         xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"{embed_attrs}>\
         <p:sldMasterIdLst><p:sldMasterId id=\"2147483648\" r:id=\"rId1\"/></p:sldMasterIdLst>\
         {notes_master_lst}\
         <p:sldIdLst>{sld_id_lst}</p:sldIdLst>\
         <p:sldSz cx=\"{}\" cy=\"{}\"/>\
         <p:notesSz cx=\"6858000\" cy=\"9144000\"/>\
         {embedded_lst}\
         <p:defaultTextStyle><a:defPPr><a:defRPr lang=\"en-US\"/></a:defPPr></p:defaultTextStyle>\
         </p:presentation>",
        emu(width),
        emu(height)
    );
    zip.add_file("ppt/presentation.xml", pres_xml.as_bytes())
        .map_err(RpcError::runtime_error)?;

    zip.add_file(
        "ppt/slideMasters/slideMaster1.xml",
        SLIDE_MASTER_XML.as_bytes(),
    )
    .map_err(RpcError::runtime_error)?;
    zip.add_file(
        "ppt/slideMasters/_rels/slideMaster1.xml.rels",
        SLIDE_MASTER_RELS_XML.as_bytes(),
    )
    .map_err(RpcError::runtime_error)?;
    zip.add_file(
        "ppt/slideLayouts/slideLayout1.xml",
        SLIDE_LAYOUT_XML.as_bytes(),
    )
    .map_err(RpcError::runtime_error)?;
    zip.add_file(
        "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
        SLIDE_LAYOUT_RELS_XML.as_bytes(),
    )
    .map_err(RpcError::runtime_error)?;
    zip.add_file("ppt/theme/theme1.xml", THEME_XML.as_bytes())
        .map_err(RpcError::runtime_error)?;
    zip.add_file("ppt/presProps.xml", PRES_PROPS_XML.as_bytes())
        .map_err(RpcError::runtime_error)?;
    zip.add_file("ppt/viewProps.xml", VIEW_PROPS_XML.as_bytes())
        .map_err(RpcError::runtime_error)?;
    zip.add_file("ppt/tableStyles.xml", TABLE_STYLES_XML.as_bytes())
        .map_err(RpcError::runtime_error)?;
    if has_notes {
        zip.add_file(
            "ppt/notesMasters/notesMaster1.xml",
            NOTES_MASTER_XML.as_bytes(),
        )
        .map_err(RpcError::runtime_error)?;
        zip.add_file(
            "ppt/notesMasters/_rels/notesMaster1.xml.rels",
            NOTES_MASTER_RELS_XML.as_bytes(),
        )
        .map_err(RpcError::runtime_error)?;
    }

    let archive = zip.finish().map_err(RpcError::runtime_error)?;
    atomic_write_bytes(Path::new(out_path), &archive).map_err(RpcError::runtime_error)?;

    let motion_summary = motion_plan
        .get("summary")
        .cloned()
        .unwrap_or_else(|| json!({}));
    Ok(json!({
        "motion": motion_summary,
        "font": {
            "typefaces": embedded_families.len(),
            "parts": total_font_parts,
            "bytes": total_font_bytes,
            "glyphs": total_font_glyphs,
            "subset": any_subset,
            "embedded_families": embedded_families,
            "embedded_slots": embedded_slots_set.into_iter().collect::<Vec<_>>(),
        },
        "bytes": archive.len(),
    }))
}

fn resolve_image_source(
    raw_src: &str,
    deck_root: &str,
    resolved_assets: &HashMap<String, String>,
) -> String {
    if let Some(mapped) = resolved_assets.get(raw_src) {
        if !mapped.is_empty() {
            return mapped.clone();
        }
    }
    if raw_src.starts_with("http://") || raw_src.starts_with("https://") {
        return String::new();
    }
    resolve_media(deck_root, &Value::String(raw_src.to_string())).unwrap_or_default()
}

fn notes_slide_xml(notes: &str) -> String {
    let mut paras = String::new();
    for line in notes.split('\n') {
        paras.push_str(&format!(
            "<a:p><a:r><a:t>{}</a:t></a:r></a:p>",
            xml_escape(line)
        ));
    }
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <p:notes xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
         xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" \
         xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\">\
         <p:cSld><p:spTree>\
         <p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
         <p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/>\
         <a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>\
         <p:sp><p:nvSpPr><p:cNvPr id=\"2\" name=\"Slide Image Placeholder 1\"/>\
         <p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"sldImg\" idx=\"2\"/></p:nvPr></p:nvSpPr><p:spPr/></p:sp>\
         <p:sp><p:nvSpPr><p:cNvPr id=\"3\" name=\"Notes Placeholder 2\"/>\
         <p:cNvSpPr><a:spLocks noGrp=\"1\"/></p:cNvSpPr><p:nvPr><p:ph type=\"body\" idx=\"3\" sz=\"quarter\"/></p:nvPr></p:nvSpPr>\
         <p:spPr/><p:txBody><a:bodyPr/><a:lstStyle/>{paras}</p:txBody></p:sp>\
         </p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:notes>"
    )
}

const SLIDE_MASTER_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:sldMaster xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\">\
<p:cSld><p:bg><p:bgRef idx=\"1001\"><a:schemeClr val=\"bg1\"/></p:bgRef></p:bg>\
<p:spTree><p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
<p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/>\
<a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr></p:spTree></p:cSld>\
<p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" \
accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/>\
<p:sldLayoutIdLst><p:sldLayoutId id=\"2147483649\" r:id=\"rId1\"/></p:sldLayoutIdLst>\
<p:txStyles><p:titleStyle/><p:bodyStyle/><p:otherStyle/></p:txStyles></p:sldMaster>";

const SLIDE_MASTER_RELS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout\" Target=\"../slideLayouts/slideLayout1.xml\"/>\
<Relationship Id=\"rId2\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme\" Target=\"../theme/theme1.xml\"/>\
</Relationships>";

const SLIDE_LAYOUT_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:sldLayout xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\" type=\"blank\" preserve=\"1\">\
<p:cSld name=\"Blank\"><p:spTree>\
<p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
<p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/>\
<a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>\
</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sldLayout>";

const SLIDE_LAYOUT_RELS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster\" Target=\"../slideMasters/slideMaster1.xml\"/>\
</Relationships>";

const NOTES_MASTER_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:notesMaster xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\">\
<p:cSld><p:spTree>\
<p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr>\
<p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/>\
<a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>\
</p:spTree></p:cSld>\
<p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" \
accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/>\
<p:notesStyle/></p:notesMaster>";

const NOTES_MASTER_RELS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<Relationships xmlns=\"http://schemas.openxmlformats.org/package/2006/relationships\">\
<Relationship Id=\"rId1\" Type=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme\" Target=\"../theme/theme1.xml\"/>\
</Relationships>";

const THEME_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<a:theme xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" name=\"Office Theme\">\
<a:themeElements>\
<a:clrScheme name=\"Office\">\
<a:dk1><a:sysClr val=\"windowText\" lastClr=\"000000\"/></a:dk1>\
<a:lt1><a:sysClr val=\"window\" lastClr=\"FFFFFF\"/></a:lt1>\
<a:dk2><a:srgbClr val=\"1F497D\"/></a:dk2>\
<a:lt2><a:srgbClr val=\"EEECE1\"/></a:lt2>\
<a:accent1><a:srgbClr val=\"4F81BD\"/></a:accent1>\
<a:accent2><a:srgbClr val=\"C0504D\"/></a:accent2>\
<a:accent3><a:srgbClr val=\"9BBB59\"/></a:accent3>\
<a:accent4><a:srgbClr val=\"8064A2\"/></a:accent4>\
<a:accent5><a:srgbClr val=\"4BACC6\"/></a:accent5>\
<a:accent6><a:srgbClr val=\"F79646\"/></a:accent6>\
<a:hlink><a:srgbClr val=\"0000FF\"/></a:hlink>\
<a:folHlink><a:srgbClr val=\"800080\"/></a:folHlink>\
</a:clrScheme>\
<a:fontScheme name=\"Office\">\
<a:majorFont><a:latin typeface=\"MiSans\"/><a:ea typeface=\"MiSans\"/><a:cs typeface=\"\"/></a:majorFont>\
<a:minorFont><a:latin typeface=\"MiSans\"/><a:ea typeface=\"MiSans\"/><a:cs typeface=\"\"/></a:minorFont>\
</a:fontScheme>\
<a:fmtScheme name=\"Office\">\
<a:fillStyleLst><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:fillStyleLst>\
<a:lnStyleLst><a:ln w=\"9525\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:ln><a:ln w=\"25400\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:ln><a:ln w=\"38100\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:ln></a:lnStyleLst>\
<a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst>\
<a:bgFillStyleLst><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:bgFillStyleLst>\
</a:fmtScheme></a:themeElements><a:objectDefaults/><a:extraClrSchemeLst/></a:theme>";

const PRES_PROPS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:presentationPr xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"/>";

const VIEW_PROPS_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<p:viewPr xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
xmlns:r=\"http://schemas.openxmlformats.org/officeDocument/2006/relationships\" \
xmlns:p=\"http://schemas.openxmlformats.org/presentationml/2006/main\"/>";

const TABLE_STYLES_XML: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
<a:tblStyleLst xmlns:a=\"http://schemas.openxmlformats.org/drawingml/2006/main\" \
def=\"{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}\"/>";

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-media-studio-export-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn emu_rounds_points_at_12700_per_point() {
        assert_eq!(emu(0.0), 0);
        assert_eq!(emu(1.0), 12_700);
        assert_eq!(emu(0.5), 6_350);
        assert_eq!(emu(12.34), 156_718);
    }

    #[test]
    fn bounds_require_four_finite_numbers() {
        assert_eq!(
            bounds_from_el(&json!({"bounds": [1, 2, 3, 4]})),
            Ok([1.0, 2.0, 3.0, 4.0])
        );
        assert_eq!(
            bounds_from_el(&json!({})),
            Err("element missing bounds".to_string())
        );
        assert_eq!(
            bounds_from_el(&json!({"bounds": [1, 2, 3]})),
            Err("element bounds must have 4 numbers".to_string())
        );
    }

    #[test]
    fn missing_required_payload_fields_fail_closed() {
        let missing_both = write_pptx_package(&json!({})).unwrap_err();
        assert_eq!(missing_both.error_type, "ValueError");
        assert_eq!(missing_both.message, "out_path is required");

        let missing_deck = write_pptx_package(&json!({"out_path": "x.pptx"})).unwrap_err();
        assert_eq!(missing_deck.error_type, "ValueError");
        assert_eq!(missing_deck.message, "deck is required");

        let missing_path = write_pptx_package(&json!({"deck": {}})).unwrap_err();
        assert_eq!(missing_path.error_type, "ValueError");
        assert_eq!(missing_path.message, "out_path is required");

        let missing_pages =
            write_pptx_package(&json!({"out_path": "x.pptx", "deck": {}})).unwrap_err();
        assert_eq!(missing_pages.error_type, "ValueError");
        assert_eq!(missing_pages.message, "deck.pages must be an array");
    }

    #[test]
    fn blank_paragraphs_keep_their_positions_in_reveals() {
        for text in [
            "<p>第一行<br/>続き</p><p></p><p>Next</p>",
            "第一行\r\n\r\nNext",
        ] {
            let (_, visible) = build_tx_body(
                "p:txBody",
                &json!({"text": text}),
                &Value::Null,
                &HashMap::new(),
                &mut SlideRelAlloc::new("../slideLayouts/slideLayout1.xml"),
            );
            assert_eq!(visible, [0, 2], "{text}");
        }
    }

    #[test]
    fn straight_connectors_survive_import_and_page_preview() {
        use super::super::{
            import_pptx::{import_pptx, import_pptx_preview},
            ooxml::{clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P},
            pptd::validate_deck,
            pptx_qa::inspect_pptx_package,
            render_html::render_page_html,
        };

        let dir = temp_dir("connectors");
        let source = dir.join("source.pptx");
        write_pptx_package(&json!({
            "out_path": source,
            "deck": {"pages": [{"elements": [
                {"elementId": "timeline--rail", "elementType": "line",
                 "bounds": [40,99,400,2], "viewBox": [400,2], "points": "0,1 400,1",
                 "border": {"width": 2, "color": "#16283C", "style": "solid"}},
                {"elementId": "return", "elementType": "line", "arrow": [false, true],
                 "bounds": [40,150,180,80], "viewBox": [180,80], "points": "180,0 0,80",
                 "border": {"width": 3, "color": "#B04010", "style": "dash"}},
                {"elementId": "return", "elementType": "line", "arrow": [true, false],
                 "bounds": [300,150,1.5,80], "viewBox": [1.5,80], "points": "0.75,80 0.75,0",
                 "border": {"width": 1.5, "color": "#123456", "style": "dot"}}
            ]}]}
        }))
        .unwrap();
        let root = dir.to_str().unwrap();
        let path = source.to_str().unwrap();
        let imported = import_pptx(path, root, "", None).unwrap();
        let preview = import_pptx_preview(path, root, 1).unwrap();
        let page = &imported["pages"][0]["data"];
        let preview_page = &preview["pages"][0]["data"];
        let rendered = render_page_html(
            1280,
            720,
            root,
            &preview["theme"],
            preview_page,
            &HashMap::new(),
            "MiSans",
            "",
        );
        let deck = json!({"pages": [page]});
        let out = dir.join("roundtrip.pptx");
        write_pptx_package(&json!({"out_path": out, "deck": deck})).unwrap();
        let qa = inspect_pptx_package(out.to_str().unwrap(), Some(1));
        let bytes = std::fs::read(out).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(qa["ok"], true, "{qa}");
        assert_eq!(validate_deck(&deck), Vec::<String>::new());
        assert_eq!(page, preview_page);
        let elements = &page["elements"];
        assert_eq!(elements.as_array().unwrap().len(), 3, "{elements}");
        // PowerPoint display names can repeat, but edits require distinct IDs.
        assert_eq!(elements[1]["elementId"], "return");
        assert_eq!(elements[2]["elementId"], "return-2");
        assert_eq!(elements[0]["elementId"], "timeline--rail");
        assert_eq!(elements[0]["elementType"], "line");
        assert_eq!(elements[0]["bounds"], json!([40.0, 99.0, 400.0, 2.0]));
        assert_eq!(elements[2]["bounds"], json!([300.0, 150.0, 1.5, 80.0]));
        let html = rendered["html"].as_str().unwrap();
        assert!(html.contains(r#"d="M0.0,1.0 L400.0,1.0""#), "{html}");
        assert!(
            html.contains(r##"stroke="#B04010" stroke-width="3.0" stroke-dasharray="8,5""##),
            "{html}"
        );
        assert!(html.contains(r#"marker-end="url(#ah1)""#), "{html}");
        assert!(html.contains(r#"marker-start="url(#ah2)""#), "{html}");
        assert!(html.contains(r#"orient="auto-start-reverse""#), "{html}");

        let entry = parse_zip_directory(&bytes)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "ppt/slides/slide1.xml")
            .unwrap();
        let raw = read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap();
        let slide = parse_xml_strict(&raw).unwrap();
        let lines = slide.findall_path(&[
            &clark(NS_P, "cSld"),
            &clark(NS_P, "spTree"),
            &clark(NS_P, "cxnSp"),
        ]);
        assert_eq!(lines.len(), 3);
        let attr = |idx: usize, tag: &str, key: &str| {
            lines[idx]
                .find_descendant(&clark(NS_A, tag))
                .unwrap()
                .get_attr(key)
                .unwrap()
        };
        assert_eq!(attr(0, "off", "y"), "1270000");
        assert_eq!(attr(0, "ext", "cy"), "0");
        assert_eq!(attr(1, "xfrm", "flipH"), "1");
        assert_eq!(attr(1, "tailEnd", "type"), "triangle");
        assert_eq!(attr(2, "ext", "cx"), "0");
        assert_eq!(attr(2, "xfrm", "flipV"), "1");
        assert_eq!(attr(2, "headEnd", "type"), "triangle");
        assert_eq!(attr(2, "prstDash", "val"), "sysDot");
    }

    #[test]
    fn picture_crop_survives_import_and_page_preview() {
        use super::super::import_pptx::{import_pptx, import_pptx_preview};
        use super::super::ooxml::{
            clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
        };
        use super::super::render_html::render_page_html;

        let dir = temp_dir("picture-crop");
        let source = dir.join("source.pptx");
        image::RgbImage::from_fn(8, 8, |x, y| image::Rgb([x as u8, y as u8, 0]))
            .save(dir.join("grid.png"))
            .unwrap();
        let crop = json!({"left": 0.375, "right": 0.125, "top": 0.25, "bottom": 0.5});
        write_pptx_package(&json!({
            "out_path": source,
            "deck": {"root": dir, "pages": [{"elements": [
                {"elementId": "detail", "elementType": "image", "bounds": [20,30,400,200],
                 "src": "grid.png", "crop": crop},
                {"elementId": "whole", "elementType": "image", "bounds": [440,30,400,200],
                 "src": "grid.png", "fit": {"mode": "fill"}}
            ]}]}
        }))
        .expect("export cropped picture");
        let root = dir.to_str().unwrap();
        let path = source.to_str().unwrap();
        let imported = import_pptx(path, root, "", None).unwrap();
        let preview = import_pptx_preview(path, root, 1).unwrap();
        for report in [&imported, &preview] {
            let pictures = &report["pages"][0]["data"]["elements"];
            assert_eq!(pictures[0]["crop"], crop);
            assert_eq!(pictures[0]["fit"]["mode"], "fill");
            assert_eq!(pictures[1]["fit"]["mode"], "fill");
            assert!(pictures[1].get("crop").is_none());
        }

        // Resizing the frame must not add a new center crop.
        let mut page = imported["pages"][0]["data"].clone();
        page["elements"][0]["bounds"][2] = json!(200);
        let out = dir.join("edited.pptx");
        write_pptx_package(&json!({"out_path": out, "deck": {"root": dir, "pages": [page]}}))
            .expect("export edited picture");
        let qa = crate::slides::pptx_qa::inspect_pptx_package(out.to_str().unwrap(), Some(1));
        assert_eq!(qa["ok"], true, "{qa}");
        let bytes = std::fs::read(&out).unwrap();
        let entries = parse_zip_directory(&bytes).unwrap();
        let read_part = |name| {
            let entry = entries.iter().find(|e| e.name == name).unwrap();
            read_zip_entry(&bytes, entry, entry.uncompressed_size).unwrap()
        };
        assert_eq!(
            read_part("ppt/media/image1.png"),
            std::fs::read(dir.join("grid.png")).unwrap()
        );
        let doc = parse_xml_strict(&read_part("ppt/slides/slide1.xml")).unwrap();
        let mut pictures = Vec::new();
        doc.iter_tag(&clark(NS_P, "pic"), &mut pictures);
        let src: [&str; 2] = [&clark(NS_P, "blipFill"), &clark(NS_A, "srcRect")];
        let rect = pictures[0]
            .find_path(&src)
            .expect("edited source rectangle");
        assert_eq!(
            ["l", "t", "r", "b"].map(|side| rect.get_attr(side).unwrap()),
            ["37500", "25000", "12500", "50000"]
        );
        assert!(pictures[1].find_path(&src).is_none());

        let rendered = render_page_html(
            1280,
            720,
            root,
            &preview["theme"],
            &preview["pages"][0]["data"],
            &HashMap::new(),
            "MiSans",
            "",
        );
        std::fs::remove_dir_all(&dir).unwrap();
        let html = rendered["html"].as_str().unwrap();
        assert!(
            html.contains(
                "object-fit:fill;transform-origin:0 0;transform:scale(2,4) translate(-37.5%,-25%)"
            ),
            "{html}"
        );
    }

    #[test]
    fn solid_backgrounds_survive_import_and_page_preview() {
        use super::super::{
            import_pptx::{import_pptx, import_pptx_preview},
            render_html::render_page_html,
        };

        let dir = temp_dir("dark-background");
        let source = dir.join("source.pptx");
        write_pptx_package(&json!({
            "out_path": source,
            "deck": {"width": 960, "height": 540, "theme": {"colors": {"bg": "#16283C"}},
                "pages": [
                    {"background": {"type": "solid", "color": "#F1F5F980"}, "elements": []},
                    {"background": {"type": "solid", "color": "$bg"}, "elements": [
                        {"elementId": "title", "elementType": "text", "bounds": [40,40,600,100],
                         "content": {"text": "Night shift", "color": "#FFFFFF"}}
                    ]}
                ]}
        }))
        .expect("export dark slide");
        let root = dir.to_str().unwrap();
        let path = source.to_str().unwrap();
        let imported = import_pptx(path, root, "", None).unwrap();
        let report = import_pptx_preview(path, root, 2).unwrap();
        let page = &report["pages"][0]["data"];
        let rendered = render_page_html(
            960,
            540,
            root,
            &report["theme"],
            page,
            &HashMap::new(),
            "MiSans",
            "",
        );
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            imported["pages"][0]["data"]["background"]["color"],
            "#F1F5F980"
        );
        assert_eq!(
            imported["pages"][1]["data"]["background"]["color"],
            "#16283C"
        );
        let html = rendered["html"].as_str().unwrap();
        assert!(
            html.contains("Night shift") && html.contains("color:#FFFFFF"),
            "{html}"
        );
        assert!(html.contains("background:#16283C"), "{html}");
    }

    #[test]
    fn grouped_heading_survives_import_and_page_preview() {
        use super::super::{
            import_pptx::{import_pptx, import_pptx_preview},
            pptx_qa::inspect_pptx_package,
            render_html::render_page_html,
        };

        let dir = temp_dir("grouped-heading");
        let source = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/golden_documents/inputs/public/pptx_cjk_tables_charts_zenodo5089075.pptx"
        );
        let root = dir.to_str().unwrap();
        let preview = import_pptx_preview(source, root, 3).unwrap();
        let imported = import_pptx(source, root, "", None).unwrap();
        // Of 28 grouped headings, only the one on slide 8 is rotated.
        let headings = imported["pages"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|p| p["data"]["elements"].as_array().unwrap().windows(2))
            .filter(|pair| {
                pair[0]["shapeName"] == "roundRect"
                    && pair[1]["elementType"] == "text"
                    && matches!(pair[1]["elementId"].as_str(), Some("矩形 9" | "矩形 14"))
            })
            .count();
        assert_eq!(headings, 27);
        let skipped = imported["skipped"].as_array().unwrap();
        let on_slide = |n: usize| {
            skipped.iter().find(|s| s["slide"] == n).unwrap()["shapes"]
                .as_array()
                .unwrap()
        };
        assert!(on_slide(8).contains(&json!("组合 7(GROUP)")));
        assert_eq!(
            on_slide(9)
                .iter()
                .filter(|v| v.as_str().unwrap().ends_with("(custom geometry)"))
                .count(),
            62
        );
        let page = &preview["pages"][0]["data"];
        assert_eq!(page, &imported["pages"][2]["data"]);
        assert_eq!(preview["skipped"], json!([]));
        // The background spans the entire group. The text is inset in child coordinates.
        let background = &page["elements"][0];
        assert_eq!(background["shapeName"], "roundRect");
        assert_eq!(background["bounds"], json!([31.17, 14.92, 231.47, 60.88]));
        let heading = &page["elements"][1];
        assert_eq!(heading["bounds"], json!([35.74, 26.3, 209.89, 37.98]));
        assert!(heading["content"]["text"]
            .as_str()
            .unwrap()
            .contains("先行研究"));
        let rendered = render_page_html(
            960,
            540,
            root,
            &preview["theme"],
            page,
            &HashMap::new(),
            "MiSans",
            "",
        );
        let html = rendered["html"].as_str().unwrap();
        assert!(html.contains("left:35.74px;top:26.3px;width:209.89px;height:37.98px"));
        assert!(html.contains("先行研究"));

        // Editing the heading must leave its backing shape in place.
        let mut edited = page.clone();
        edited["elements"][1]["content"]["text"] = json!("Updated title");
        let out = dir.join("roundtrip.pptx");
        write_pptx_package(&json!({
            "out_path": out, "deck": {"width": 960, "height": 540, "pages": [edited]}
        }))
        .unwrap();
        let path = out.to_str().unwrap();
        let qa = inspect_pptx_package(path, Some(1));
        let roundtrip = import_pptx_preview(path, root, 1).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(qa["ok"], true, "{qa}");
        let elements = &roundtrip["pages"][0]["data"]["elements"];
        assert_eq!(elements[0]["bounds"], background["bounds"]);
        assert_eq!(elements[1]["bounds"], heading["bounds"]);
        assert!(elements[1]["content"]["text"]
            .as_str()
            .unwrap()
            .contains("Updated title"));
    }

    #[test]
    fn nested_groups_project_small_coordinates_and_preserve_paint_order() {
        use super::super::{
            import_pptx::import_pptx_preview,
            ooxml::{NS_A, NS_P, NS_R, NS_REL},
        };

        let mut zip = ZipWriter::new();
        let mut add = |name: &str, xml: String| zip.add_file(name, xml.as_bytes()).unwrap();
        add(
            "ppt/presentation.xml",
            format!(
                r#"<p:presentation xmlns:p="{NS_P}" xmlns:r="{NS_R}">
                <p:sldIdLst><p:sldId r:id="a"/></p:sldIdLst></p:presentation>"#
            ),
        );
        add(
            "ppt/_rels/presentation.xml.rels",
            format!(
                r#"<Relationships xmlns="{NS_REL}">
                <Relationship Id="a" Type="{NS_R}/slide" Target="slide.xml"/></Relationships>"#
            ),
        );
        let inner = r#"<p:grpSp><p:nvGrpSpPr><p:cNvPr name="inner"/></p:nvGrpSpPr>
            <p:grpSpPr><a:xfrm><a:off x="102" y="201"/><a:ext cx="8" cy="6"/>
                <a:chOff x="3" y="-2"/><a:chExt cx="4" cy="2"/></a:xfrm></p:grpSpPr>
            <p:sp><p:nvSpPr><p:cNvPr name="box"/></p:nvSpPr><p:spPr>
                <a:xfrm><a:off x="4" y="-1"/><a:ext cx="2" cy="1"/></a:xfrm>
                <a:prstGeom prst="rect"/></p:spPr></p:sp>
            <p:cxnSp><p:spPr><a:xfrm flipH="1"><a:off x="3" y="-2"/><a:ext cx="4" cy="0"/></a:xfrm>
                <a:prstGeom prst="line"/><a:ln w="25400"><a:solidFill><a:srgbClr val="112233"/>
                </a:solidFill></a:ln></p:spPr></p:cxnSp></p:grpSp>"#;
        let rotated = inner.replacen("<a:xfrm>", r#"<a:xfrm rot="5400000">"#, 1);
        let collapsed = inner.replace("<a:chExt cx=\"4\"", "<a:chExt cx=\"0\"");
        let hidden = inner.replace("name=\"inner\"", "hidden=\"1\"");
        add(
            "ppt/slide.xml",
            format!(
                r#"<p:sld xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:cSld><p:spTree>
            <p:grpSp><p:grpSpPr><a:xfrm><a:off x="127000" y="254000"/><a:ext cx="508000" cy="381000"/>
                <a:chOff x="100" y="200"/><a:chExt cx="20" cy="10"/></a:xfrm></p:grpSpPr>
                {inner}{rotated}{collapsed}{hidden}
                <p:sp><p:nvSpPr><p:cNvPr name="box"/></p:nvSpPr><p:spPr>
                    <a:xfrm><a:off x="101" y="205"/><a:ext cx="6" cy="2"/></a:xfrm>
                    <a:prstGeom prst="ellipse"/></p:spPr></p:sp>
            </p:grpSp></p:spTree></p:cSld></p:sld>"#
            ),
        );
        let dir = temp_dir("nested-groups");
        let path = dir.join("source.pptx");
        std::fs::write(&path, zip.finish().unwrap()).unwrap();
        let deck = import_pptx_preview(path.to_str().unwrap(), dir.to_str().unwrap(), 1).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let elements = deck["pages"][0]["data"]["elements"].as_array().unwrap();
        assert_eq!(elements.len(), 3);
        assert_eq!(elements[0]["bounds"], json!([18.0, 32.0, 8.0, 9.0]));
        assert_eq!(elements[1]["bounds"], json!([14.0, 22.0, 16.0, 2.0]));
        assert_eq!(elements[1]["points"], "16,1 0,1");
        assert_eq!(elements[2]["elementId"], "box-2");
        assert_eq!(elements[2]["bounds"], json!([12.0, 35.0, 12.0, 6.0]));
        assert_eq!(
            deck["skipped"][0]["shapes"],
            json!(["inner(GROUP)", "inner(GROUP)"])
        );
    }

    #[test]
    fn placeholder_bounds_survive_import_and_page_preview() {
        use super::super::{
            import_pptx::{import_pptx, import_pptx_preview},
            pptx_qa::inspect_pptx_package,
            render_html::render_page_html,
        };

        let dir = temp_dir("placeholder");
        let source = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/golden_documents/inputs/synthetic/pptx_200_slides.pptx"
        );
        let root = dir.to_str().unwrap();
        let preview = import_pptx_preview(source, root, 200).unwrap();
        let page = &preview["pages"][0]["data"];
        // Both the slide and its title-only layout defer the title bounds to the master.
        let expected = json!([36.0, 21.63, 648.0, 90.0]);
        assert_eq!(page["elements"][0]["bounds"], expected);
        let imported = import_pptx(source, root, "", None).unwrap();
        let pages = imported["pages"].as_array().unwrap();
        assert_eq!(pages.len(), 200);
        for slide in pages {
            let elements = slide["data"]["elements"].as_array().unwrap();
            assert_eq!(elements.len(), 1);
            assert_eq!(elements[0]["bounds"], expected);
        }
        assert_eq!(page, &pages[199]["data"]);
        let rendered = render_page_html(
            720,
            540,
            root,
            &preview["theme"],
            page,
            &HashMap::new(),
            "MiSans",
            "",
        );
        let html = rendered["html"].as_str().unwrap();
        assert!(html.contains("left:36.0px;top:21.63px;width:648.0px;height:90.0px"));
        assert!(html.contains("Slide 199"));
        assert!(!html.contains("Click to edit Master"));

        // Re-export uses a blank layout, so this box now needs its own transform.
        let out = dir.join("roundtrip.pptx");
        write_pptx_package(&json!({
            "out_path": out, "deck": {"width": 720, "height": 540, "pages": [page]}
        }))
        .unwrap();
        let path = out.to_str().unwrap();
        let qa = inspect_pptx_package(path, Some(1));
        let roundtrip = import_pptx_preview(path, root, 1).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(qa["ok"], true, "{qa}");
        assert_eq!(qa["editableTextBoxes"], 1);
        assert_eq!(
            roundtrip["pages"][0]["data"]["elements"][0]["bounds"],
            expected
        );
    }

    #[test]
    fn placeholder_bounds_follow_internal_links_and_respect_slide_overrides() {
        use super::super::{
            import_pptx::import_pptx,
            ooxml::{NS_A, NS_P, NS_R, NS_REL},
        };

        let shape = |idx: u32, x: Option<i32>| {
            let transform = x.map(|x| format!(
                r#"<a:xfrm><a:off x="{x}" y="0"/><a:ext cx="1270000" cy="254000"/></a:xfrm>"#
            )).unwrap_or_default();
            format!(
                r#"<p:sp><p:nvSpPr><p:nvPr><p:ph idx="{idx}"/></p:nvPr></p:nvSpPr>
                <p:spPr>{transform}</p:spPr>
                <p:txBody><a:p><a:r><a:t>Label {idx}</a:t></a:r></a:p></p:txBody></p:sp>"#
            )
        };
        let part = |tag: &str, shapes: String| {
            format!(
                r#"<p:{tag} xmlns:p="{NS_P}" xmlns:a="{NS_A}"><p:cSld><p:spTree>{shapes}</p:spTree></p:cSld></p:{tag}>"#
            )
        };
        let mut zip = ZipWriter::new();
        let mut add = |name: &str, xml: String| zip.add_file(name, xml.as_bytes()).unwrap();
        add(
            "ppt/presentation.xml",
            format!(
                r#"<p:presentation xmlns:p="{NS_P}" xmlns:r="{NS_R}">
            <p:sldIdLst><p:sldId r:id="a"/><p:sldId r:id="b"/></p:sldIdLst></p:presentation>"#
            ),
        );
        add(
            "ppt/_rels/presentation.xml.rels",
            format!(
                r#"<Relationships xmlns="{NS_REL}">
            <Relationship Id="a" Type="{NS_R}/slide" Target="a.xml"/>
            <Relationship Id="b" Type="{NS_R}/slide" Target="b.xml"/></Relationships>"#
            ),
        );
        add(
            "ppt/layout.xml",
            part(
                "sldLayout",
                shape(4, Some(12700)) + &shape(7, Some(25400)) + &shape(9, None),
            ),
        );
        add(
            "ppt/_rels/layout.xml.rels",
            format!(
                r#"<Relationships xmlns="{NS_REL}">
            <Relationship Id="m" Type="{NS_R}/slideMaster" Target="master.xml"/></Relationships>"#
            ),
        );
        add(
            "ppt/master.xml",
            part(
                "sldMaster",
                shape(1, Some(38100)).replace("<p:ph ", r#"<p:ph type="body" "#),
            ),
        );
        // Both targets resolve to the same ZIP entry if the importer ignores TargetMode.
        for (slide, mode, target) in [
            ("a", "Internal", "layout.xml"),
            ("b", "External", "ppt/layout.xml"),
        ] {
            add(
                &format!("ppt/{slide}.xml"),
                part("sld", shape(7, None) + &shape(4, Some(0)) + &shape(9, None)),
            );
            add(
                &format!("ppt/_rels/{slide}.xml.rels"),
                format!(
                    r#"<Relationships xmlns="{NS_REL}">
                <Relationship Id="l" Type="{NS_R}/slideLayout" Target="{target}" TargetMode="{mode}"/></Relationships>"#
                ),
            );
        }
        let dir = temp_dir("placeholder-links");
        let path = dir.join("source.pptx");
        std::fs::write(&path, zip.finish().unwrap()).unwrap();
        let deck = import_pptx(path.to_str().unwrap(), dir.to_str().unwrap(), "", None).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let bounds = |page: usize, i: usize| &deck["pages"][page]["data"]["elements"][i]["bounds"];
        assert_eq!(bounds(0, 0), &json!([2.0, 0.0, 100.0, 20.0]));
        assert_eq!(bounds(0, 1), &json!([0.0, 0.0, 100.0, 20.0]));
        assert_eq!(bounds(0, 2), &json!([3.0, 0.0, 100.0, 20.0]));
        let unresolved = json!([0.0, 0.0, 0.0, 0.0]);
        assert_eq!(bounds(1, 0), &unresolved);
        assert_eq!(bounds(1, 1), bounds(0, 1));
        assert_eq!(bounds(1, 2), &unresolved);
    }

    #[test]
    fn text_box_layout_survives_import_and_page_preview() {
        use super::super::{
            import_pptx::{import_pptx, import_pptx_preview},
            ooxml::{clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P},
            patch::apply_ops,
            pptx_qa::inspect_pptx_package,
            render_html::render_page_html,
        };

        let dir = temp_dir("text-layout");
        let source = dir.join("source.pptx");
        write_pptx_package(&json!({
            "out_path": source,
            "deck": {"pages": [{"elements": [
                {"elementId": "label", "elementType": "text", "bounds": [40,40,240,120],
                 "content": {"text": "Quarterly results", "align": ["right", "middle"],
                             "wrap": false, "fit": "shrink"}},
                {"elementId": "footer", "elementType": "text", "bounds": [40,480,600,120],
                 "content": {"text": "<p style=\"text-align:center\">Source</p><p>Annual report</p>",
                             "align": ["left", "bottom"], "fit": "resize"}}
            ]}]}
        }))
        .unwrap();
        let path = source.to_str().unwrap();
        let root = dir.to_str().unwrap();
        let imported = import_pptx(path, root, "", None).unwrap();
        let preview = import_pptx_preview(path, root, 1).unwrap();
        let page = &imported["pages"][0]["data"];
        assert_eq!(page, &preview["pages"][0]["data"]);
        let label = &page["elements"][0]["content"];
        assert_eq!(label["align"], json!(["right", "middle"]));
        assert_eq!(label["wrap"], false);
        assert_eq!(label["fit"], "shrink");

        let rendered = render_page_html(
            1280,
            720,
            root,
            &preview["theme"],
            page,
            &HashMap::new(),
            "MiSans",
            "",
        );
        let html = rendered["html"].as_str().unwrap();
        assert!(html.contains("align-items:center"));
        assert!(html.contains("white-space:nowrap"));
        assert!(html.contains("align-items:flex-end"));

        // An alignment edit must reach the paragraph without moving the label vertically.
        let edited = apply_ops(
            root,
            page,
            &[json!({
                "op": "set_style", "target": "label", "props": {"align": "center"}
            })],
        );
        assert_eq!(edited["errors"], json!([]));
        let out = dir.join("edited.pptx");
        write_pptx_package(&json!({"out_path": out, "deck": {"pages": [edited["raw"]]}})).unwrap();
        let qa = inspect_pptx_package(out.to_str().unwrap(), Some(1));
        let bytes = std::fs::read(out).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(qa["ok"], true, "{qa}");
        let entry = parse_zip_directory(&bytes)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "ppt/slides/slide1.xml")
            .unwrap();
        let raw = read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap();
        let slide = parse_xml_strict(&raw).unwrap();
        let mut bodies = Vec::new();
        slide.iter_tag(&clark(NS_P, "txBody"), &mut bodies);
        assert_eq!(bodies.len(), 2);
        let label_pr = bodies[0].find_direct(&clark(NS_A, "bodyPr")).unwrap();
        assert_eq!(label_pr.get_attr("anchor"), Some("ctr"));
        assert_eq!(label_pr.get_attr("wrap"), Some("none"));
        assert!(label_pr.find_direct(&clark(NS_A, "normAutofit")).is_some());
        let footer_pr = bodies[1].find_direct(&clark(NS_A, "bodyPr")).unwrap();
        assert_eq!(footer_pr.get_attr("anchor"), Some("b"));
        assert_eq!(footer_pr.get_attr("wrap"), Some("square"));
        assert!(footer_pr.find_direct(&clark(NS_A, "spAutoFit")).is_some());
        let mut paragraphs = Vec::new();
        slide.iter_tag(&clark(NS_A, "pPr"), &mut paragraphs);
        let alignments: Vec<_> = paragraphs
            .iter()
            .map(|p| p.get_attr("algn").unwrap())
            .collect();
        assert_eq!(alignments, ["ctr", "ctr", "l"]);
    }

    #[test]
    fn multiline_text_roundtrips_in_text_boxes_and_table_cells() {
        use super::super::import_pptx::import_pptx;
        use super::super::ooxml::{
            clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
        };

        let dir = temp_dir("multiline");
        let source = dir.join("source.pptx");
        let text = "<p></p><p><strong>東京</strong> <em>R&amp;D</em><br/>続き</p><p></p><p>Next</p><p></p>";
        write_pptx_package(&json!({
            "out_path": source,
            "deck": {"pages": [{"elements": [
                {"elementId": "title", "elementType": "text", "bounds": [40,40,600,200],
                 "content": {"text": text}},
                {"elementId": "cell", "elementType": "table", "bounds": [40,300,600,200],
                 "rows": [[{"text": text}]]}
            ]}]}
        }))
        .expect("write source");
        let imported = import_pptx(source.to_str().unwrap(), dir.to_str().unwrap(), "", None)
            .expect("import source");
        let mut page = imported["pages"][0]["data"].clone();
        let elements = &page["elements"];
        for content in [&elements[0]["content"], &elements[1]["rows"][0][0]] {
            assert!(content["text"].as_str().unwrap().contains("<br/>"));
        }
        page["motion"] = json!({"reveal": ["title"]});
        let out = dir.join("roundtrip.pptx");
        let result = write_pptx_package(&json!({"out_path": out, "deck": {"pages": [page]}}))
            .expect("write imported page");
        let qa = crate::slides::pptx_qa::inspect_pptx_package(out.to_str().unwrap(), Some(1));
        let bytes = std::fs::read(&out).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(qa["ok"], true, "{qa}");
        let entry = parse_zip_directory(&bytes)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "ppt/slides/slide1.xml")
            .unwrap();
        let raw = read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap();
        let slide = parse_xml_strict(&raw).unwrap();
        for ns in [NS_P, NS_A] {
            let body = slide.find_descendant(&clark(ns, "txBody")).unwrap();
            let paragraphs = body.findall_direct(&clark(NS_A, "p"));
            let lines: Vec<_> = paragraphs
                .iter()
                .map(|p| {
                    let mut line = String::new();
                    for child in &p.children {
                        if child.tag == clark(NS_A, "br") {
                            line.push('\n');
                        } else if let Some(t) = child.find_direct(&clark(NS_A, "t")) {
                            line.push_str(&t.text);
                        }
                    }
                    line
                })
                .collect();
            assert_eq!(lines, ["", "東京 R&D\n続き", "", "Next", ""], "{ns}");
            assert_eq!(paragraphs[1].findall_direct(&clark(NS_A, "br")).len(), 1);
        }
        assert_eq!(result["motion"]["buildSteps"], 2);
        let mut ranges = Vec::new();
        slide.iter_tag(&clark(NS_P, "pRg"), &mut ranges);
        let targets: BTreeSet<_> = ranges.iter().map(|r| r.get_attr("st").unwrap()).collect();
        assert_eq!(targets, BTreeSet::from(["1", "3"]));
    }

    #[test]
    fn writes_qa_valid_package_and_roundtrips_through_import_and_geometry() {
        use super::super::import_pptx::{import_pptx, pptx_geometry, pptx_template_metadata};
        use super::super::ooxml::{
            clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
        };

        let dir = temp_dir("roundtrip");
        let media_dir = dir.join("media");
        std::fs::create_dir_all(&media_dir).expect("media dir");
        // Write a real 2x2 PNG image on disk to verify media embedding & extraction roundtrip.
        let img = image::RgbaImage::from_pixel(2, 2, image::Rgba([22, 40, 60, 255]));
        let img_path = media_dir.join("badge.png");
        img.save(&img_path).expect("save png");

        let out = dir.join("deck.pptx");
        let payload = json!({
            "out_path": out.to_string_lossy(),
            "transition": "fade",
            "chart_font": "MiSans",
            "deck": {
                "width": 1280,
                "height": 720,
                "root": dir.to_string_lossy(),
                "theme": {"colors": {"bg": "#FFFFFF", "ink": "#111111", "primary": "#16283C"}},
                "pages": [{
                    "path": "pages/1.page",
                    "pageType": "content",
                    "background": {"type": "solid", "color": "#FFFFFF"},
                    "elements": [
                        {
                            "elementId": "headline",
                            "elementType": "text",
                            "bounds": [80, 80, 800, 120],
                            "content": {"text": "Editable &amp; <strong style=\"color:#16283C\">Verified</strong>"}
                        },
                        {
                            "elementId": "cells",
                            "elementType": "table",
                            "bounds": [80, 240, 600, 160],
                            "columnWidths": [0.5, 0.5],
                            "rowHeights": [0.5, 0.5],
                            "rows": [
                                [{"text": "Metric"}, {"text": "Value"}],
                                [{"text": "Recall"}, {"text": "94.2%"}]
                            ]
                        },
                        {
                            "elementId": "badge",
                            "elementType": "image",
                            "bounds": [760, 240, 200, 200],
                            "src": "media/badge.png"
                        }
                    ],
                    "notes": "Speaker note: 94.2% recall"
                }]
            }
        });

        let res = write_pptx_package(&payload).expect("write package");
        assert_eq!(res["font"]["typefaces"], json!(0));

        // Parse real ZIP directory and XML parts (not lossy UTF-8 substring scanning).
        let bytes = std::fs::read(&out).expect("package bytes");
        let entries = parse_zip_directory(&bytes).expect("valid zip");
        let entry_map: std::collections::HashMap<&str, &super::super::ooxml::ZipEntry> =
            entries.iter().map(|e| (e.name.as_str(), e)).collect();
        for part in [
            "[Content_Types].xml",
            "_rels/.rels",
            "ppt/presentation.xml",
            "ppt/slides/slide1.xml",
            "ppt/slides/_rels/slide1.xml.rels",
            "ppt/notesSlides/notesSlide1.xml",
        ] {
            let entry = entry_map
                .get(part)
                .unwrap_or_else(|| panic!("missing OOXML part {part}"));
            let raw = read_zip_entry(&bytes, entry, 8 * 1024 * 1024).expect("read part");
            let doc = parse_xml_strict(&raw).expect("valid strict XML");
            if part == "ppt/slides/slide1.xml" {
                assert_eq!(doc.tag, clark(NS_P, "sld"));
            } else if part == "ppt/notesSlides/notesSlide1.xml" {
                assert_eq!(doc.tag, clark(NS_P, "notes"));
                let mut nodes = Vec::new();
                doc.iter_tag(&clark(NS_A, "t"), &mut nodes);
                let note_texts: Vec<String> = nodes.into_iter().map(|n| n.text.clone()).collect();
                assert!(
                    note_texts
                        .iter()
                        .any(|t| t.contains("Speaker note: 94.2% recall")),
                    "notes XML missing speaker note: {note_texts:?}"
                );
            }
        }
        assert!(
            entries
                .iter()
                .any(|e| e.name.starts_with("ppt/media/") && e.name.ends_with(".png")),
            "expected embedded png part in ZIP"
        );

        // Full QA inspection passes with exact editable counts.
        let out_str = out.to_str().expect("utf-8 path");
        let qa = crate::slides::pptx_qa::inspect_pptx_package(out_str, Some(1));
        assert_eq!(qa["ok"], json!(true), "QA findings: {qa}");
        assert_eq!(qa["slides"], json!(1));
        assert_eq!(qa["editableTextBoxes"], json!(1));
        assert_eq!(qa["nativeTables"], json!(1));

        // Roundtrip through import_pptx, pptx_geometry, and pptx_template_metadata.
        let import_dir = dir.join("imported");
        let imported = import_pptx(
            out_str,
            import_dir.to_str().expect("utf-8"),
            "Roundtrip Deck",
            None,
        )
        .expect("import_pptx");
        assert_eq!(imported["manifest"]["title"], json!("Roundtrip Deck"));
        assert_eq!(imported["manifest"]["size"], json!([1280, 720]));
        let pages = imported["pages"].as_array().expect("pages array");
        assert_eq!(pages.len(), 1);
        let elements = pages[0]["data"]["elements"].as_array().expect("elements");
        let text_el = elements
            .iter()
            .find(|e| e["elementType"] == "text")
            .expect("imported textbox");
        let text_html = text_el["content"]["text"].as_str().expect("text string");
        assert!(text_html.contains("Editable &amp;"), "{text_html}");
        assert!(text_html.contains("Verified"), "{text_html}");
        assert_eq!(text_el["bounds"], json!([80.0, 80.0, 800.0, 120.0]));

        let table_el = elements
            .iter()
            .find(|e| e["elementType"] == "table")
            .expect("imported table");
        assert_eq!(table_el["rows"][0][0]["text"], json!("Metric"));
        assert_eq!(table_el["rows"][1][1]["text"], json!("94.2%"));

        let image_el = elements
            .iter()
            .find(|e| e["elementType"] == "image")
            .expect("imported image");
        let extracted_rel = image_el["src"].as_str().expect("image src");
        assert!(
            import_dir.join(extracted_rel).is_file(),
            "extracted image missing: {extracted_rel}"
        );

        let geom = pptx_geometry(out_str).expect("pptx_geometry");
        assert_eq!(geom["pageCount"], json!(1));
        assert_eq!(geom["width"], json!(1280.0));
        assert_eq!(geom["height"], json!(720.0));

        let meta = pptx_template_metadata(out_str).expect("pptx_template_metadata");
        assert_eq!(meta["source_pages"], json!(1));
        assert_eq!(meta["size"], json!([1280, 720]));

        std::fs::remove_dir_all(&dir).expect("cleanup");
    }
}
