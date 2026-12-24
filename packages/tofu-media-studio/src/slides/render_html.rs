use crate::common::{
    fmt_g, html_escape, is_east_asian_wide, py_float_str, py_str, py_str_or_empty,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::f64::consts::PI;
use std::sync::OnceLock;

use super::components::expand_page_components;
use super::pptd::{
    cell_content, chart_series_palette, element_backdrop_color, readable_text_colors,
    resolve_color, resolve_media, shared_value_max, table_rows, table_style, text_style,
    DEFAULT_HEIGHT, DEFAULT_WIDTH,
};
use super::richtext::{has_rich_markup, plain_paragraphs};

pub const ARROWHEAD_LENGTH: f64 = 8.0;

fn safe_font_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z0-9 _-]+$").expect("valid regex"))
}

fn hex8_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^#[0-9a-fA-F]{8}$").expect("valid regex"))
}

fn token_in_style_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\$([A-Za-z0-9_-]+)").expect("valid regex"))
}

fn font_family_in_html_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"font-family:\s*'?([A-Za-z0-9 _-]+?)'?\s*(?:;|"|$)"#).expect("valid regex")
    })
}

fn icon_path(name: &str) -> Option<&'static str> {
    match name {
        "fas:lightbulb" => Some("M272 96c-78.6 0-144 64.5-144 144 0 45.3 21.8 86.7 56 112l0 32c0 8.8 7.2 16 16 16l96 0c8.8 0 16-7.2 16-16l0-32c34.2-25.3 56-66.7 56-112 0-79.5-65.4-144-144-144zM208 416l0 16c0 26.5 21.5 48 48 48s48-21.5 48-48l0-16-96 0z"),
        "fas:check" => Some("M441 103c9.4 9.4 9.4 24.6 0 33.9L209 369c-9.4 9.4-24.6 9.4-33.9 0L7 201c-9.4-9.4-9.4-24.6 0-33.9s24.6-9.4 33.9 0l151 151L407 103c9.4-9.4 24.6-9.4 33.9 0z"),
        "fas:star" => Some("M256 23l70 162 178 14-136 114 40 174-152-100-152 100 40-174L-12 199l178-14z"),
        "fas:rocket" => Some("M224 32c-89 26-152 118-152 224l48 32 24 88 48 32c40 8 80 8 120 0l48-32 24-88 48-32c0-106-63-198-152-224zm32 192a40 40 0 1 0 0-80 40 40 0 0 0 0 80zM96 384l-64 96 96-64z"),
        "fas:gear" => Some("M256 168a88 88 0 1 0 0 176 88 88 0 0 0 0-176zm0-40a128 128 0 1 1 0 256 128 128 0 0 1 0-256zm-24-96h48l8 56 40 16 48-24 24 40-32 40 8 40 56 16v48l-56 16-8 40 32 40-24 40-48-24-40 16-8 56h-48l-8-56-40-16-48 24-24-40 32-40-8-40-56-16v-48l56-16 8-40-32-40 24-40 48 24 40-16z"),
        "fas:shield" => Some("M256 0l192 80v160c0 120-80 224-192 272C144 464 64 360 64 240V80z"),
        "fas:users" => Some("M96 128a64 64 0 1 1 128 0 64 64 0 1 1 -128 0zm-96 256c0-53 43-96 96-96h128c53 0 96 43 96 96v32c0 35-29 64-64 64H96c-35 0-64-29-64-64zm288-256a48 48 0 1 1 96 0 48 48 0 1 1 -96 0z"),
        "fas:book" => Some("M96 32h288c35 0 64 29 64 64v320c0 35-29 64-64 64H96c-35 0-64-29-64-64V96c0-35 29-64 64-64zm32 96v32h192v-32z"),
        "fas:arrow-right" => Some("M438 239c9-9 9-25 0-34L310 77c-9-9-25-9-34 0s-9 25 0 34l71 71H48c-13 0-24 11-24 24s11 24 24 24h299l-71 71c-9 9-9 25 0 34s25 9 34 0l128-128z"),
        "fas:chart-line" => Some("M64 64c0-18-14-32-32-32S0 46 0 64v320c0 53 43 96 96 96h352c18 0 32-14 32-32s-14-32-32-32H96c-18 0-32-14-32-32zm384 54c13-13 13-33 0-46s-33-13-46 0L288 186l-62-62c-13-13-33-13-46 0L76 228c-13 13-13 33 0 46s33 13 46 0l81-81 62 62c13 13 33 13 46 0z"),
        "fas:globe" => Some("M256 0a256 256 0 1 0 0 512 256 256 0 0 0 0-512zm97 384c-29 8-61 12-97 12s-68-4-97-12c-9-32-15-76-15-128s6-96 15-128c29-8 61-12 97-12s68 4 97 12c9 32 15 76 15 128s-6 96-15 128z"),
        "fas:heart" => Some("M256 480S32 360 32 192c0-71 55-128 124-128 44 0 83 23 100 58 17-35 56-58 100-58 69 0 124 57 124 128 0 168-224 288-224 288z"),
        "fas:flag" => Some("M64 32c18 0 32 14 32 32v320c0 18-14 32-32 32S32 402 32 384V64c0-18 14-32 32-32zm64 32h256l-48 96 48 96H128z"),
        "fas:lock" => Some("M144 128v64h160v-64c0-44-36-80-80-80s-80 36-80 80zm-64 64v64c-26 0-48 22-48 48v128c0 26 22 48 48 48h288c26 0 48-22 48-48V304c0-26-22-48-48-48v-64c0-71-57-128-128-128S80 121 80 192z"),
        "fas:search" => Some("M368 208a160 160 0 1 0 -320 0 160 160 0 1 0 320 0zm-29 173l-83 83c-13 13-33 13-46 0s-13-33 0-46l83-83c13-13 33-13 46 0s13 33 0 46z"),
        _ => None,
    }
}

fn val_f64(v: &Value, default: f64) -> f64 {
    match v {
        Value::Number(n) => n.as_f64().unwrap_or(default),
        Value::String(s) => s.trim().parse::<f64>().unwrap_or(default),
        Value::Bool(true) => 1.0,
        Value::Bool(false) => 0.0,
        _ => default,
    }
}

fn val_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn bounds_4(el: &Value) -> Option<[f64; 4]> {
    let arr = el.get("bounds")?.as_array()?;
    if arr.len() < 4 {
        return None;
    }
    Some([
        val_f64(&arr[0], 0.0),
        val_f64(&arr[1], 0.0),
        val_f64(&arr[2], 0.0),
        val_f64(&arr[3], 0.0),
    ])
}

fn css_color(value: &Value, theme: &Value, default: &str) -> String {
    let v = resolve_color(value, theme, default);
    if hex8_re().is_match(&v) {
        let r = u8::from_str_radix(&v[1..3], 16).unwrap_or(0);
        let g = u8::from_str_radix(&v[3..5], 16).unwrap_or(0);
        let b = u8::from_str_radix(&v[5..7], 16).unwrap_or(0);
        let a = u8::from_str_radix(&v[7..9], 16).unwrap_or(255) as f64 / 255.0;
        return format!("rgba({r},{g},{b},{a:.3})");
    }
    v
}

pub fn gradient_css(fill: &Value, theme: &Value) -> String {
    let parts: Vec<String> = fill
        .get("stops")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter(|s| s.is_object())
                .map(|s| {
                    let c = css_color(s.get("color").unwrap_or(&Value::Null), theme, "transparent");
                    let pos = val_f64(s.get("position").unwrap_or(&json!(0)), 0.0).clamp(0.0, 1.0)
                        * 100.0;
                    format!("{c} {pos:.1}%")
                })
                .collect()
        })
        .unwrap_or_default();
    let joined = parts.join(", ");
    if fill.get("gradientType").and_then(Value::as_str) == Some("radial") {
        return format!("radial-gradient(circle, {joined})");
    }
    let raw_ang = val_f64(fill.get("angle").unwrap_or(&json!(0)), 0.0);
    let angle = (raw_ang + 90.0).rem_euclid(360.0);
    format!("linear-gradient({angle:.1}deg, {joined})")
}

fn fill_css(fill: &Value, theme: &Value, deck_root: &str) -> Result<String, String> {
    let Some(obj) = fill.as_object() else {
        return Ok(String::new());
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("solid") => Ok(css_color(
            obj.get("color").unwrap_or(&Value::Null),
            theme,
            "transparent",
        )),
        Some("gradient") => Ok(gradient_css(fill, theme)),
        Some("image") => {
            let raw_src = py_str_or_empty(obj.get("src"));
            let src = resolve_media(deck_root, &Value::String(raw_src)).map_err(|e| e.message)?;
            if src.starts_with("http") || src.starts_with("data:") {
                Ok(format!("url(\"{src}\")"))
            } else {
                Ok(format!("url(\"file://{src}\")"))
            }
        }
        _ => Ok(String::new()),
    }
}

fn background_css(fill: &Value, theme: &Value, deck_root: &str) -> Result<String, String> {
    if let Some(obj) = fill.as_object() {
        if obj.get("type").and_then(Value::as_str) == Some("image") {
            let raw_src = py_str_or_empty(obj.get("src"));
            let src = resolve_media(deck_root, &Value::String(raw_src)).map_err(|e| e.message)?;
            let url = if src.starts_with("http") || src.starts_with("data:") {
                src
            } else {
                format!("file://{src}")
            };
            let mode = obj
                .get("fit")
                .and_then(|f| f.get("mode"))
                .and_then(Value::as_str)
                .unwrap_or("cover");
            let size = match mode {
                "contain" => "contain",
                "fill" => "100% 100%",
                _ => "cover",
            };
            let op = val_f64(obj.get("opacity").unwrap_or(&json!(1)), 1.0);
            let extra = if op < 1.0 {
                format!(";opacity:{op:.3}")
            } else {
                String::new()
            };
            return Ok(format!(
                "background:url(\"{}\") center/{size} no-repeat{extra}",
                html_escape(&url, true)
            ));
        }
    }
    let css = fill_css(fill, theme, deck_root)?;
    if css.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("background:{css}"))
    }
}

fn shadow_css(shadow: &Value, theme: &Value, is_text: bool) -> String {
    let Some(obj) = shadow.as_object() else {
        return String::new();
    };
    let blur = val_f64(obj.get("blur").unwrap_or(&json!(0)), 0.0);
    let offset = obj.get("offset").and_then(Value::as_array);
    let ox = offset
        .and_then(|a| a.first())
        .map(py_str)
        .unwrap_or_else(|| "0".to_string());
    let oy = offset
        .and_then(|a| a.get(1))
        .map(py_str)
        .unwrap_or_else(|| "0".to_string());
    let color = css_color(
        obj.get("color").unwrap_or(&Value::Null),
        theme,
        "rgba(0,0,0,.3)",
    );
    let blur_s = py_float_str(blur);
    if is_text {
        format!("text-shadow:{ox}px {oy}px {blur_s}px {color}")
    } else {
        format!("filter:drop-shadow({ox}px {oy}px {blur_s}px {color})")
    }
}

fn resolve_inline_tokens(text: &str, theme: &Value) -> String {
    token_in_style_re()
        .replace_all(text, |caps: &regex::Captures| {
            let full = caps.get(0).map(|m| m.as_str()).unwrap_or_default();
            resolve_color(&Value::String(full.to_string()), theme, full)
        })
        .into_owned()
}

pub fn rich_html(raw: &str, theme: &Value) -> String {
    let resolved = resolve_inline_tokens(raw, theme);
    if has_rich_markup(&resolved) {
        return resolved;
    }
    plain_paragraphs(&resolved)
        .map(|line| format!("<p>{}</p>", html_escape(line, true)))
        .collect()
}

fn lookup_canonical_font(raw: &str, font_map: &HashMap<String, String>) -> String {
    let cand = font_map.get(raw).map(String::as_str).unwrap_or(raw);
    if safe_font_re().is_match(cand) {
        cand.to_string()
    } else {
        "MiSans".to_string()
    }
}

fn text_div(
    el: &Value,
    theme: &Value,
    font_map: &HashMap<String, String>,
) -> Result<String, String> {
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let content = el.get("content").unwrap_or(&Value::Null);
    let st = text_style(content, theme);
    let align_arr = content.get("align").and_then(Value::as_array);
    let halign = align_arr
        .and_then(|a| a.first())
        .and_then(Value::as_str)
        .unwrap_or("left");
    let valign = align_arr
        .and_then(|a| a.get(1))
        .and_then(Value::as_str)
        .unwrap_or("top");
    let justify = match halign {
        "center" => "center",
        "right" => "flex-end",
        _ => "flex-start",
    };
    let items = match valign {
        "middle" => "center",
        "bottom" => "flex-end",
        _ => "flex-start",
    };
    let text_align = match halign {
        "center" => "center",
        "right" => "right",
        "justify" | "distributed" => "justify",
        _ => "left",
    };
    let raw_fam = match st.get("fontFamily") {
        Some(Value::Object(m)) => m
            .get("ea")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                m.get("latin")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("MiSans")
            .to_string(),
        Some(Value::String(s)) if !s.is_empty() => s.clone(),
        _ => "MiSans".to_string(),
    };
    let fam = lookup_canonical_font(&raw_fam, font_map);
    let fs = val_f64(st.get("fontSize").unwrap_or(&json!(18)), 18.0);
    let fs_eff = if fs == 0.0 { 18.0 } else { fs };
    let lh_str = match st.get("lineHeight") {
        Some(v) if val_truthy(v) => py_str(v),
        _ => "1".to_string(),
    };
    let mut style = vec![
        format!("font-size:{}px", py_float_str(fs_eff)),
        format!(
            "color:{}",
            css_color(st.get("color").unwrap_or(&Value::Null), theme, "#000")
        ),
        format!("font-family:'{}',sans-serif", html_escape(&fam, true)),
        format!(
            "font-weight:{}",
            if st.get("bold").is_some_and(val_truthy) {
                700
            } else {
                400
            }
        ),
        format!(
            "font-style:{}",
            if st.get("italic").is_some_and(val_truthy) {
                "italic"
            } else {
                "normal"
            }
        ),
        format!("text-align:{text_align}"),
        format!("line-height:{lh_str}"),
        "width:100%".to_string(),
    ];
    if let Some(v) = st.get("lineHeightPx").filter(|v| val_truthy(v)) {
        style.push(format!("line-height:{}px", py_float_str(val_f64(v, 0.0))));
    }
    if let Some(v) = st.get("letterSpacing").filter(|v| val_truthy(v)) {
        style.push(format!(
            "letter-spacing:{}px",
            py_float_str(val_f64(v, 0.0))
        ));
    }
    if let Some(v) = st.get("marginTop").filter(|v| val_truthy(v)) {
        style.push(format!("margin-top:{}px", py_float_str(val_f64(v, 0.0))));
    }
    if let Some(v) = st.get("backgroundColor").filter(|v| val_truthy(v)) {
        style.push(format!(
            "background-color:{}",
            css_color(v, theme, "transparent")
        ));
    }
    if let Some(grad) = content.get("gradient").filter(|v| val_truthy(v)) {
        let g = gradient_css(grad, theme);
        style.push(format!("background:{g}"));
        style.push("-webkit-background-clip:text".to_string());
        style.push("background-clip:text".to_string());
        style.push("color:transparent".to_string());
    }
    if let Some(sh) = content.get("shadow").filter(|v| val_truthy(v)) {
        style.push(shadow_css(sh, theme, true));
    }
    let wrap = content.get("wrap").map(val_truthy).unwrap_or(true);
    if !wrap {
        style.push("white-space:nowrap".to_string());
    }
    if content.get("textDirection").and_then(Value::as_str) == Some("vertical") {
        style.push("writing-mode:vertical-rl".to_string());
    }
    let mut outer = vec![
        format!("left:{}px", py_float_str(x)),
        format!("top:{}px", py_float_str(y)),
        format!("width:{}px", py_float_str(w)),
        format!("height:{}px", py_float_str(h)),
        "display:flex".to_string(),
        format!("justify-content:{justify}"),
        format!("align-items:{items}"),
    ];
    if let Some(rot) = el.get("rotation").filter(|v| val_truthy(v)) {
        outer.push(format!(
            "transform:rotate({}deg)",
            py_float_str(val_f64(rot, 0.0))
        ));
    }
    if let Some(op) = el.get("opacity").filter(|v| !v.is_null()) {
        let opf = val_f64(op, 1.0);
        if opf < 1.0 {
            outer.push(format!("opacity:{opf:.3}"));
        }
    }
    let raw_text = py_str_or_empty(content.get("text"));
    let body = rich_html(&raw_text, theme);
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    let allow = if el.get("allowOverlap").and_then(Value::as_bool) == Some(true) {
        "true"
    } else {
        "false"
    };
    Ok(format!(
        "<div class=\"el text\" data-element-id=\"{eid}\" data-allow-overlap=\"{allow}\" style=\"{}\"><div style=\"{}\">{body}</div></div>",
        outer.join(";"),
        style.join(";")
    ))
}

fn shape_path(name: &str, w: f64, h: f64, adjustments: Option<&[f64]>) -> String {
    let adj = adjustments
        .and_then(|a| a.first().copied())
        .map(|v| v / 100000.0)
        .unwrap_or(0.5);
    let ws = py_float_str(w);
    let hs = py_float_str(h);
    match name {
        "rect" => format!("M0,0 H{ws} V{hs} H0 Z"),
        "roundRect" => {
            let r_fac = adjustments
                .and_then(|a| a.first().copied())
                .map(|v| v / 100000.0)
                .unwrap_or(0.16667);
            let r = w.min(h) * r_fac;
            let rs = py_float_str(r);
            let wr = py_float_str(w - r);
            let hr = py_float_str(h - r);
            format!(
                "M{rs},0 H{wr} Q{ws},0 {ws},{rs} V{hr} Q{ws},{hs} {wr},{hs} H{rs} Q0,{hs} 0,{hr} V{rs} Q0,0 {rs},0 Z"
            )
        }
        "ellipse" => format!(
            "M{},0 A{},{} 0 1 1 {},0 Z",
            py_float_str(w / 2.0),
            py_float_str(w / 2.0),
            py_float_str(h / 2.0),
            py_float_str(w / 2.0 - 0.01)
        ),
        "triangle" => format!("M{},0 L{ws},{hs} L0,{hs} Z", py_float_str(w * adj)),
        "diamond" => format!(
            "M{},0 L{ws},{} L{},{hs} L0,{} Z",
            py_float_str(w / 2.0),
            py_float_str(h / 2.0),
            py_float_str(w / 2.0),
            py_float_str(h / 2.0)
        ),
        "homePlate" => {
            let c = w * adj;
            let wc = py_float_str(w - c);
            format!("M0,0 H{wc} L{ws},{} L{wc},{hs} H0 Z", py_float_str(h / 2.0))
        }
        "chevron" => {
            let c = w * adj;
            let wc = py_float_str(w - c);
            let h2 = py_float_str(h / 2.0);
            format!(
                "M0,0 H{wc} L{ws},{h2} L{wc},{hs} H0 L{},{h2} Z",
                py_float_str(c)
            )
        }
        "donut" => {
            let r_out = w.min(h) / 2.0;
            let r_in = if let Some(first) = adjustments.and_then(|a| a.first().copied()) {
                r_out * (1.0 - first / 100000.0)
            } else {
                r_out * 0.75
            };
            let cx = w / 2.0;
            let cy = h / 2.0;
            format!(
                "M{},{} A{},{} 0 1 1 {},{} Z M{},{} A{},{} 0 1 0 {},{} Z",
                py_float_str(cx),
                py_float_str(cy - r_out),
                py_float_str(r_out),
                py_float_str(r_out),
                py_float_str(cx - 0.01),
                py_float_str(cy - r_out),
                py_float_str(cx),
                py_float_str(cy - r_in),
                py_float_str(r_in),
                py_float_str(r_in),
                py_float_str(cx + 0.01),
                py_float_str(cy - r_in),
            )
        }
        "rightArrow" => {
            let sw = adjustments
                .and_then(|a| a.first().copied())
                .unwrap_or(50000.0)
                / 100000.0;
            let hl = adjustments
                .and_then(|a| a.get(1).copied())
                .unwrap_or(50000.0)
                / 100000.0;
            let shaft = h * sw;
            let head = w * hl;
            let y0 = (h - shaft) / 2.0;
            format!(
                "M0,{} H{} V0 L{ws},{} L{},{hs} V{} H0 Z",
                py_float_str(y0),
                py_float_str(w - head),
                py_float_str(h / 2.0),
                py_float_str(w - head),
                py_float_str(y0 + shaft),
            )
        }
        "star5" => {
            let cx = w / 2.0;
            let cy = h / 2.0;
            let r = w.min(h) / 2.0;
            let pts: Vec<String> = (0..10)
                .map(|i| {
                    let rr = if i % 2 == 0 { r } else { r * 0.382 };
                    let a = -PI / 2.0 + (i as f64) * PI / 5.0;
                    format!("{:.2},{:.2}", cx + rr * a.cos(), cy + rr * a.sin())
                })
                .collect();
            format!("M{} Z", pts.join(" L"))
        }
        _ => format!("M0,0 H{ws} V{hs} H0 Z"),
    }
}

fn svg_fill_defs(
    fill: &Value,
    theme: &Value,
    deck_root: &str,
    gid: &str,
) -> Result<(String, String), String> {
    let Some(obj) = fill.as_object() else {
        return Ok((String::new(), "none".to_string()));
    };
    match obj.get("type").and_then(Value::as_str) {
        Some("solid") => Ok((
            String::new(),
            css_color(
                obj.get("color").unwrap_or(&Value::Null),
                theme,
                "transparent",
            ),
        )),
        Some("gradient") => {
            let stops: String = obj
                .get("stops")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter(|s| s.is_object())
                        .map(|s| {
                            let pos = val_f64(s.get("position").unwrap_or(&json!(0)), 0.0)
                                .clamp(0.0, 1.0)
                                * 100.0;
                            let col = css_color(
                                s.get("color").unwrap_or(&Value::Null),
                                theme,
                                "transparent",
                            );
                            format!("<stop offset=\"{pos:.1}%\" stop-color=\"{col}\"/>")
                        })
                        .collect()
                })
                .unwrap_or_default();
            let ang = val_f64(obj.get("angle").unwrap_or(&json!(0)), 0.0).to_radians();
            let x2 = 0.5 + 0.5 * ang.cos();
            let y2 = 0.5 + 0.5 * ang.sin();
            let x1 = 1.0 - x2;
            let y1 = 1.0 - y2;
            let grad = if obj.get("gradientType").and_then(Value::as_str) == Some("radial") {
                format!("<radialGradient id=\"{gid}\">{stops}</radialGradient>")
            } else {
                format!(
                    "<linearGradient id=\"{gid}\" x1=\"{x1:.3}\" y1=\"{y1:.3}\" x2=\"{x2:.3}\" y2=\"{y2:.3}\">{stops}</linearGradient>"
                )
            };
            Ok((grad, format!("url(#{gid})")))
        }
        Some("image") => {
            let raw_src = py_str_or_empty(obj.get("src"));
            let src = resolve_media(deck_root, &Value::String(raw_src)).map_err(|e| e.message)?;
            let href = if src.starts_with("http") || src.starts_with("data:") {
                src
            } else {
                format!("file://{src}")
            };
            Ok((
                format!(
                    "<pattern id=\"{gid}\" width=\"100%\" height=\"100%\" patternContentUnits=\"objectBoundingBox\"><image href=\"{}\" width=\"1\" height=\"1\" preserveAspectRatio=\"xMidYMid slice\"/></pattern>",
                    html_escape(&href, true)
                ),
                format!("url(#{gid})"),
            ))
        }
        _ => Ok((String::new(), "none".to_string())),
    }
}

fn shape_div(el: &Value, deck_root: &str, theme: &Value, idx: usize) -> Result<String, String> {
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let name = el
        .get("shapeName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("rect");
    let (path, view_box) = if name == "custom" {
        let vb = el.get("viewBox").and_then(Value::as_array);
        let vb0 = vb
            .and_then(|a| a.first())
            .map(py_str)
            .unwrap_or_else(|| py_float_str(w));
        let vb1 = vb
            .and_then(|a| a.get(1))
            .map(py_str)
            .unwrap_or_else(|| py_float_str(h));
        (py_str_or_empty(el.get("path")), format!("0 0 {vb0} {vb1}"))
    } else {
        let adj: Option<Vec<f64>> = el
            .get("adjustments")
            .and_then(Value::as_array)
            .filter(|a| !a.is_empty())
            .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect());
        (
            shape_path(name, w, h, adj.as_deref()),
            format!("0 0 {} {}", py_float_str(w), py_float_str(h)),
        )
    };
    let gid = format!("g{idx}");
    let (defs, fill_attr) = svg_fill_defs(
        el.get("fill").unwrap_or(&Value::Null),
        theme,
        deck_root,
        &gid,
    )?;
    let mut stroke = String::new();
    if let Some(border) = el.get("border").and_then(Value::as_object) {
        if !border.is_empty() {
            let dash = match border.get("style").and_then(Value::as_str) {
                Some("dash") => "stroke-dasharray=\"8,5\"",
                Some("dot") => "stroke-dasharray=\"2,4\"",
                _ => "",
            };
            let bc = css_color(border.get("color").unwrap_or(&Value::Null), theme, "#000");
            let bw = py_float_str(val_f64(border.get("width").unwrap_or(&json!(1)), 1.0));
            stroke = format!("stroke=\"{bc}\" stroke-width=\"{bw}\" {dash}");
        }
    }
    let mut style = vec![
        format!("left:{}px", py_float_str(x)),
        format!("top:{}px", py_float_str(y)),
        format!("width:{}px", py_float_str(w)),
        format!("height:{}px", py_float_str(h)),
    ];
    if let Some(rot) = el.get("rotation").filter(|v| val_truthy(v)) {
        style.push(format!(
            "transform:rotate({}deg)",
            py_float_str(val_f64(rot, 0.0))
        ));
    }
    if let Some(op) = el.get("opacity").filter(|v| !v.is_null()) {
        let opf = val_f64(op, 1.0);
        if opf < 1.0 {
            style.push(format!("opacity:{opf:.3}"));
        }
    }
    if let Some(sh) = el.get("shadow").filter(|v| val_truthy(v)) {
        style.push(shadow_css(sh, theme, false));
    }
    let defs_tag = if defs.is_empty() {
        String::new()
    } else {
        format!("<defs>{defs}</defs>")
    };
    Ok(format!(
        "<div class=\"el shape\" data-element-id=\"{eid}\" style=\"{}\"><svg width=\"{}\" height=\"{}\" viewBox=\"{view_box}\" preserveAspectRatio=\"none\">{defs_tag}<path d=\"{}\" fill=\"{fill_attr}\" {stroke}/></svg></div>",
        style.join(";"),
        py_float_str(w),
        py_float_str(h),
        html_escape(&path, true),
    ))
}

fn line_path(points: &[(f64, f64)], curve: &str) -> String {
    if points.len() < 2 {
        return String::new();
    }
    if curve == "smooth" && points.len() >= 3 {
        let mut d = format!(
            "M{},{}",
            py_float_str(points[0].0),
            py_float_str(points[0].1)
        );
        for i in 0..points.len() - 1 {
            let p0 = if i > 0 { points[i - 1] } else { points[i] };
            let p1 = points[i];
            let p2 = points[i + 1];
            let p3 = if i + 2 < points.len() {
                points[i + 2]
            } else {
                p2
            };
            let c1 = (p1.0 + (p2.0 - p0.0) / 6.0, p1.1 + (p2.1 - p0.1) / 6.0);
            let c2 = (p2.0 - (p3.0 - p1.0) / 6.0, p2.1 - (p3.1 - p1.1) / 6.0);
            d.push_str(&format!(
                " C{:.2},{:.2} {:.2},{:.2} {:.2},{:.2}",
                c1.0, c1.1, c2.0, c2.1, p2.0, p2.1
            ));
        }
        return d;
    }
    let rest: Vec<String> = points[1..]
        .iter()
        .map(|(px, py)| format!("L{},{}", py_float_str(*px), py_float_str(*py)))
        .collect();
    format!(
        "M{},{} {}",
        py_float_str(points[0].0),
        py_float_str(points[0].1),
        rest.join(" ")
    )
}

fn line_div(el: &Value, theme: &Value, idx: usize) -> Result<String, String> {
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let vb = el.get("viewBox").and_then(Value::as_array);
    let vb0 = vb
        .and_then(|a| a.first())
        .map(py_str)
        .unwrap_or_else(|| py_float_str(w));
    let vb1 = vb
        .and_then(|a| a.get(1))
        .map(py_str)
        .unwrap_or_else(|| py_float_str(h));
    let mut pts = Vec::new();
    for tok in py_str_or_empty(el.get("points")).split_whitespace() {
        if let Some((a, b)) = tok.split_once(',') {
            if let (Ok(px), Ok(py)) = (a.parse::<f64>(), b.parse::<f64>()) {
                pts.push((px, py));
            }
        }
    }
    let border = el.get("border").unwrap_or(&Value::Null);
    let color = css_color(border.get("color").unwrap_or(&Value::Null), theme, "#000");
    let width = py_float_str(val_f64(border.get("width").unwrap_or(&json!(1)), 1.0));
    let dash = match border.get("style").and_then(Value::as_str) {
        Some("dash") => "stroke-dasharray=\"8,5\"",
        Some("dot") => "stroke-dasharray=\"2,4\"",
        _ => "",
    };
    let mut markers = String::new();
    let mut attrs = String::new();
    if let Some(arrow) = el.get("arrow").and_then(Value::as_array) {
        if arrow.iter().any(val_truthy) {
            let ah = ARROWHEAD_LENGTH as i64;
            markers = format!(
                "<defs><marker id=\"ah{idx}\" markerWidth=\"10\" markerHeight=\"10\" refX=\"{ah}\" refY=\"3\" orient=\"auto-start-reverse\" markerUnits=\"strokeWidth\"><path d=\"M0,0 L{ah},3 L0,6 Z\" fill=\"{color}\"/></marker></defs>"
            );
            if arrow.first().is_some_and(val_truthy) {
                attrs.push_str(&format!(" marker-start=\"url(#ah{idx})\""));
            }
            if arrow.get(1).is_some_and(val_truthy) {
                attrs.push_str(&format!(" marker-end=\"url(#ah{idx})\""));
            }
        }
    }
    let curve_val = el.get("curve");
    let curve_str = curve_val
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("round");
    let d = line_path(&pts, curve_str);
    let join = match curve_val {
        None | Some(Value::Null) => "round",
        Some(Value::String(s)) if s == "round" || s == "smooth" => "round",
        _ => "miter",
    };
    let mut style = vec![
        format!("left:{}px", py_float_str(x)),
        format!("top:{}px", py_float_str(y)),
        format!("width:{}px", py_float_str(w)),
        format!("height:{}px", py_float_str(h)),
    ];
    if let Some(rot) = el.get("rotation").filter(|v| val_truthy(v)) {
        style.push(format!(
            "transform:rotate({}deg)",
            py_float_str(val_f64(rot, 0.0))
        ));
    }
    Ok(format!(
        "<div class=\"el line\" data-element-id=\"{eid}\" style=\"{}\"><svg width=\"{}\" height=\"{}\" viewBox=\"0 0 {vb0} {vb1}\" style=\"overflow:visible\" preserveAspectRatio=\"none\">{markers}<path d=\"{}\" fill=\"none\" stroke=\"{color}\" stroke-width=\"{width}\" {dash} stroke-linejoin=\"{join}\" stroke-linecap=\"round\"{attrs}/></svg></div>",
        style.join(";"),
        py_float_str(w),
        py_float_str(h),
        html_escape(&d, true),
    ))
}

fn image_div(el: &Value, deck_root: &str, theme: &Value) -> Result<String, String> {
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let raw_src = py_str_or_empty(el.get("src"));
    let src = resolve_media(deck_root, &Value::String(raw_src)).map_err(|e| e.message)?;
    let url = if src.starts_with("http") || src.starts_with("data:") {
        src
    } else {
        format!("file://{src}")
    };
    let fit = el
        .get("fit")
        .and_then(|f| f.get("mode"))
        .and_then(Value::as_str)
        .unwrap_or("cover");
    let mut vb = String::new();
    if let Some(crop) = el.get("crop").and_then(Value::as_object) {
        if !crop.is_empty() {
            let [l, t, r, b] = ["left", "top", "right", "bottom"]
                .map(|key| crate::common::coerce_f64(crop.get(key)).unwrap_or(0.0) * 100.0);
            if fit == "fill" {
                // Move the crop origin to the frame origin, then stretch each
                // axis independently. The outer image box clips the excess.
                let (cw, ch) = (100.0 - l - r, 100.0 - t - b);
                if cw > 0.0 && ch > 0.0 {
                    vb = format!(
                        "transform-origin:0 0;transform:scale({},{}) translate({}%,{}%);",
                        100.0 / cw,
                        100.0 / ch,
                        -l,
                        -t
                    );
                }
            } else {
                vb = format!("object-view-box:inset({t:.2}% {r:.2}% {b:.2}% {l:.2}%);");
            }
        }
    }
    let mut style = vec![
        format!("left:{}px", py_float_str(x)),
        format!("top:{}px", py_float_str(y)),
        format!("width:{}px", py_float_str(w)),
        format!("height:{}px", py_float_str(h)),
        "overflow:hidden".to_string(),
    ];
    if let Some(rot) = el.get("rotation").filter(|v| val_truthy(v)) {
        style.push(format!(
            "transform:rotate({}deg)",
            py_float_str(val_f64(rot, 0.0))
        ));
    }
    if let Some(op) = el.get("opacity").filter(|v| !v.is_null()) {
        let opf = val_f64(op, 1.0);
        if opf < 1.0 {
            style.push(format!("opacity:{opf:.3}"));
        }
    }
    if let Some(sh) = el.get("shadow").filter(|v| val_truthy(v)) {
        style.push(shadow_css(sh, theme, false));
    }
    if let Some(border) = el.get("border").and_then(Value::as_object) {
        if !border.is_empty() {
            let bw = py_float_str(val_f64(border.get("width").unwrap_or(&json!(1)), 1.0));
            let bs = border
                .get("style")
                .and_then(Value::as_str)
                .unwrap_or("solid");
            let bc = css_color(border.get("color").unwrap_or(&Value::Null), theme, "#000");
            style.push(format!("border:{bw}px {bs} {bc}"));
        }
    }
    let mut radius = String::new();
    if let Some(cs) = el.get("cropShape").and_then(Value::as_object) {
        match cs.get("shapeName").and_then(Value::as_str) {
            Some("roundRect") => {
                let adj = cs
                    .get("adjustments")
                    .and_then(Value::as_array)
                    .and_then(|a| a.first())
                    .map(|v| val_f64(v, 16667.0))
                    .unwrap_or(16667.0)
                    / 100000.0;
                radius = format!("border-radius:{:.1}px;", w.min(h) * adj);
            }
            Some("ellipse") => {
                radius = "border-radius:50%;".to_string();
            }
            _ => {}
        }
    }
    let img = format!(
        "<img src=\"{}\" style=\"width:100%;height:100%;object-fit:{fit};{vb}display:block\"/>",
        html_escape(&url, true)
    );
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    Ok(format!(
        "<div class=\"el image\" data-element-id=\"{eid}\" style=\"{};{radius}\">{img}</div>",
        style.join(";")
    ))
}

fn icon_div(el: &Value, theme: &Value) -> Result<String, String> {
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let name = py_str_or_empty(el.get("iconName"));
    let path = icon_path(&name);
    let fill = el.get("fill");
    let color = match fill.and_then(Value::as_object) {
        Some(obj) if obj.get("type").and_then(Value::as_str) == Some("solid") => css_color(
            obj.get("color").unwrap_or(&Value::Null),
            theme,
            "transparent",
        ),
        Some(obj) => css_color(obj.get("color").unwrap_or(&Value::Null), theme, "#111"),
        None => css_color(&Value::Null, theme, "#111"),
    };
    let mut style = vec![
        format!("left:{}px", py_float_str(x)),
        format!("top:{}px", py_float_str(y)),
        format!("width:{}px", py_float_str(w)),
        format!("height:{}px", py_float_str(h)),
    ];
    if let Some(rot) = el.get("rotation").filter(|v| val_truthy(v)) {
        style.push(format!(
            "transform:rotate({}deg)",
            py_float_str(val_f64(rot, 0.0))
        ));
    }
    match path {
        None => {
            let inner = format!(
                "<div style=\"width:100%;height:100%;border:2px dashed {color};border-radius:50%;display:flex;align-items:center;justify-content:center;font-size:{:.0}px;color:{color}\">?</div>",
                w.min(h) * 0.35
            );
            Ok(format!(
                "<div class=\"el icon\" style=\"{}\">{inner}</div>",
                style.join(";")
            ))
        }
        Some(p) => Ok(format!(
            "<div class=\"el icon\" data-element-id=\"{eid}\" style=\"{}\"><svg width=\"{}\" height=\"{}\" viewBox=\"0 0 512 512\"><path d=\"{p}\" fill=\"{color}\"/></svg></div>",
            style.join(";"),
            py_float_str(w),
            py_float_str(h),
        )),
    }
}

pub fn cell_style(
    cell: &Value,
    row: usize,
    col: usize,
    rows: usize,
    cols: usize,
    tstyle: &Map<String, Value>,
    theme: &Value,
) -> Map<String, Value> {
    let has_ink = theme
        .get("colors")
        .and_then(|c| c.get("ink"))
        .is_some_and(val_truthy);
    let mut out = Map::new();
    out.insert(
        "color".to_string(),
        json!(if has_ink { "$ink" } else { "#000000" }),
    );
    out.insert("fontSize".to_string(), json!(14));
    out.insert("fontFamily".to_string(), json!("MiSans"));
    out.insert("bold".to_string(), json!(false));
    out.insert("align".to_string(), json!(["center", "middle"]));

    let merge_non_null = |dst: &mut Map<String, Value>, src: &Map<String, Value>| {
        for (k, v) in src {
            if !v.is_null() {
                dst.insert(k.clone(), v.clone());
            }
        }
    };

    if let Some(base) = tstyle.get("cellStyle").and_then(Value::as_object) {
        merge_non_null(&mut out, base);
    }
    let is_first_row = row == 0;
    let is_last_row = rows > 0 && row == rows - 1;
    let is_first_col = col == 0;
    let is_last_col = cols > 0 && col == cols - 1;
    if let Some(body) = tstyle.get("bodyStyles").and_then(Value::as_array) {
        if !body.is_empty() && !is_first_row && !is_last_row {
            if let Some(cyc) = body[(row - 1) % body.len()].as_object() {
                merge_non_null(&mut out, cyc);
            }
        }
    }
    let row_over = tstyle.get("rowOverColumn").map(val_truthy).unwrap_or(true);
    let mut cat: Vec<&Map<String, Value>> = Vec::new();
    if is_first_col {
        if let Some(m) = tstyle.get("firstColumnStyle").and_then(Value::as_object) {
            cat.push(m);
        }
    }
    if is_last_col {
        if let Some(m) = tstyle.get("lastColumnStyle").and_then(Value::as_object) {
            cat.push(m);
        }
    }
    let mut rows_cat: Vec<&Map<String, Value>> = Vec::new();
    if is_first_row {
        if let Some(m) = tstyle.get("firstRowStyle").and_then(Value::as_object) {
            rows_cat.push(m);
        }
    }
    if is_last_row {
        if let Some(m) = tstyle.get("lastRowStyle").and_then(Value::as_object) {
            rows_cat.push(m);
        }
    }
    if row_over {
        for m in rows_cat.into_iter().chain(cat) {
            merge_non_null(&mut out, m);
        }
    } else {
        for m in cat.into_iter().chain(rows_cat) {
            merge_non_null(&mut out, m);
        }
    }
    let cc = cell_content(cell);
    if let Some(ref_s) = cc.get("textStyle").and_then(Value::as_str) {
        if let Some(tok) = ref_s.strip_prefix('$') {
            if let Some(named) = theme
                .get("textStyles")
                .and_then(|ts| ts.get(tok))
                .and_then(Value::as_object)
            {
                merge_non_null(&mut out, named);
            }
        }
    }
    const CELL_KEYS: &[&str] = &[
        "color",
        "fontSize",
        "fontFamily",
        "bold",
        "italic",
        "lineHeight",
        "lineHeightPx",
        "letterSpacing",
        "marginTop",
        "fill",
        "border",
        "align",
    ];
    for k in CELL_KEYS {
        if let Some(v) = cc.get(*k) {
            if !v.is_null() {
                out.insert((*k).to_string(), v.clone());
            }
        }
    }
    out
}

fn table_div(el: &Value, deck_root: &str, theme: &Value) -> Result<String, String> {
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let rows = table_rows(el);
    let n_rows = rows.len();
    let n_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let tstyle = table_style(el.get("style").unwrap_or(&Value::Null), theme);
    let cw: Vec<f64> = el
        .get("columnWidths")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect())
        .unwrap_or_else(|| {
            let n = n_cols.max(1);
            vec![1.0 / (n as f64); n]
        });
    let rh: Vec<f64> = el
        .get("rowHeights")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect())
        .unwrap_or_else(|| {
            let n = n_rows.max(1);
            vec![1.0 / (n as f64); n]
        });

    let mut grid: Vec<Vec<Option<Value>>> = vec![vec![None; n_cols]; n_rows];
    let mut skip: HashSet<(usize, usize)> = HashSet::new();
    for (ri, row) in rows.iter().enumerate() {
        let mut ci = 0usize;
        for cell in row {
            while skip.contains(&(ri, ci)) {
                ci += 1;
            }
            if ci >= n_cols {
                break;
            }
            grid[ri][ci] = Some(cell.clone());
            let rs = cell
                .get("rowSpan")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or(1) as usize;
            let cs = cell
                .get("colSpan")
                .and_then(Value::as_u64)
                .filter(|&v| v > 0)
                .unwrap_or(1) as usize;
            for dr in 0..rs {
                for dc in 0..cs {
                    if dr > 0 || dc > 0 {
                        skip.insert((ri + dr, ci + dc));
                    }
                }
            }
            ci += cs;
        }
    }

    let empty_obj = json!({});
    let mut html_rows = Vec::with_capacity(n_rows);
    for (ri, grid_row) in grid.iter().enumerate().take(n_rows) {
        let mut tds = Vec::new();
        for (ci, slot) in grid_row.iter().enumerate().take(n_cols) {
            if skip.contains(&(ri, ci)) {
                continue;
            }
            let cell = slot.as_ref().unwrap_or(&empty_obj);
            let st = cell_style(cell, ri, ci, n_rows, n_cols, &tstyle, theme);
            let fs_val = val_f64(st.get("fontSize").unwrap_or(&json!(14)), 14.0);
            let fs = if fs_val == 0.0 { 14.0 } else { fs_val };
            let align0 = st
                .get("align")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or("center");
            let rh_i = rh.get(ri).copied().unwrap_or(0.0);
            let lh_str = match st.get("lineHeight") {
                Some(v) if val_truthy(v) => py_str(v),
                _ => "1.2".to_string(),
            };
            let mut css = vec![
                format!("font-size:{}px", py_float_str(fs)),
                format!(
                    "color:{}",
                    css_color(st.get("color").unwrap_or(&Value::Null), theme, "#000")
                ),
                format!(
                    "font-weight:{}",
                    if st.get("bold").is_some_and(val_truthy) {
                        700
                    } else {
                        400
                    }
                ),
                format!("text-align:{align0}"),
                "vertical-align:middle".to_string(),
                format!("padding:{:.1}px 8px", (h * rh_i * 0.06).max(2.0)),
                format!("line-height:{lh_str}"),
            ];
            if let Some(fill) = st.get("fill").filter(|v| v.is_object()) {
                let fc = fill_css(fill, theme, deck_root)?;
                if !fc.is_empty() {
                    css.push(format!("background:{fc}"));
                }
            }
            match st.get("border") {
                None | Some(Value::Null) => {
                    css.push(format!(
                        "border:1px solid {}",
                        css_color(&json!("$hairline"), theme, "#D8D5CE")
                    ));
                }
                Some(Value::String(s)) if s == "null" => {}
                Some(Value::Object(b)) => {
                    let bw = py_float_str(val_f64(b.get("width").unwrap_or(&json!(1)), 1.0));
                    let bs = b.get("style").and_then(Value::as_str).unwrap_or("solid");
                    let bc = css_color(b.get("color").unwrap_or(&Value::Null), theme, "#000");
                    css.push(format!("border:{bw}px {bs} {bc}"));
                }
                Some(Value::Array(arr)) => {
                    let sides: Vec<&Value> = if arr.len() == 2 {
                        vec![&arr[0], &arr[1], &arr[0], &arr[1]]
                    } else {
                        arr.iter().collect()
                    };
                    for (side_name, side_val) in
                        ["top", "right", "bottom", "left"].iter().zip(sides)
                    {
                        if let Some(b) = side_val.as_object() {
                            let bw =
                                py_float_str(val_f64(b.get("width").unwrap_or(&json!(1)), 1.0));
                            let bs = b.get("style").and_then(Value::as_str).unwrap_or("solid");
                            let bc =
                                css_color(b.get("color").unwrap_or(&Value::Null), theme, "#000");
                            css.push(format!("border-{side_name}:{bw}px {bs} {bc}"));
                        }
                    }
                }
                _ => {}
            }
            let cc = cell_content(cell);
            if let Some(align) = cc.get("align").and_then(Value::as_array) {
                if let Some(a0) = align.first().and_then(Value::as_str) {
                    css.push(format!("text-align:{a0}"));
                }
            }
            let rs = cell
                .get("rowSpan")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(1);
            let cs = cell
                .get("colSpan")
                .and_then(Value::as_i64)
                .filter(|&v| v > 0)
                .unwrap_or(1);
            let span = format!(
                "{}{}",
                if rs > 1 {
                    format!(" rowspan=\"{rs}\"")
                } else {
                    String::new()
                },
                if cs > 1 {
                    format!(" colspan=\"{cs}\"")
                } else {
                    String::new()
                }
            );
            let txt = rich_html(&py_str_or_empty(cc.get("text")), theme);
            tds.push(format!("<td{span} style=\"{}\">{txt}</td>", css.join(";")));
        }
        html_rows.push(format!("<tr>{}</tr>", tds.join("")));
    }
    let colgroup: String = cw
        .iter()
        .map(|c| format!("<col style=\"width:{:.2}%\"/>", c * 100.0))
        .collect();
    let table_bg = match el.get("fill") {
        Some(f) if f.is_object() => fill_css(f, theme, deck_root)?,
        _ => String::new(),
    };
    let bg_part = if table_bg.is_empty() {
        String::new()
    } else {
        format!("background:{table_bg}")
    };
    let style = format!(
        "left:{}px;top:{}px;width:{}px;height:{}px;",
        py_float_str(x),
        py_float_str(y),
        py_float_str(w),
        py_float_str(h)
    );
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    Ok(format!(
        "<div class=\"el table\" data-element-id=\"{eid}\" style=\"{style}\"><table style=\"width:100%;height:100%;border-collapse:collapse;table-layout:fixed;{bg_part}\"><colgroup>{colgroup}</colgroup>{}</table></div>",
        html_rows.join("")
    ))
}

fn chart_div(
    el: &Value,
    theme: &Value,
    backdrop: &str,
    shared_peak: Option<f64>,
    chart_font: &str,
) -> Result<String, String> {
    let [x, y, w, h] = bounds_4(el).ok_or_else(|| "missing bounds".to_string())?;
    let ctype = el
        .get("chartType")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("column");
    let data = el.get("data").unwrap_or(&Value::Null);
    let cats: Vec<String> = data
        .get("categories")
        .and_then(Value::as_array)
        .map(|a| a.iter().map(py_str).collect())
        .unwrap_or_default();
    let series: Vec<&Value> = data
        .get("series")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter(|s| s.is_object()).collect())
        .unwrap_or_default();
    if cats.is_empty() || series.is_empty() {
        return Ok(String::new());
    }
    let opts = el.get("options").unwrap_or(&Value::Null);
    let pal = chart_series_palette(theme, backdrop);
    let (ink, muted) = readable_text_colors(theme, backdrop);
    let hair = css_color(&json!("$hairline"), theme, "#D8D5CE");
    let colors: Vec<String> = series
        .iter()
        .enumerate()
        .map(|(i, s)| match s.get("color") {
            Some(c) if val_truthy(c) => css_color(c, theme, "transparent"),
            _ => pal[i % pal.len()].clone(),
        })
        .collect();
    let legend = opts
        .get("legend")
        .map(val_truthy)
        .unwrap_or(series.len() > 1);
    let labels = opts.get("dataLabels").map(val_truthy).unwrap_or(false);
    let fs_cat = (h * 0.042).max(10.0);
    let fs_val = (h * 0.036).max(9.0);

    let mut legend_rows: Vec<Vec<(usize, String, f64)>> = Vec::new();
    if legend {
        for (i, s) in series.iter().enumerate() {
            let raw_name = match s.get("name") {
                Some(v) if val_truthy(v) => py_str(v),
                _ => format!("S{}", i + 1),
            };
            let char_units: f64 = raw_name
                .chars()
                .map(|c| if is_east_asian_wide(c) { 1.0 } else { 0.65 })
                .sum();
            let tw = char_units * fs_cat + 26.0;
            let need_new = match legend_rows.last() {
                None => true,
                Some(row) => {
                    let used: f64 = row.iter().map(|item| item.2 + 18.0).sum();
                    !row.is_empty() && used + tw > w - 8.0
                }
            };
            if need_new {
                legend_rows.push(Vec::new());
            }
            if let Some(last) = legend_rows.last_mut() {
                last.push((i, raw_name, tw));
            }
        }
    }
    let legend_row_h = fs_cat * 1.9;
    let top_pad = if legend {
        30.0 + legend_row_h * (legend_rows.len().saturating_sub(1) as f64)
    } else {
        12.0
    };
    let family = html_escape(chart_font, true);
    let mut svg = vec![format!(
        "<svg width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\" font-family=\"{family}\">",
        py_float_str(w),
        py_float_str(h),
        py_float_str(w),
        py_float_str(h),
    )];
    for (r, row) in legend_rows.iter().enumerate() {
        let mut lx = w - 8.0;
        let top = 8.0 + (r as f64) * legend_row_h;
        for (i, raw_name, tw) in row.iter().rev() {
            lx -= *tw;
            svg.push(format!(
                "<rect x=\"{lx:.1}\" y=\"{top:.1}\" width=\"12\" height=\"12\" fill=\"{}\"/>\
                 <text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{fs_cat:.0}\" fill=\"{muted}\">{}</text>",
                colors[*i],
                lx + 18.0,
                top + 10.0,
                html_escape(raw_name, true)
            ));
            lx -= 18.0;
        }
    }

    if ctype == "pie" || ctype == "doughnut" {
        let vals: Vec<f64> = series[0]
            .get("values")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect())
            .unwrap_or_default();
        let sum_vals: f64 = vals.iter().sum();
        let total = if sum_vals != 0.0 { sum_vals } else { 1.0 };
        let cx = h * 0.42;
        let cy = top_pad + (h - top_pad) / 2.0 - 6.0;
        let r = (h - top_pad).min(h) * 0.36;
        let mut a0 = -PI / 2.0;
        for (i, &v) in vals.iter().enumerate() {
            let frac = v / total;
            let a1 = a0 + frac * 2.0 * PI;
            let large = if frac > 0.5 { 1 } else { 0 };
            let x0 = cx + r * a0.cos();
            let y0 = cy + r * a0.sin();
            let x1 = cx + r * a1.cos();
            let y1 = cy + r * a1.sin();
            let col = &pal[i % pal.len()];
            svg.push(format!(
                "<path d=\"M{cx:.1},{cy:.1} L{x0:.1},{y0:.1} A{r:.1},{r:.1} 0 {large} 1 {x1:.1},{y1:.1} Z\" fill=\"{col}\"/>"
            ));
            a0 = a1;
        }
        if ctype == "doughnut" {
            svg.push(format!(
                "<circle cx=\"{cx:.1}\" cy=\"{cy:.1}\" r=\"{:.1}\" fill=\"{}\"/>",
                r * 0.52,
                css_color(&json!("$bg"), theme, "#FFFFFF")
            ));
        }
        let mut ly = top_pad + 6.0;
        for (i, c) in cats.iter().enumerate() {
            let col = &pal[i % pal.len()];
            let pct = if i < vals.len() {
                vals[i] / total * 100.0
            } else {
                0.0
            };
            svg.push(format!(
                "<rect x=\"{:.0}\" y=\"{ly:.0}\" width=\"12\" height=\"12\" fill=\"{col}\"/>\
                 <text x=\"{:.0}\" y=\"{:.0}\" font-size=\"{fs_cat:.0}\" fill=\"{ink}\">{} · {pct:.0}%</text>",
                h * 0.82,
                h * 0.82 + 18.0,
                ly + 11.0,
                html_escape(c, true),
            ));
            ly += fs_cat * 1.9;
        }
    } else {
        let all_vals: Vec<f64> = series
            .iter()
            .flat_map(|s| {
                s.get("values")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect::<Vec<_>>())
                    .unwrap_or_default()
            })
            .collect();
        let raw_max = shared_peak
            .unwrap_or_else(|| all_vals.iter().copied().fold(f64::NEG_INFINITY, f64::max));
        let base_max = if all_vals.is_empty() && shared_peak.is_none() {
            1.0
        } else {
            raw_max
        };
        let vmax = if base_max > 0.0 { base_max * 1.12 } else { 1.0 };
        let plot_top = top_pad;
        let plot_bot = h - fs_cat * 2.2;
        let plot_h = (plot_bot - plot_top).max(10.0);
        let n = cats.len();
        let slot = if ctype == "bar" {
            plot_h / (n as f64)
        } else {
            w / (n as f64)
        };
        svg.push(format!(
            "<line x1=\"0\" y1=\"{plot_bot:.1}\" x2=\"{}\" y2=\"{plot_bot:.1}\" stroke=\"{hair}\" stroke-width=\"1\"/>",
            py_float_str(w)
        ));
        if ctype == "radar" {
            let cx = w / 2.0;
            let cy = top_pad + plot_h / 2.0;
            let radius = (w * 0.36).min(plot_h * 0.44).max(10.0);
            for ring in [1.0 / 3.0, 2.0 / 3.0, 1.0] {
                let pts: Vec<String> = (0..n)
                    .map(|i| {
                        let angle = -PI / 2.0 + (i as f64) * 2.0 * PI / (n as f64);
                        format!(
                            "{:.1},{:.1}",
                            cx + radius * ring * angle.cos(),
                            cy + radius * ring * angle.sin()
                        )
                    })
                    .collect();
                svg.push(format!(
                    "<polygon points=\"{}\" fill=\"none\" stroke=\"{hair}\" stroke-width=\"1\"/>",
                    pts.join(" ")
                ));
            }
            for (i, category) in cats.iter().enumerate() {
                let angle = -PI / 2.0 + (i as f64) * 2.0 * PI / (n as f64);
                let lr = radius + fs_cat * 1.2;
                svg.push(format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{fs_cat:.0}\" fill=\"{muted}\" text-anchor=\"middle\">{}</text>",
                    cx + lr * angle.cos(),
                    cy + lr * angle.sin(),
                    html_escape(category, true)
                ));
            }
            for (si, item) in series.iter().enumerate() {
                let values: Vec<f64> = item
                    .get("values")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect())
                    .unwrap_or_default();
                let pts: Vec<String> = values
                    .iter()
                    .enumerate()
                    .map(|(i, &val)| {
                        let angle = -PI / 2.0 + (i as f64) * 2.0 * PI / (n as f64);
                        let rr = radius * val.max(0.0) / vmax;
                        format!("{:.1},{:.1}", cx + rr * angle.cos(), cy + rr * angle.sin())
                    })
                    .collect();
                svg.push(format!(
                    "<polygon points=\"{}\" fill=\"{}33\" stroke=\"{}\" stroke-width=\"2.5\"/>",
                    pts.join(" "),
                    colors[si],
                    colors[si]
                ));
            }
        } else if ctype == "line" || ctype == "area" {
            for (si, s) in series.iter().enumerate() {
                let vals: Vec<f64> = s
                    .get("values")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect())
                    .unwrap_or_default();
                let pts: Vec<(f64, f64)> = vals
                    .iter()
                    .enumerate()
                    .map(|(i, &v)| {
                        let px = slot * ((i as f64) + 0.5);
                        let py = plot_bot - (v / vmax) * plot_h;
                        (px, py)
                    })
                    .collect();
                let d = format!(
                    "M{}",
                    pts.iter()
                        .map(|(px, py)| format!("{px:.1},{py:.1}"))
                        .collect::<Vec<_>>()
                        .join(" L")
                );
                if ctype == "area" && !pts.is_empty() {
                    let area_d = format!(
                        "{d} L{:.1},{plot_bot:.1} L{:.1},{plot_bot:.1} Z",
                        pts[pts.len() - 1].0,
                        pts[0].0
                    );
                    svg.push(format!(
                        "<path d=\"{area_d}\" fill=\"{}33\" stroke=\"none\"/>",
                        colors[si]
                    ));
                }
                svg.push(format!(
                    "<path d=\"{d}\" fill=\"none\" stroke=\"{}\" stroke-width=\"2.5\"/>",
                    colors[si]
                ));
                for (i, &(px, py)) in pts.iter().enumerate() {
                    svg.push(format!(
                        "<circle cx=\"{px:.1}\" cy=\"{py:.1}\" r=\"3.5\" fill=\"{}\"/>",
                        colors[si]
                    ));
                    if labels {
                        svg.push(format!(
                            "<text x=\"{px:.1}\" y=\"{:.1}\" font-size=\"{fs_val:.0}\" fill=\"{ink}\" text-anchor=\"middle\">{}</text>",
                            py - 8.0,
                            fmt_g(vals[i])
                        ));
                    }
                }
            }
            for (i, c) in cats.iter().enumerate() {
                svg.push(format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{fs_cat:.0}\" fill=\"{muted}\" text-anchor=\"middle\">{}</text>",
                    slot * ((i as f64) + 0.5),
                    h - fs_cat * 0.7,
                    html_escape(c, true)
                ));
            }
        } else {
            let horizontal = ctype == "bar";
            let ns = series.len() as f64;
            let label_w = if horizontal {
                cats.iter()
                    .map(|c| {
                        c.chars()
                            .map(|ch| if is_east_asian_wide(ch) { 1.0 } else { 0.65 })
                            .sum::<f64>()
                            * fs_cat
                    })
                    .fold(0.0f64, f64::max)
                    + 12.0
            } else {
                0.0
            };
            for (i, c) in cats.iter().enumerate() {
                for (si, s) in series.iter().enumerate() {
                    let vals: Vec<f64> = s
                        .get("values")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().map(|v| val_f64(v, 0.0)).collect())
                        .unwrap_or_default();
                    let v = vals.get(i).copied().unwrap_or(0.0);
                    if horizontal {
                        let bh = (slot * 0.72 / ns).min(26.0);
                        let y0 = plot_top
                            + slot * (i as f64)
                            + (slot - bh * ns) / 2.0
                            + (si as f64) * bh;
                        let bw = (v / vmax) * (w - label_w - 90.0).max(0.0);
                        svg.push(format!(
                            "<rect x=\"{label_w:.1}\" y=\"{y0:.1}\" width=\"{bw:.1}\" height=\"{:.1}\" fill=\"{}\"/>",
                            bh - 3.0,
                            colors[si]
                        ));
                        if labels {
                            svg.push(format!(
                                "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{fs_val:.0}\" fill=\"{ink}\">{}</text>",
                                label_w + bw + 6.0,
                                y0 + bh - 6.0,
                                fmt_g(v)
                            ));
                        }
                    } else {
                        let bw = (slot * 0.62 / ns).min(46.0);
                        let gx = slot * (i as f64) + (slot - bw * ns) / 2.0;
                        let bh = (v / vmax) * plot_h;
                        svg.push(format!(
                            "<rect x=\"{:.1}\" y=\"{:.1}\" width=\"{:.1}\" height=\"{bh:.1}\" fill=\"{}\"/>",
                            gx + (si as f64) * bw,
                            plot_bot - bh,
                            bw - 3.0,
                            colors[si]
                        ));
                        if labels {
                            svg.push(format!(
                                "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{fs_val:.0}\" fill=\"{ink}\" text-anchor=\"middle\">{}</text>",
                                gx + (si as f64) * bw + (bw - 3.0) / 2.0,
                                plot_bot - bh - 6.0,
                                fmt_g(v)
                            ));
                        }
                    }
                }
                if !horizontal {
                    svg.push(format!(
                        "<text x=\"{:.1}\" y=\"{:.1}\" font-size=\"{fs_cat:.0}\" fill=\"{muted}\" text-anchor=\"middle\">{}</text>",
                        slot * ((i as f64) + 0.5),
                        h - fs_cat * 0.7,
                        html_escape(c, true)
                    ));
                }
            }
            if horizontal {
                for (i, c) in cats.iter().enumerate() {
                    svg.push(format!(
                        "<text x=\"{:.1}\" y=\"{:.1}\" dominant-baseline=\"middle\" font-size=\"{fs_cat:.0}\" fill=\"{muted}\" text-anchor=\"end\">{}</text>",
                        label_w - 6.0,
                        plot_top + slot * ((i as f64) + 0.5),
                        html_escape(c, true)
                    ));
                }
            }
        }
    }
    svg.push("</svg>".to_string());
    let style = format!(
        "left:{}px;top:{}px;width:{}px;height:{}px;",
        py_float_str(x),
        py_float_str(y),
        py_float_str(w),
        py_float_str(h)
    );
    let eid = html_escape(&py_str_or_empty(el.get("elementId")), true);
    Ok(format!(
        "<div class=\"el chart\" data-element-id=\"{eid}\" style=\"{style}\">{}</div>",
        svg.join("")
    ))
}

pub fn collect_raw_families(deck: &Value) -> Vec<String> {
    let mut fams: HashSet<String> = HashSet::new();
    fams.insert("MiSans".to_string());
    let mut add_val = |v: &Value| {
        let s = match v {
            Value::Object(m) => m
                .get("ea")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    m.get("latin")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                }),
            Value::String(s) => Some(s.as_str()),
            _ => None,
        };
        if let Some(name) = s {
            if !name.is_empty() && safe_font_re().is_match(name) {
                fams.insert(name.to_string());
            }
        }
    };
    if let Some(ts) = deck
        .get("theme")
        .and_then(|t| t.get("textStyles"))
        .and_then(Value::as_object)
    {
        for cfg in ts.values() {
            if let Some(ff) = cfg.get("fontFamily") {
                add_val(ff);
            }
        }
    }
    if let Some(pages) = deck.get("pages").and_then(Value::as_array) {
        for page in pages {
            if let Some(elements) = page.get("elements").and_then(Value::as_array) {
                for el in elements {
                    if !el.is_object() {
                        continue;
                    }
                    if let Some(content) = el.get("content").and_then(Value::as_object) {
                        if let Some(ff) = content.get("fontFamily") {
                            add_val(ff);
                        }
                        let txt = py_str_or_empty(content.get("text"));
                        for cap in font_family_in_html_re().captures_iter(&txt) {
                            add_val(&Value::String(cap[1].to_string()));
                        }
                    }
                    if el.get("elementType").and_then(Value::as_str) == Some("table") {
                        if let Some(rows) = el.get("rows").and_then(Value::as_array) {
                            for row in rows {
                                if let Some(cells) = row.as_array() {
                                    for cell in cells {
                                        if let Some(ff) = cell.get("fontFamily") {
                                            add_val(ff);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    let mut out: Vec<String> = fams.into_iter().collect();
    out.sort();
    out
}

pub fn render_page_html(
    deck_width: i64,
    deck_height: i64,
    deck_root: &str,
    theme: &Value,
    page: &Value,
    font_family_map: &HashMap<String, String>,
    chart_font: &str,
    fonts_css: &str,
) -> Value {
    let w = if deck_width > 0 {
        deck_width
    } else {
        DEFAULT_WIDTH
    };
    let h = if deck_height > 0 {
        deck_height
    } else {
        DEFAULT_HEIGHT
    };
    let expanded_elements = expand_page_components(page).unwrap_or_else(|_| {
        page.get("elements")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    });
    let elements = expanded_elements.as_slice();
    let default_bg = json!({"type": "solid", "color": "$bg"});
    let page_bg = page
        .get("background")
        .filter(|v| v.is_object())
        .unwrap_or(&default_bg);
    let mut parts: Vec<String> = Vec::with_capacity(elements.len());
    let mut warnings: Vec<String> = Vec::new();

    for (i, el) in elements.iter().enumerate() {
        if !el.is_object() {
            continue;
        }
        let etype = el.get("elementType").and_then(Value::as_str).unwrap_or("");
        let res = match etype {
            "text" => text_div(el, theme, font_family_map),
            "shape" => shape_div(el, deck_root, theme, i),
            "line" => line_div(el, theme, i),
            "image" => image_div(el, deck_root, theme),
            "icon" => icon_div(el, theme),
            "table" => table_div(el, deck_root, theme),
            "chart" => {
                let backdrop = element_backdrop_color(page_bg, elements, el, theme);
                let shared_peak = shared_value_max(elements, el);
                chart_div(el, theme, &backdrop, shared_peak, chart_font)
            }
            _ => continue,
        };
        match res {
            Ok(html_part) => parts.push(html_part),
            Err(err) => warnings.push(format!(
                "element {}: {err}",
                py_str_or_empty(el.get("elementId"))
            )),
        }
    }

    let bg = background_css(page_bg, theme, deck_root).unwrap_or_default();
    let html = format!(
        "<!doctype html>\n\
<html><head><meta charset=\"utf-8\"/>\n\
<style>\n\
* {{ margin:0; padding:0; box-sizing:border-box; }}\n\
{fonts_css}\n\
html, body {{ width:{w}px; height:{h}px; overflow:hidden; }}\n\
.page {{ position:relative; width:{w}px; height:{h}px;\n\
  overflow:hidden; font-family:\"MiSans\",\"PingFang SC\",\"Noto Sans CJK SC\",\"Microsoft YaHei\",system-ui,-apple-system,sans-serif; {bg} }}\n\
.el {{ position:absolute; }}\n\
.el.shape > svg, .el.line > svg {{ display:block; }}\n\
p {{ margin:0; min-block-size:1lh; }}\n\
ul, ol {{ margin:0; padding-left:1.2em; }}\n\
a {{ color:inherit; }}\n\
</style></head>\n\
<body><div class=\"page\">{}</div></body></html>",
        parts.join("")
    );
    json!({
        "html": html,
        "warnings": warnings,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_preserves_blank_paragraphs() {
        assert_eq!(rich_html("A\n\nB", &Value::Null), "<p>A</p><p></p><p>B</p>");
        assert_eq!(
            rich_html("\r\nA & B\r\n  \r\n\r\n", &Value::Null),
            "<p></p><p>A &amp; B</p><p>  </p><p></p><p></p>"
        );
        let rich = "<ul><li>One<br/>continued</li><li>Two</li></ul>\n<p></p><p>• Three</p>";
        assert_eq!(rich_html(rich, &Value::Null), rich);

        let page = json!({"elements": [
            {"elementId": "box", "elementType": "text", "bounds": [0, 0, 200, 40],
             "content": {"text": "A\n\nB", "fontSize": 20, "fit": "shrink"}},
            {"elementId": "grid", "elementType": "table", "bounds": [0, 80, 200, 80],
             "rows": [[{"text": "<p>A</p><p></p><p>B</p>"}]]}
        ]});
        let rendered = render_page_html(320, 200, "", &Value::Null, &page, &HashMap::new(), "", "");
        let html = rendered["html"].as_str().unwrap();
        assert!(html.contains("min-block-size:1lh"));
        assert_eq!(html.matches("<p>A</p><p></p><p>B</p>").count(), 2);
    }

    #[test]
    fn rich_html_escapes_plain_text_xss_and_resolves_theme_tokens() {
        let theme = json!({"colors": {"accent": "#C0652B"}});

        // Plain text with script payload has no allowed rich markup -> escaped safely.
        let escaped = rich_html("<script>alert(\"xss\")</script>\nLine & 2", &theme);
        assert_eq!(
            escaped,
            "<p>&lt;script&gt;alert(&quot;xss&quot;)&lt;/script&gt;</p><p>Line &amp; 2</p>"
        );

        // Rich markup preserves allowed tags and resolves $accent token inline.
        let rich = rich_html(
            "<p>Gain <span style=\"color:$accent\">+12%</span></p>",
            &theme,
        );
        assert_eq!(
            rich,
            "<p>Gain <span style=\"color:#C0652B\">+12%</span></p>"
        );
    }

    #[test]
    fn css_hygiene_rejects_injected_font_names_and_formats_gradients_cleanly() {
        let font_map = HashMap::from([("Inter".to_string(), "InterDisplay".to_string())]);
        assert_eq!(lookup_canonical_font("Inter", &font_map), "InterDisplay");
        // CSS injection attempt falls back to MiSans.
        assert_eq!(
            lookup_canonical_font("Arial'; background:url(evil)", &font_map),
            "MiSans"
        );

        let theme = json!({"colors": {"primary": "#16283C", "accent": "#C0652B80"}});
        let grad = gradient_css(
            &json!({
                "gradientType": "linear",
                "angle": 45,
                "stops": [
                    {"color": "$primary", "position": 0.0},
                    {"color": "$accent", "position": 1.0}
                ]
            }),
            &theme,
        );
        assert_eq!(
            grad,
            "linear-gradient(135.0deg, #16283C 0.0%, rgba(192,101,43,0.502) 100.0%)"
        );

        let radial = gradient_css(
            &json!({"gradientType": "radial", "stops": [{"color": "#000000", "position": 0.5}]}),
            &theme,
        );
        assert_eq!(radial, "radial-gradient(circle, #000000 50.0%)");
    }

    #[test]
    fn collect_raw_families_and_render_page_html_handle_elements_and_refuse_media_escape() {
        let deck = json!({
            "theme": {
                "colors": {"bg": "#FFFFFF", "ink": "#111111"},
                "textStyles": {
                    "title": {"fontFamily": "Source Han Sans"},
                    "evil": {"fontFamily": "Bad\"; } body { display:none"}
                }
            },
            "pages": [{
                "elements": [
                    {
                        "elementId": "t1",
                        "elementType": "text",
                        "bounds": [40, 40, 500, 80],
                        "content": {
                            "text": "<p><span style=\"font-family:'JetBrains Mono'\">x</span></p>",
                            "fontFamily": {"ea": "Noto Sans SC", "latin": "Inter"}
                        }
                    }
                ]
            }]
        });
        let families = collect_raw_families(&deck);
        assert_eq!(
            families,
            vec![
                "JetBrains Mono",
                "MiSans",
                "Noto Sans SC",
                "Source Han Sans"
            ]
        );

        let page = json!({
            "background": {"type": "solid", "color": "$bg"},
            "elements": [
                {
                    "elementId": "txt\"<x>",
                    "elementType": "text",
                    "bounds": [40, 40, 400, 60],
                    "content": {"text": "Safe <img src=x onerror=alert(1)>"}
                },
                {
                    "elementId": "bad-img",
                    "elementType": "image",
                    "bounds": [40, 120, 200, 200],
                    "src": "../../etc/passwd"
                }
            ]
        });
        let deck_root = std::env::temp_dir().to_string_lossy().to_string();
        let rendered = render_page_html(
            1280,
            720,
            &deck_root,
            &deck["theme"],
            &page,
            &HashMap::new(),
            "MiSans",
            "",
        );
        let html = rendered["html"].as_str().expect("html");
        assert!(
            html.contains("data-element-id=\"txt&quot;&lt;x&gt;\""),
            "{html}"
        );
        assert!(
            html.contains("&lt;img src=x onerror=alert(1)&gt;"),
            "{html}"
        );
        assert!(!html.contains("<img src=x onerror=alert(1)>"), "{html}");
        let warnings = rendered["warnings"].as_array().expect("warnings");
        assert_eq!(warnings.len(), 1);
        assert!(
            warnings[0]
                .as_str()
                .unwrap()
                .contains("escapes the deck directory"),
            "{warnings:?}"
        );
    }
}
