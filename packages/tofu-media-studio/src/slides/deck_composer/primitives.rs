//! Shared PPTD element builders, text sanitizers, ID deduplication, and
//! workspace-confined image data-URI inlining for browser previews.

#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::common::{compact_ws, html_escape, py_round, py_str_or_empty};

pub(super) fn bounds(x: f64, y: f64, w: f64, h: f64) -> Value {
    json!([
        py_round(x, 2),
        py_round(y, 2),
        py_round(w, 2),
        py_round(h, 2)
    ])
}

pub(super) fn make_text_el(
    id: &str,
    b: (f64, f64, f64, f64),
    text: String,
    style: &str,
    align: (&str, &str),
    extras: &[(&str, Value)],
) -> Value {
    let mut content = Map::new();
    content.insert("style".into(), json!(style));
    content.insert("align".into(), json!([align.0, align.1]));
    content.insert("wrap".into(), json!(true));
    content.insert("fit".into(), json!("shrink"));
    content.insert("text".into(), json!(text));
    for (k, v) in extras {
        content.insert((*k).to_owned(), v.clone());
    }
    json!({
        "elementId": id,
        "elementType": "text",
        "bounds": bounds(b.0, b.1, b.2, b.3),
        "content": Value::Object(content),
    })
}

pub(super) fn make_shape_el(
    id: &str,
    b: (f64, f64, f64, f64),
    shape_name: &str,
    fill_color: &str,
    border_color: Option<&str>,
    opacity: Option<f64>,
) -> Value {
    let mut obj = Map::new();
    obj.insert("elementId".into(), json!(id));
    obj.insert("elementType".into(), json!("shape"));
    obj.insert("bounds".into(), bounds(b.0, b.1, b.2, b.3));
    obj.insert("shapeName".into(), json!(shape_name));
    if shape_name == "roundRect" && b.2.min(b.3) > 24.0 {
        // Crisp editorial card corner radius (OOXML default 16667 renders as giant pill corners on tall cards)
        obj.insert("adjustments".into(), json!([4500]));
    }
    obj.insert("fill".into(), json!({"type": "solid", "color": fill_color}));
    if let Some(bc) = border_color.filter(|s| !s.is_empty()) {
        obj.insert(
            "border".into(),
            json!({"style": "solid", "width": 1, "color": bc}),
        );
    }
    if let Some(op) = opacity {
        obj.insert("opacity".into(), json!(op));
    }
    Value::Object(obj)
}

pub(super) fn bullet_rich_html(items: &[String]) -> String {
    items
        .iter()
        .map(|raw| {
            let trimmed = raw.trim();
            if let Some((lead, rest)) = trimmed
                .split_once("：")
                .or_else(|| trimmed.split_once(": "))
            {
                if !lead.is_empty() && lead.chars().count() <= 36 && !rest.trim().is_empty() {
                    return format!(
                        "<p>• <strong>{}</strong>: {}</p>",
                        html_escape(lead.trim(), true),
                        html_escape(rest.trim(), true)
                    );
                }
            }
            format!("<p>• {}</p>", html_escape(trimmed, true))
        })
        .collect::<Vec<_>>()
        .join("")
}

pub(super) fn string_list(val: Option<&Value>) -> Vec<String> {
    match val {
        Some(Value::Array(arr)) => arr
            .iter()
            .filter_map(|v| {
                if let Some(s) = v.as_str() {
                    let c = compact_ws(s, 400);
                    (!c.is_empty()).then_some(c)
                } else if let Some(obj) = v.as_object() {
                    let h = py_str_or_empty(
                        obj.get("title")
                            .or_else(|| obj.get("heading"))
                            .or_else(|| obj.get("label")),
                    );
                    let d = py_str_or_empty(
                        obj.get("detail")
                            .or_else(|| obj.get("body"))
                            .or_else(|| obj.get("text")),
                    );
                    let joined = match (h.trim(), d.trim()) {
                        ("", "") => String::new(),
                        (a, "") => a.to_owned(),
                        ("", b) => b.to_owned(),
                        (a, b) => format!("{a}: {b}"),
                    };
                    let c = compact_ws(&joined, 400);
                    (!c.is_empty()).then_some(c)
                } else {
                    None
                }
            })
            .collect(),
        Some(Value::String(s)) => s
            .lines()
            .map(|l| compact_ws(l.trim_start_matches(['-', '*', '•', ' ']), 400))
            .filter(|l| !l.is_empty())
            .collect(),
        _ => Vec::new(),
    }
}

pub(super) fn build_chart_element(
    id: &str,
    chart_val: &Value,
    b: (f64, f64, f64, f64),
) -> Option<Value> {
    let obj = chart_val.as_object()?;
    let mut el = obj.clone();
    el.insert("elementId".into(), json!(id));
    el.insert("elementType".into(), json!("chart"));
    el.insert("bounds".into(), bounds(b.0, b.1, b.2, b.3));
    if !el.contains_key("chartType") {
        let ct = obj.get("type").and_then(Value::as_str).unwrap_or("column");
        el.insert("chartType".into(), json!(ct));
    }
    if !el.get("data").is_some_and(Value::is_object) {
        let mut data = Map::new();
        if let Some(cats) = el.remove("categories").or_else(|| el.remove("labels")) {
            data.insert("categories".into(), cats);
        }
        if let Some(series) = el.remove("series") {
            data.insert("series".into(), series);
        }
        if !data.is_empty() {
            el.insert("data".into(), Value::Object(data));
        }
    }
    if !el.contains_key("showValues") {
        el.insert("showValues".into(), json!(true));
    }
    Some(Value::Object(el))
}

pub(super) fn build_table_element(
    id: &str,
    table_val: &Value,
    b: (f64, f64, f64, f64),
) -> Option<Value> {
    let (headers, raw_rows) = if let Some(obj) = table_val.as_object() {
        let headers = obj.get("headers").and_then(Value::as_array).cloned();
        let rows = obj
            .get("rows")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        (headers, rows)
    } else {
        let arr = table_val.as_array()?;
        (None, arr.clone())
    };

    let mut norm_rows: Vec<Value> = Vec::new();
    let normalize_row = |row: &Value| -> Option<Vec<Value>> {
        let arr = row.as_array()?;
        Some(
            arr.iter()
                .map(|cell| {
                    if cell.is_object() {
                        cell.clone()
                    } else {
                        json!({"text": py_str_or_empty(Some(cell))})
                    }
                })
                .collect(),
        )
    };
    if let Some(hdr) = headers {
        let hdr_cells: Vec<Value> = hdr
            .iter()
            .map(|c| {
                if c.is_object() {
                    c.clone()
                } else {
                    json!({"text": py_str_or_empty(Some(c))})
                }
            })
            .collect();
        if !hdr_cells.is_empty() {
            norm_rows.push(Value::Array(hdr_cells));
        }
    }
    for r in &raw_rows {
        if let Some(cells) = normalize_row(r) {
            if !cells.is_empty() {
                norm_rows.push(Value::Array(cells));
            }
        }
    }
    if norm_rows.is_empty() {
        return None;
    }
    let cols = norm_rows
        .iter()
        .filter_map(|r| r.as_array().map(Vec::len))
        .max()
        .unwrap_or(1)
        .max(1);
    let rcount = norm_rows.len().max(1);
    let col_widths = vec![py_round(1.0 / cols as f64, 4); cols];
    let row_heights = vec![py_round(1.0 / rcount as f64, 4); rcount];

    Some(json!({
        "elementId": id,
        "elementType": "table",
        "bounds": bounds(b.0, b.1, b.2, b.3),
        "style": "default",
        "columnWidths": col_widths,
        "rowHeights": row_heights,
        "rows": norm_rows,
    }))
}

pub(in crate::slides) fn ensure_unique_element_ids(elements: &mut [Value], page_num: usize) {
    let mut seen: HashSet<String> = HashSet::new();
    for (idx, el) in elements.iter_mut().enumerate() {
        let Some(obj) = el.as_object_mut() else {
            continue;
        };
        let mut eid = obj
            .get("elementId")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        if eid.is_empty() {
            let etype = obj
                .get("elementType")
                .and_then(Value::as_str)
                .unwrap_or("el");
            eid = format!("p{page_num}-{etype}-{}", idx + 1);
        }
        if !seen.insert(eid.clone()) {
            let mut suffix = 2usize;
            while !seen.insert(format!("{eid}-{suffix}")) {
                suffix += 1;
            }
            eid = format!("{eid}-{suffix}");
        }
        obj.insert("elementId".into(), json!(eid));
    }
}

pub(super) fn extract_page_title(page: &Value, idx: usize) -> String {
    if let Some(t) = page
        .get("title")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        return compact_ws(t, 120);
    }
    if let Some(elements) = page.get("elements").and_then(Value::as_array) {
        for el in elements {
            if el.get("elementType").and_then(Value::as_str) != Some("text") {
                continue;
            }
            let eid = py_str_or_empty(el.get("elementId")).to_ascii_lowercase();
            let style = py_str_or_empty(el.get("content").and_then(|c| c.get("style")));
            if eid.contains("title") || eid.contains("headline") || style == "$title" {
                let raw = py_str_or_empty(el.get("content").and_then(|c| c.get("text")));
                let stripped = strip_simple_tags(&raw);
                if !stripped.is_empty() {
                    return compact_ws(&stripped, 120);
                }
            }
        }
        for el in elements {
            if el.get("elementType").and_then(Value::as_str) == Some("text") {
                let raw = py_str_or_empty(el.get("content").and_then(|c| c.get("text")));
                let stripped = strip_simple_tags(&raw);
                if !stripped.is_empty() {
                    return compact_ws(&stripped, 120);
                }
            }
        }
    }
    format!("Slide {}", idx + 1)
}

pub(super) fn strip_simple_tags(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut in_tag = false;
    for ch in raw.chars() {
        match ch {
            '<' => {
                in_tag = true;
                out.push(' ');
            }
            '>' => in_tag = false,
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    compact_ws(&out, 400)
}

fn encode_base64_std(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn inline_image_as_data_uri(raw_src: &str, deck_root: &str) -> Option<String> {
    let trimmed = raw_src.trim();
    if trimmed.is_empty()
        || trimmed.starts_with("data:")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("https://")
    {
        return None;
    }
    let root = Path::new(deck_root);
    let cand = if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else if !deck_root.is_empty() {
        root.join(trimmed)
    } else {
        PathBuf::from(trimmed)
    };
    let canon_target = std::fs::canonicalize(&cand).ok()?;
    if !deck_root.is_empty() && !canon_target.starts_with(std::fs::canonicalize(root).ok()?) {
        return None;
    }
    let ext = canon_target.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        // Embed local math and figure artwork as image data, never as raw HTML.
        "svg" => "image/svg+xml",
        _ => return None,
    };
    let bytes = std::fs::read(&canon_target).ok()?;
    if bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    Some(format!("data:{mime};base64,{}", encode_base64_std(&bytes)))
}

pub(super) fn inline_local_page_images(page: &Value, deck_root: &str) -> Value {
    let mut cloned = page.clone();
    if let Some(bg) = cloned.get_mut("background").and_then(Value::as_object_mut) {
        if bg.get("type").and_then(Value::as_str) == Some("image") {
            if let Some(src) = bg.get("src").and_then(Value::as_str).map(str::to_owned) {
                if let Some(uri) = inline_image_as_data_uri(&src, deck_root) {
                    bg.insert("src".into(), json!(uri));
                }
            }
        }
    }
    if let Some(elements) = cloned.get_mut("elements").and_then(Value::as_array_mut) {
        for el in elements {
            if el.get("elementType").and_then(Value::as_str) != Some("image") {
                continue;
            }
            if let Some(src) = el.get("src").and_then(Value::as_str).map(str::to_owned) {
                if let Some(uri) = inline_image_as_data_uri(&src, deck_root) {
                    if let Some(obj) = el.as_object_mut() {
                        obj.insert("src".into(), json!(uri));
                    }
                }
            }
        }
    }
    cloned
}

pub(super) fn renumber_deck_pages(deck: &mut Value) {
    let Some(pages) = deck.get_mut("pages").and_then(Value::as_array_mut) else {
        return;
    };
    let total = pages.len();
    for (idx, page) in pages.iter_mut().enumerate() {
        if let Some(obj) = page.as_object_mut() {
            obj.insert("path".into(), json!(format!("pages/{:02}.page", idx + 1)));
            if let Some(els) = obj.get_mut("elements").and_then(Value::as_array_mut) {
                for el in els {
                    if el.get("elementId").and_then(Value::as_str) == Some("slide-pagenum") {
                        if let Some(content) = el.get_mut("content").and_then(Value::as_object_mut)
                        {
                            content.insert(
                                "text".into(),
                                json!(format!("{:02} / {:02}", idx + 1, total)),
                            );
                        }
                    }
                }
            }
        }
    }
}
