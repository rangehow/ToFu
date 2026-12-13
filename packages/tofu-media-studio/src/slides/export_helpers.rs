use crate::common::{py_str, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::f64::consts::PI;
use std::sync::OnceLock;

use super::pptd::{cell_content, table_rows, table_style, text_style};
use super::render_html::cell_style;
use super::richtext::parse_rich_text;

fn svg_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[MLHVCQAZ]|-?\d*\.?\d+").expect("valid regex"))
}

pub fn sample_svg_path(d: &str, per_curve: usize) -> Vec<[f64; 2]> {
    let tokens: Vec<&str> = svg_token_re().find_iter(d).map(|m| m.as_str()).collect();
    let mut pts: Vec<[f64; 2]> = Vec::new();
    let mut cur = (0.0f64, 0.0f64);
    let mut start: Option<(f64, f64)> = None;
    let mut i = 0usize;
    let mut cmd = "";
    let steps = per_curve.max(1);

    let next_num = |idx: &mut usize| -> Result<f64, ()> {
        let tok = tokens.get(*idx).ok_or(())?;
        *idx += 1;
        tok.parse::<f64>().map_err(|_| ())
    };

    while i < tokens.len() {
        let t = tokens[i];
        if t == "Z" {
            if let Some(s) = start {
                pts.push([s.0, s.1]);
            }
            break;
        }
        if t.len() == 1 && "MLHVCQA".contains(t) {
            cmd = t;
            i += 1;
            continue;
        }
        let ok: Result<bool, ()> = (|| match cmd {
            "M" => {
                cur = (next_num(&mut i)?, next_num(&mut i)?);
                pts.push([cur.0, cur.1]);
                start = Some(cur);
                cmd = "L";
                Ok(false)
            }
            "L" => {
                cur = (next_num(&mut i)?, next_num(&mut i)?);
                pts.push([cur.0, cur.1]);
                Ok(false)
            }
            "H" => {
                cur = (next_num(&mut i)?, cur.1);
                pts.push([cur.0, cur.1]);
                Ok(false)
            }
            "V" => {
                cur = (cur.0, next_num(&mut i)?);
                pts.push([cur.0, cur.1]);
                Ok(false)
            }
            "C" => {
                let c1 = (next_num(&mut i)?, next_num(&mut i)?);
                let c2 = (next_num(&mut i)?, next_num(&mut i)?);
                let end = (next_num(&mut i)?, next_num(&mut i)?);
                let p0 = cur;
                for k in 1..=steps {
                    let t = (k as f64) / (steps as f64);
                    let mt = 1.0 - t;
                    let bx = mt.powi(3) * p0.0
                        + 3.0 * mt.powi(2) * t * c1.0
                        + 3.0 * mt * t.powi(2) * c2.0
                        + t.powi(3) * end.0;
                    let by = mt.powi(3) * p0.1
                        + 3.0 * mt.powi(2) * t * c1.1
                        + 3.0 * mt * t.powi(2) * c2.1
                        + t.powi(3) * end.1;
                    pts.push([bx, by]);
                }
                cur = end;
                Ok(false)
            }
            "Q" => {
                let c = (next_num(&mut i)?, next_num(&mut i)?);
                let end = (next_num(&mut i)?, next_num(&mut i)?);
                let p0 = cur;
                for k in 1..=steps {
                    let t = (k as f64) / (steps as f64);
                    let mt = 1.0 - t;
                    let bx = mt.powi(2) * p0.0 + 2.0 * mt * t * c.0 + t.powi(2) * end.0;
                    let by = mt.powi(2) * p0.1 + 2.0 * mt * t * c.1 + t.powi(2) * end.1;
                    pts.push([bx, by]);
                }
                cur = end;
                Ok(false)
            }
            "A" => {
                let mut rx = next_num(&mut i)?;
                let mut ry = next_num(&mut i)?;
                let _rot = next_num(&mut i)?;
                let large = next_num(&mut i)?;
                let sweep = next_num(&mut i)?;
                let end = (next_num(&mut i)?, next_num(&mut i)?);
                let p0 = cur;
                let x1p = (p0.0 - end.0) / 2.0;
                let y1p = (p0.1 - end.1) / 2.0;
                let lam = if rx != 0.0 && ry != 0.0 {
                    (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry)
                } else {
                    99.0
                };
                if lam > 1.0 {
                    let s = lam.sqrt();
                    rx *= s;
                    ry *= s;
                }
                let num_v = rx * rx * ry * ry - rx * rx * y1p * y1p - ry * ry * x1p * x1p;
                let den_raw = rx * rx * y1p * y1p + ry * ry * x1p * x1p;
                let den = if den_raw != 0.0 { den_raw } else { 1.0 };
                let mut coef = (num_v / den).max(0.0).sqrt();
                if large == sweep {
                    coef = -coef;
                }
                let ry_nz = if ry != 0.0 { ry } else { 1.0 };
                let rx_nz = if rx != 0.0 { rx } else { 1.0 };
                let cxp = coef * rx * y1p / ry_nz;
                let cyp = -coef * ry * x1p / rx_nz;
                let cx = cxp + (p0.0 + end.0) / 2.0;
                let cy = cyp + (p0.1 + end.1) / 2.0;
                let a1 = ((p0.1 - cy) / ry_nz).atan2((p0.0 - cx) / rx_nz);
                let mut a2 = ((end.1 - cy) / ry_nz).atan2((end.0 - cx) / rx_nz);
                if sweep != 0.0 && a2 < a1 {
                    a2 += 2.0 * PI;
                }
                if sweep == 0.0 && a2 > a1 {
                    a2 -= 2.0 * PI;
                }
                for k in 1..=steps {
                    let a = a1 + (a2 - a1) * (k as f64) / (steps as f64);
                    pts.push([cx + rx * a.cos(), cy + ry * a.sin()]);
                }
                cur = end;
                Ok(false)
            }
            _ => {
                i += 1;
                Ok(false)
            }
        })();
        match ok {
            Ok(true) | Err(()) => break,
            Ok(false) => {}
        }
    }
    pts
}

pub fn sample_smooth_line(points: &[[f64; 2]]) -> Vec<[f64; 2]> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let mut sampled = vec![points[0]];
    for i in 0..points.len() - 1 {
        let p0 = if i > 0 { points[i - 1] } else { points[i] };
        let p1 = points[i];
        let p2 = points[i + 1];
        let p3 = if i + 2 < points.len() {
            points[i + 2]
        } else {
            p2
        };
        let c1 = [p1[0] + (p2[0] - p0[0]) / 6.0, p1[1] + (p2[1] - p0[1]) / 6.0];
        let c2 = [p2[0] - (p3[0] - p1[0]) / 6.0, p2[1] - (p3[1] - p1[1]) / 6.0];
        for k in 1..=8 {
            let t = (k as f64) / 8.0;
            let mt = 1.0 - t;
            sampled.push([
                mt.powi(3) * p1[0]
                    + 3.0 * mt.powi(2) * t * c1[0]
                    + 3.0 * mt * t.powi(2) * c2[0]
                    + t.powi(3) * p2[0],
                mt.powi(3) * p1[1]
                    + 3.0 * mt.powi(2) * t * c1[1]
                    + 3.0 * mt * t.powi(2) * c2[1]
                    + t.powi(3) * p2[1],
            ]);
        }
    }
    sampled
}

fn font_slot(bold: bool, italic: bool) -> &'static str {
    match (bold, italic) {
        (true, true) => "boldItalic",
        (true, false) => "bold",
        (false, true) => "italic",
        (false, false) => "regular",
    }
}

fn raw_family_str(v: Option<&Value>) -> String {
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

fn resolve_font_name(raw: &str, font_map: &HashMap<String, String>) -> String {
    if raw.is_empty() {
        return font_map
            .get("")
            .cloned()
            .unwrap_or_else(|| "MiSans".to_string());
    }
    font_map
        .get(raw)
        .cloned()
        .unwrap_or_else(|| raw.to_string())
}

fn add_text_font_usage(
    usage: &mut BTreeMap<String, BTreeMap<String, BTreeSet<char>>>,
    content: &Value,
    theme: &Value,
    font_map: &HashMap<String, String>,
) {
    let st = text_style(content, theme);
    let txt = py_str_or_empty(content.get("text"));
    let paragraphs = parse_rich_text(&Value::String(txt), theme);
    let st_bold = st.get("bold").and_then(Value::as_bool).unwrap_or(false);
    let st_italic = st.get("italic").and_then(Value::as_bool).unwrap_or(false);
    let st_fam = raw_family_str(st.get("fontFamily"));
    for para in paragraphs {
        let prefix = if para.list_kind == "ol" {
            format!("{}. ", para.list_index)
        } else if !para.list_kind.is_empty() {
            "• ".to_string()
        } else {
            String::new()
        };
        for (ri, run) in para.runs.iter().enumerate() {
            let fam_raw = if !run.font_family.is_empty() {
                run.font_family.as_str()
            } else {
                st_fam.as_str()
            };
            let family = resolve_font_name(fam_raw, font_map);
            let slot = font_slot(run.bold || st_bold, run.italic || st_italic);
            let chars = usage
                .entry(family)
                .or_default()
                .entry(slot.to_string())
                .or_default();
            if ri == 0 {
                for ch in prefix.chars() {
                    chars.insert(ch);
                }
            }
            for ch in run.text.chars() {
                chars.insert(ch);
            }
        }
    }
}

pub fn collect_font_usage(
    deck: &Value,
    font_map: &HashMap<String, String>,
    chart_font: &str,
) -> Value {
    let theme = deck.get("theme").unwrap_or(&Value::Null);
    let mut usage: BTreeMap<String, BTreeMap<String, BTreeSet<char>>> = BTreeMap::new();
    let empty_vec = Vec::new();
    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .unwrap_or(&empty_vec);
    for page in pages {
        let elements = page
            .get("elements")
            .and_then(Value::as_array)
            .unwrap_or(&empty_vec);
        for el in elements {
            if !el.is_object() {
                continue;
            }
            match el.get("elementType").and_then(Value::as_str) {
                Some("text") => {
                    add_text_font_usage(
                        &mut usage,
                        el.get("content").unwrap_or(&Value::Null),
                        theme,
                        font_map,
                    );
                }
                Some("chart") => {
                    let data = el.get("data").unwrap_or(&Value::Null);
                    let chars = usage
                        .entry(chart_font.to_string())
                        .or_default()
                        .entry("regular".to_string())
                        .or_default();
                    for ch in "0123456789.,%+-−eE ".chars() {
                        chars.insert(ch);
                    }
                    if let Some(cats) = data.get("categories").and_then(Value::as_array) {
                        for c in cats {
                            for ch in py_str(c).chars() {
                                chars.insert(ch);
                            }
                        }
                    }
                    if let Some(series) = data.get("series").and_then(Value::as_array) {
                        for s in series {
                            if !s.is_object() {
                                continue;
                            }
                            for ch in py_str_or_empty(s.get("name")).chars() {
                                chars.insert(ch);
                            }
                            if let Some(vals) = s.get("values").and_then(Value::as_array) {
                                for v in vals {
                                    for ch in py_str(v).chars() {
                                        chars.insert(ch);
                                    }
                                }
                            }
                        }
                    }
                }
                Some("table") => {
                    let rows = table_rows(el);
                    let n_rows = rows.len();
                    let n_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
                    let tstyle = table_style(el.get("style").unwrap_or(&Value::Null), theme);
                    let mut grid: Vec<Vec<Option<Value>>> = vec![vec![None; n_cols]; n_rows];
                    let mut covered: HashSet<(usize, usize)> = HashSet::new();
                    for (ri, row) in rows.iter().enumerate() {
                        let mut ci = 0usize;
                        for cell in row {
                            while covered.contains(&(ri, ci)) {
                                ci += 1;
                            }
                            if ci >= n_cols || !cell.is_object() {
                                continue;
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
                                        covered.insert((ri + dr, ci + dc));
                                    }
                                }
                            }
                            ci += cs;
                        }
                    }
                    for (ri, grid_row) in grid.iter().enumerate().take(n_rows) {
                        for (ci, slot) in grid_row.iter().enumerate().take(n_cols) {
                            if covered.contains(&(ri, ci)) {
                                continue;
                            }
                            let Some(ref cell) = *slot else {
                                continue;
                            };
                            let st = cell_style(cell, ri, ci, n_rows, n_cols, &tstyle, theme);
                            let cc = cell_content(cell);
                            let mut content_map = Map::new();
                            content_map.insert(
                                "text".to_string(),
                                cc.get("text")
                                    .filter(|v| !v.is_null())
                                    .cloned()
                                    .unwrap_or_else(|| json!("")),
                            );
                            let align = cc
                                .get("align")
                                .or_else(|| st.get("align"))
                                .cloned()
                                .unwrap_or_else(|| json!(["center", "middle"]));
                            content_map.insert("align".to_string(), align);
                            for k in [
                                "color",
                                "fontSize",
                                "fontFamily",
                                "bold",
                                "italic",
                                "lineHeight",
                                "letterSpacing",
                            ] {
                                if let Some(v) = st.get(k) {
                                    content_map.insert(k.to_string(), v.clone());
                                }
                            }
                            add_text_font_usage(
                                &mut usage,
                                &Value::Object(content_map),
                                theme,
                                font_map,
                            );
                        }
                    }
                }
                _ => {}
            }
        }
    }

    let mut out = Map::new();
    for (fam, slots) in usage {
        let mut sm = Map::new();
        for (slot, chars) in slots {
            let s: String = chars.into_iter().collect();
            sm.insert(slot, Value::String(s));
        }
        out.insert(fam, Value::Object(sm));
    }
    Value::Object(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sample_svg_path_samples_rect_curves_and_smooth_lines_accurately() {
        let rect = sample_svg_path("M0,0 H100 V50 H0 Z", 4);
        assert_eq!(
            rect,
            vec![
                [0.0, 0.0],
                [100.0, 0.0],
                [100.0, 50.0],
                [0.0, 50.0],
                [0.0, 0.0]
            ]
        );
        let open_rect = sample_svg_path("M0,0 H100 V50 H0", 4);
        assert_eq!(
            open_rect,
            vec![[0.0, 0.0], [100.0, 0.0], [100.0, 50.0], [0.0, 50.0]]
        );

        let quad = sample_svg_path("M0,0 Q50,100 100,0", 2);
        assert_eq!(quad.len(), 3);
        assert_eq!(quad[0], [0.0, 0.0]);
        assert!((quad[1][0] - 50.0).abs() < 1e-6 && (quad[1][1] - 50.0).abs() < 1e-6);
        assert_eq!(quad[2], [100.0, 0.0]);

        let short = sample_smooth_line(&[[0.0, 0.0], [10.0, 10.0]]);
        assert_eq!(short, vec![[0.0, 0.0], [10.0, 10.0]]);

        let smooth = sample_smooth_line(&[[0.0, 0.0], [50.0, 20.0], [100.0, 0.0]]);
        assert_eq!(smooth.len(), 1 + 2 * 8);
        assert_eq!(smooth[0], [0.0, 0.0]);
        assert_eq!(*smooth.last().unwrap(), [100.0, 0.0]);
    }

    #[test]
    fn collect_font_usage_tracks_text_tables_and_charts_by_family_and_weight_slot() {
        let deck = json!({
            "theme": {
                "textStyles": {
                    "title": {"fontFamily": "Inter", "bold": true}
                },
                "tableStyles": {
                    "default": {"firstRowStyle": {"bold": true}}
                }
            },
            "pages": [{
                "elements": [
                    {
                        "elementType": "text",
                        "content": {
                            "style": "$title",
                            "text": "<ul><li>Hi <em>italic</em></li></ul>"
                        }
                    },
                    {
                        "elementType": "table",
                        "style": "$default",
                        "rows": [
                            [{"text": "Hdr", "colSpan": 2}],
                            [{"text": "A"}, {"text": "B"}]
                        ]
                    },
                    {
                        "elementType": "chart",
                        "data": {
                            "categories": ["Q1"],
                            "series": [{"name": "Rev", "values": [42]}]
                        }
                    }
                ]
            }]
        });
        let mut font_map = HashMap::new();
        font_map.insert("Inter".to_string(), "InterDisplay".to_string());

        let usage = collect_font_usage(&deck, &font_map, "ChartSans");
        let inter_bold = usage["InterDisplay"]["bold"].as_str().expect("bold slot");
        assert!(inter_bold.contains('•') && inter_bold.contains('H') && inter_bold.contains('i'));
        let inter_bi = usage["InterDisplay"]["boldItalic"]
            .as_str()
            .expect("boldItalic slot");
        assert!(inter_bi.contains('t') && inter_bi.contains('l'));

        let table_bold = usage["MiSans"]["bold"].as_str().expect("table header bold");
        assert!(table_bold.contains('H') && table_bold.contains('d'));
        let table_reg = usage["MiSans"]["regular"]
            .as_str()
            .expect("table body regular");
        assert!(table_reg.contains('A') && table_reg.contains('B'));

        let chart_reg = usage["ChartSans"]["regular"].as_str().expect("chart font");
        assert!(chart_reg.contains('Q') && chart_reg.contains('R') && chart_reg.contains('4'));
    }
}
