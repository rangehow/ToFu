//! High-level editable slide-deck composer, `.pptd.json` sidecar persistence,
//! live deterministic page patching/restyling, browser preview manifest builder,
//! and speaker-notes-to-narration extractor.
//!
//! Accepts BOTH:
//! - Full low-level PPTD pages (`elements` + `components` + `motion` + `notes`), and
//! - High-level semantic layout slides (`layout`: `cover`, `section`, `agenda`,
//!   `kpi_grid`, `two_column`, `chart_insight`, `table_summary`, `comparison`,
//!   `timeline`, `process`, `quote`, `code_demo`, `content`, `closing`),
//!
//! compiling everything into 100% native editable OOXML primitives so every
//! exported `.pptx` can be freely edited in PowerPoint/WPS/Keynote AND in
//! ToFu's browser Slide Studio without a second renderer or flattened images.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use super::author::{raise_to_legibility_floor_data, validate_page_data};
use super::components::expand_page_components;
use super::contracts::{
    normalise_slide_material, normalise_slide_page_count, normalise_slide_size,
    normalise_slide_topic,
};
use super::export_pptx::write_pptx_package;
use super::import_pptx::{pptx_geometry, pptx_template_metadata};
use super::material::material_cards;
use super::ooxml::atomic_write_bytes;
use super::patch::apply_ops;
use super::pptx_qa::inspect_pptx_package;
use super::render_html::render_page_html;
use super::theme_ops::{
    apply_manifest_theme_mutation, find_theme_preset, list_theme_presets, preset_to_theme_tokens,
    resolve_deck_theme, validate_font_roles, validate_palette_colors,
};
use crate::common::{compact_ws, html_escape, py_round, py_str_or_empty, RpcError, RpcResult};

pub const SEMANTIC_LAYOUTS: &[&str] = &[
    "cover",
    "section",
    "agenda",
    "kpi_grid",
    "two_column",
    "chart_insight",
    "table_summary",
    "comparison",
    "timeline",
    "process",
    "quote",
    "code_demo",
    "content",
    "closing",
];

/// Compute the companion editable `.pptd.json` sidecar path for a `.pptx` file
/// (or return the path itself if it already ends in `.pptd.json`).
pub fn sidecar_path_for_pptx(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if s.ends_with(".pptd.json") {
        return path.to_path_buf();
    }
    if let Some(stem) = s.strip_suffix(".pptx") {
        PathBuf::from(format!("{stem}.pptd.json"))
    } else if let Some(stem) = s.strip_suffix(".PPTX") {
        PathBuf::from(format!("{stem}.pptd.json"))
    } else {
        path.with_extension("pptd.json")
    }
}

/// Compute the paired `.pptx` path for a `.pptd.json` sidecar (or return `.pptx` unchanged).
pub fn pptx_path_for_deck(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stem) = s.strip_suffix(".pptd.json") {
        PathBuf::from(format!("{stem}.pptx"))
    } else {
        path.to_path_buf()
    }
}

/// Rich planning endpoint used by `slides_plan`: normalizes topic, page count,
/// canvas dimensions, grounded material cards, curated theme presets, and
/// authoring layout guidance.
pub fn plan_slide_deck(payload: &Value) -> RpcResult<Value> {
    let topic = normalise_slide_topic(payload.get("topic"))?;
    let pages =
        normalise_slide_page_count(payload.get("page_count").or_else(|| payload.get("pages")));
    let (width, height) = normalise_slide_size(payload.get("size"))?;
    let material = normalise_slide_material(payload.get("material"));
    let cards = if material.is_empty() {
        Vec::new()
    } else {
        material_cards(&material)
    };
    let requested_theme = payload
        .get("theme_preset")
        .or_else(|| payload.get("theme"))
        .or_else(|| payload.get("style"))
        .and_then(Value::as_str)
        .and_then(find_theme_preset)
        .map(|p| p.id)
        .unwrap_or("editorial_ink");

    let arc = recommend_slide_arc(pages);
    Ok(json!({
        "ok": true,
        "topic": topic,
        "page_count": pages,
        "size": [width, height],
        "recommended_theme": requested_theme,
        "material_cards": cards,
        "recommended_arc": arc,
        "theme_presets": list_theme_presets(),
        "supported_layouts": SEMANTIC_LAYOUTS,
        "supported_components": ["metric", "quote", "comparison", "timeline", "process", "code"],
        "supported_charts": ["column", "bar", "line", "pie", "area", "doughnut", "radar"],
    }))
}

fn recommend_slide_arc(pages: i64) -> Vec<Value> {
    let n = pages.clamp(1, 24) as usize;
    let middle_pool = [
        ("kpi_grid", "Core metrics & headline impact"),
        (
            "chart_insight",
            "Quantitative trend with native editable chart",
        ),
        (
            "two_column",
            "Mechanism, architecture, or structured evidence",
        ),
        ("comparison", "Before/after or trade-off comparison"),
        ("process", "Step-by-step workflow or execution stages"),
        ("table_summary", "Structured data matrix or benchmarks"),
        ("timeline", "Milestones and delivery roadmap"),
        ("quote", "Key insight, customer voice, or thesis callout"),
    ];
    let mut arc = Vec::with_capacity(n);
    for idx in 0..n {
        let (layout, role) = if idx == 0 {
            ("cover", "Opening title, subtitle & thesis")
        } else if idx + 1 == n && n >= 2 {
            ("closing", "Key takeaways & next actions")
        } else if idx == 1 && n >= 6 {
            ("agenda", "Executive narrative arc")
        } else {
            middle_pool[(idx - 1) % middle_pool.len()]
        };
        arc.push(json!({
            "page": idx + 1,
            "layout": layout,
            "role": role,
        }));
    }
    arc
}

fn bounds(x: f64, y: f64, w: f64, h: f64) -> Value {
    json!([
        py_round(x, 2),
        py_round(y, 2),
        py_round(w, 2),
        py_round(h, 2)
    ])
}

fn make_text_el(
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

fn make_shape_el(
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

fn bullet_rich_html(items: &[String]) -> String {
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

fn string_list(val: Option<&Value>) -> Vec<String> {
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

fn infer_semantic_layout(page: &Map<String, Value>, page_idx: usize, total_pages: usize) -> String {
    if let Some(explicit) = page
        .get("layout")
        .or_else(|| page.get("pageType"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"))
        .filter(|s| SEMANTIC_LAYOUTS.contains(&s.as_str()))
    {
        return explicit;
    }
    if page.get("chart").is_some_and(Value::is_object) {
        return "chart_insight".to_owned();
    }
    if page.get("table").is_some_and(Value::is_object)
        || page.get("rows").is_some_and(Value::is_array)
    {
        return "table_summary".to_owned();
    }
    if page.get("metrics").is_some_and(Value::is_array) {
        return "kpi_grid".to_owned();
    }
    if page.get("left").is_some_and(Value::is_object)
        && page.get("right").is_some_and(Value::is_object)
    {
        return "comparison".to_owned();
    }
    if page
        .get("quote")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return "quote".to_owned();
    }
    if page
        .get("code")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return "code_demo".to_owned();
    }
    if page.get("steps").is_some_and(Value::is_array) {
        return "process".to_owned();
    }
    if page.get("milestones").is_some_and(Value::is_array) {
        return "timeline".to_owned();
    }
    if page.get("columns").is_some_and(Value::is_array)
        || (page.get("image").is_some() && !string_list(page.get("bullets")).is_empty())
    {
        return "two_column".to_owned();
    }
    if page_idx == 0 {
        return "cover".to_owned();
    }
    if page_idx + 1 == total_pages && total_pages >= 2 && page.get("cta").is_some() {
        return "closing".to_owned();
    }
    "content".to_owned()
}

fn add_header_chrome(
    elements: &mut Vec<Value>,
    w: f64,
    h: f64,
    kicker: &str,
    title: &str,
    subtitle: &str,
    page_idx: usize,
    total_pages: usize,
) -> f64 {
    let margin_x = w * 0.055;
    let content_w = w - margin_x * 2.0;

    // Subtle top accent bar (shared id `chrome-bar` enables crisp PowerPoint Morph continuity)
    elements.push(make_shape_el(
        "chrome-bar",
        (margin_x, h * 0.055, w * 0.045, 5.0),
        "roundRect",
        "$accent",
        None,
        None,
    ));

    let mut cursor_y = h * 0.075;
    if !kicker.is_empty() {
        elements.push(make_text_el(
            "slide-kicker",
            (margin_x + w * 0.055, h * 0.044, content_w * 0.72, h * 0.04),
            kicker.to_uppercase(),
            "$caption",
            ("left", "middle"),
            &[
                ("bold", json!(true)),
                ("color", json!("$accent")),
                ("fontSize", json!(13)),
            ],
        ));
    }
    if !title.is_empty() {
        let title_h = if title.chars().count() > 42 {
            h * 0.13
        } else {
            h * 0.095
        };
        elements.push(make_text_el(
            "slide-title",
            (margin_x, cursor_y, content_w, title_h),
            title.to_owned(),
            "$title",
            ("left", "middle"),
            &[(
                "fontSize",
                json!(py_round((w * 0.028).clamp(28.0, 40.0), 1)),
            )],
        ));
        cursor_y += title_h + h * 0.008;
    }
    if !subtitle.is_empty() {
        let sub_h = h * 0.055;
        elements.push(make_text_el(
            "slide-subtitle",
            (margin_x, cursor_y, content_w, sub_h),
            subtitle.to_owned(),
            "$caption",
            ("left", "top"),
            &[("fontSize", json!(16)), ("color", json!("$muted"))],
        ));
        cursor_y += sub_h + h * 0.012;
    } else {
        cursor_y += h * 0.012;
    }

    // Thin divider rule below header
    elements.push(make_shape_el(
        "chrome-divider",
        (margin_x, cursor_y, content_w, 1.5),
        "rect",
        "$hairline",
        None,
        None,
    ));

    // Footer page number
    elements.push(make_text_el(
        "slide-pagenum",
        (w - margin_x - 84.0, h * 0.925, 84.0, h * 0.045),
        format!("{:02} / {:02}", page_idx + 1, total_pages),
        "$caption",
        ("right", "middle"),
        &[("fontSize", json!(12)), ("color", json!("$muted"))],
    ));

    cursor_y + h * 0.025
}

fn build_chart_element(id: &str, chart_val: &Value, b: (f64, f64, f64, f64)) -> Option<Value> {
    let obj = chart_val.as_object()?;
    let mut el = obj.clone();
    el.insert("elementId".into(), json!(id));
    el.insert("elementType".into(), json!("chart"));
    el.insert("bounds".into(), bounds(b.0, b.1, b.2, b.3));
    if !el.contains_key("chartType") {
        let ct = obj.get("type").and_then(Value::as_str).unwrap_or("column");
        el.insert("chartType".into(), json!(ct));
    }
    // Accept both canonical `{data: {categories, series}}` and ergonomic top-level
    // `{categories, series}` / `{labels, series}` so every model emits valid native charts.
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
    Some(Value::Object(el))
}

fn build_table_element(id: &str, table_val: &Value, b: (f64, f64, f64, f64)) -> Option<Value> {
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

/// Compile a high-level semantic slide definition into native editable PPTD elements/components.
fn compile_semantic_page(
    page_obj: &Map<String, Value>,
    page_idx: usize,
    total_pages: usize,
    w: f64,
    h: f64,
    auto_motion: bool,
) -> Value {
    let layout = infer_semantic_layout(page_obj, page_idx, total_pages);
    let title = compact_ws(
        &py_str_or_empty(page_obj.get("title").or_else(|| page_obj.get("headline"))),
        180,
    );
    let subtitle = compact_ws(
        &py_str_or_empty(page_obj.get("subtitle").or_else(|| page_obj.get("summary"))),
        260,
    );
    let kicker = compact_ws(
        &py_str_or_empty(page_obj.get("kicker").or_else(|| page_obj.get("section"))),
        80,
    );
    let footer_note = compact_ws(
        &py_str_or_empty(
            page_obj
                .get("takeaway")
                .or_else(|| page_obj.get("caption"))
                .or_else(|| page_obj.get("source")),
        ),
        240,
    );
    let bullets = string_list(
        page_obj
            .get("bullets")
            .or_else(|| page_obj.get("points"))
            .or_else(|| page_obj.get("body")),
    );
    let notes = py_str_or_empty(
        page_obj
            .get("notes")
            .or_else(|| page_obj.get("speaker_notes")),
    );
    let margin_x = w * 0.055;
    let content_w = w - margin_x * 2.0;

    let mut elements: Vec<Value> = Vec::new();
    let mut components: Vec<Value> = Vec::new();
    let mut reveal_ids: Vec<String> = Vec::new();
    let mut emphasize_id: Option<String> = None;

    match layout.as_str() {
        "cover" => {
            let has_img = page_obj
                .get("image")
                .and_then(|v| v.as_str().or_else(|| v.get("src").and_then(Value::as_str)))
                .filter(|s| !s.trim().is_empty());
            let left_w = if has_img.is_some() {
                content_w * 0.56
            } else {
                content_w * 0.84
            };

            elements.push(make_shape_el(
                "chrome-bar",
                (margin_x, h * 0.22, w * 0.07, 6.0),
                "roundRect",
                "$accent",
                None,
                None,
            ));
            if !kicker.is_empty() {
                elements.push(make_text_el(
                    "cover-kicker",
                    (margin_x, h * 0.145, left_w, h * 0.05),
                    kicker.to_uppercase(),
                    "$caption",
                    ("left", "middle"),
                    &[
                        ("bold", json!(true)),
                        ("color", json!("$accent")),
                        ("fontSize", json!(15)),
                    ],
                ));
            }
            elements.push(make_text_el(
                "cover-title",
                (margin_x, h * 0.26, left_w, h * 0.28),
                if title.is_empty() {
                    "Presentation".to_owned()
                } else {
                    title.clone()
                },
                "$title",
                ("left", "middle"),
                &[(
                    "fontSize",
                    json!(py_round((w * 0.042).clamp(40.0, 58.0), 1)),
                )],
            ));
            if !subtitle.is_empty() {
                elements.push(make_text_el(
                    "cover-subtitle",
                    (margin_x, h * 0.56, left_w, h * 0.14),
                    subtitle.clone(),
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(20)), ("color", json!("$muted"))],
                ));
                reveal_ids.push("cover-subtitle".into());
            }
            let meta = compact_ws(
                &py_str_or_empty(
                    page_obj
                        .get("meta")
                        .or_else(|| page_obj.get("author"))
                        .or_else(|| page_obj.get("date")),
                ),
                160,
            );
            if !meta.is_empty() {
                elements.push(make_text_el(
                    "cover-meta",
                    (margin_x, h * 0.82, left_w, h * 0.06),
                    meta,
                    "$caption",
                    ("left", "middle"),
                    &[("fontSize", json!(14)), ("color", json!("$muted"))],
                ));
            }
            if let Some(src) = has_img {
                elements.push(json!({
                    "elementId": "cover-image",
                    "elementType": "image",
                    "bounds": bounds(margin_x + content_w * 0.60, h * 0.12, content_w * 0.40, h * 0.76),
                    "src": src,
                    "fit": {"mode": "cover"},
                }));
            }
        }
        "section" | "agenda" => {
            let items = string_list(page_obj.get("items"))
                .into_iter()
                .chain(bullets)
                .collect::<Vec<_>>();
            if items.is_empty() {
                elements.push(make_shape_el(
                    "chrome-bar",
                    (margin_x, h * 0.34, w * 0.08, 6.0),
                    "roundRect",
                    "$accent",
                    None,
                    None,
                ));
                if !kicker.is_empty() {
                    elements.push(make_text_el(
                        "section-kicker",
                        (margin_x, h * 0.25, content_w * 0.7, h * 0.06),
                        kicker.to_uppercase(),
                        "$caption",
                        ("left", "middle"),
                        &[
                            ("bold", json!(true)),
                            ("color", json!("$accent")),
                            ("fontSize", json!(16)),
                        ],
                    ));
                }
                elements.push(make_text_el(
                    "section-title",
                    (margin_x, h * 0.38, content_w * 0.85, h * 0.22),
                    if title.is_empty() {
                        "Section".to_owned()
                    } else {
                        title.clone()
                    },
                    "$title",
                    ("left", "middle"),
                    &[("fontSize", json!(48))],
                ));
                if !subtitle.is_empty() {
                    elements.push(make_text_el(
                        "section-subtitle",
                        (margin_x, h * 0.62, content_w * 0.78, h * 0.12),
                        subtitle.clone(),
                        "$body",
                        ("left", "top"),
                        &[("color", json!("$muted")), ("fontSize", json!(20))],
                    ));
                }
            } else {
                let top = add_header_chrome(
                    &mut elements,
                    w,
                    h,
                    &kicker,
                    &title,
                    &subtitle,
                    page_idx,
                    total_pages,
                );
                let avail_h = (h * 0.89 - top).max(160.0);
                let count = items.len().min(6);
                let cols = if count <= 3 {
                    count.max(1)
                } else {
                    count.div_ceil(2)
                };
                let rows = count.div_ceil(cols);
                let gap_x = w * 0.02;
                let gap_y = h * 0.025;
                let card_w = (content_w - gap_x * (cols - 1) as f64) / cols as f64;
                let card_h = (avail_h - gap_y * (rows - 1) as f64) / rows as f64;
                for (i, item) in items.iter().take(count).enumerate() {
                    let r = i / cols;
                    let c = i % cols;
                    let cx = margin_x + c as f64 * (card_w + gap_x);
                    let cy = top + r as f64 * (card_h + gap_y);
                    elements.push(make_shape_el(
                        &format!("agenda-card-{}", i + 1),
                        (cx, cy, card_w, card_h),
                        "roundRect",
                        "$bg",
                        Some("$hairline"),
                        None,
                    ));
                    elements.push(make_text_el(
                        &format!("agenda-num-{}", i + 1),
                        (
                            cx + card_w * 0.08,
                            cy + card_h * 0.10,
                            card_w * 0.35,
                            card_h * 0.28,
                        ),
                        format!("{:02}", i + 1),
                        "$bignum",
                        ("left", "middle"),
                        &[("fontSize", json!(34)), ("color", json!("$accent"))],
                    ));
                    let tid = format!("agenda-item-{}", i + 1);
                    elements.push(make_text_el(
                        &tid,
                        (
                            cx + card_w * 0.08,
                            cy + card_h * 0.42,
                            card_w * 0.84,
                            card_h * 0.50,
                        ),
                        item.clone(),
                        "$body",
                        ("left", "top"),
                        &[("fontSize", json!(18)), ("bold", json!(true))],
                    ));
                    reveal_ids.push(tid);
                }
            }
        }
        "kpi_grid" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let metrics = page_obj
                .get("metrics")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let count = metrics.len().clamp(1, 4);
            let gap = w * 0.022;
            let card_w = (content_w - gap * (count - 1) as f64) / count as f64;
            let has_bottom = !footer_note.is_empty() || !bullets.is_empty();
            let card_h = if has_bottom {
                (h * 0.72 - top).max(200.0)
            } else {
                (h * 0.86 - top).max(240.0)
            };

            for (i, m) in metrics.iter().take(4).enumerate() {
                let cx = margin_x + i as f64 * (card_w + gap);
                elements.push(make_shape_el(
                    &format!("kpi-card-{}", i + 1),
                    (cx, top, card_w, card_h),
                    "roundRect",
                    "$bg",
                    Some("$hairline"),
                    None,
                ));
                elements.push(make_shape_el(
                    &format!("kpi-accent-{}", i + 1),
                    (cx, top, card_w, 5.0),
                    "rect",
                    if i == 0 { "$accent" } else { "$primary" },
                    None,
                    None,
                ));
                let mut comp = m.as_object().cloned().unwrap_or_default();
                let cid = format!("kpi-{}", i + 1);
                comp.insert("componentId".into(), json!(cid));
                comp.insert("componentType".into(), json!("metric"));
                comp.insert(
                    "bounds".into(),
                    bounds(
                        cx + card_w * 0.08,
                        top + card_h * 0.10,
                        card_w * 0.84,
                        card_h * 0.82,
                    ),
                );
                if i == 0 {
                    emphasize_id = Some(format!("{cid}--value"));
                }
                reveal_ids.push(format!("{cid}--value"));
                components.push(Value::Object(comp));
            }
            if has_bottom {
                let note_text = if !footer_note.is_empty() {
                    footer_note.clone()
                } else {
                    bullet_rich_html(&bullets)
                };
                elements.push(make_text_el(
                    "kpi-takeaway",
                    (
                        margin_x,
                        top + card_h + h * 0.03,
                        content_w,
                        (h * 0.89 - (top + card_h + h * 0.03)).max(64.0),
                    ),
                    note_text,
                    "$body",
                    ("left", "middle"),
                    &[("fontSize", json!(16))],
                ));
            }
        }
        "chart_insight" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let body_h = (h * 0.88 - top).max(240.0);
            let gap = w * 0.025;
            let chart_w = if bullets.is_empty() && footer_note.is_empty() {
                content_w
            } else {
                content_w * 0.62
            };
            if let Some(chart_val) = page_obj.get("chart") {
                if let Some(el) =
                    build_chart_element("main-chart", chart_val, (margin_x, top, chart_w, body_h))
                {
                    elements.push(el);
                    reveal_ids.push("main-chart".into());
                }
            }
            if chart_w < content_w {
                let rx = margin_x + chart_w + gap;
                let rw = content_w - chart_w - gap;
                elements.push(make_shape_el(
                    "insight-panel",
                    (rx, top, rw, body_h),
                    "roundRect",
                    "$bg",
                    Some("$hairline"),
                    None,
                ));
                elements.push(make_text_el(
                    "insight-heading",
                    (rx + rw * 0.07, top + body_h * 0.05, rw * 0.86, h * 0.055),
                    compact_ws(&py_str_or_empty(page_obj.get("insight_title")), 80)
                        .if_empty_then("Key Takeaways"),
                    "$body",
                    ("left", "middle"),
                    &[
                        ("bold", json!(true)),
                        ("color", json!("$primary")),
                        ("fontSize", json!(20)),
                    ],
                ));
                let body_txt = if !bullets.is_empty() {
                    bullet_rich_html(&bullets)
                } else {
                    footer_note.clone()
                };
                elements.push(make_text_el(
                    "insight-body",
                    (
                        rx + rw * 0.07,
                        top + body_h * 0.19,
                        rw * 0.86,
                        body_h * 0.76,
                    ),
                    body_txt,
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(16))],
                ));
                reveal_ids.push("insight-body".into());
            }
        }
        "table_summary" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let has_takeaway = !footer_note.is_empty() || !bullets.is_empty();
            let tbl_h = if has_takeaway {
                (h * 0.74 - top).max(200.0)
            } else {
                (h * 0.88 - top).max(240.0)
            };
            let tbl_src = page_obj.get("table").or_else(|| page_obj.get("rows"));
            if let Some(src) = tbl_src {
                if let Some(el) =
                    build_table_element("main-table", src, (margin_x, top, content_w, tbl_h))
                {
                    elements.push(el);
                    reveal_ids.push("main-table".into());
                }
            }
            if has_takeaway {
                let txt = if !footer_note.is_empty() {
                    footer_note.clone()
                } else {
                    bullet_rich_html(&bullets)
                };
                elements.push(make_text_el(
                    "table-takeaway",
                    (
                        margin_x,
                        top + tbl_h + h * 0.025,
                        content_w,
                        (h * 0.90 - (top + tbl_h + h * 0.025)).max(56.0),
                    ),
                    txt,
                    "$body",
                    ("left", "middle"),
                    &[("fontSize", json!(15)), ("color", json!("$muted"))],
                ));
            }
        }
        "comparison" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let body_h = (h * 0.87 - top).max(240.0);
            let left = page_obj
                .get("left")
                .cloned()
                .unwrap_or_else(|| json!({"heading": "Option A", "points": bullets}));
            let right = page_obj
                .get("right")
                .cloned()
                .unwrap_or_else(|| json!({"heading": "Option B", "points": ["—"]}));
            components.push(json!({
                "componentId": "cmp-main",
                "componentType": "comparison",
                "bounds": bounds(margin_x, top, content_w, body_h),
                "left": left,
                "right": right,
            }));
            reveal_ids.push("cmp-main--left-points".into());
            reveal_ids.push("cmp-main--right-points".into());
        }
        "timeline" | "process" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let body_h = (h * 0.84 - top).max(240.0);
            let raw_items = page_obj
                .get("items")
                .or_else(|| page_obj.get("steps"))
                .or_else(|| page_obj.get("milestones"))
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let norm_items: Vec<Value> = raw_items
                .into_iter()
                .map(|it| {
                    if it.is_object() {
                        it
                    } else {
                        json!({"label": py_str_or_empty(Some(&it)), "detail": ""})
                    }
                })
                .collect();
            if norm_items.len() >= 2 {
                components.push(json!({
                    "componentId": format!("{layout}-main"),
                    "componentType": layout,
                    "bounds": bounds(margin_x, top + h * 0.04, content_w, body_h * 0.86),
                    "items": norm_items,
                }));
            } else if !bullets.is_empty() {
                elements.push(make_text_el(
                    "body-points",
                    (margin_x, top, content_w, body_h),
                    bullet_rich_html(&bullets),
                    "$body",
                    ("left", "top"),
                    &[],
                ));
            }
        }
        "quote" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                "",
                page_idx,
                total_pages,
            );
            let q = compact_ws(
                &py_str_or_empty(page_obj.get("quote").or_else(|| page_obj.get("text"))),
                900,
            );
            let attr = compact_ws(
                &py_str_or_empty(
                    page_obj
                        .get("attribution")
                        .or_else(|| page_obj.get("author"))
                        .or_else(|| page_obj.get("source")),
                ),
                200,
            );
            components.push(json!({
                "componentId": "quote-main",
                "componentType": "quote",
                "bounds": bounds(margin_x + content_w * 0.06, top + h * 0.08, content_w * 0.88, h * 0.56),
                "quote": if q.is_empty() { subtitle.clone() } else { q },
                "attribution": attr,
            }));
            reveal_ids.push("quote-main--quote".into());
        }
        "code_demo" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let body_h = (h * 0.87 - top).max(240.0);
            let code_w = if bullets.is_empty() {
                content_w
            } else {
                content_w * 0.60
            };
            components.push(json!({
                "componentId": "code-main",
                "componentType": "code",
                "bounds": bounds(margin_x, top, code_w, body_h),
                "title": py_str_or_empty(page_obj.get("code_title").or_else(|| page_obj.get("language"))),
                "code": py_str_or_empty(page_obj.get("code")),
            }));
            if !bullets.is_empty() {
                let rx = margin_x + code_w + w * 0.025;
                let rw = content_w - code_w - w * 0.025;
                elements.push(make_text_el(
                    "code-notes",
                    (rx, top, rw, body_h),
                    bullet_rich_html(&bullets),
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(17))],
                ));
                reveal_ids.push("code-notes".into());
            }
        }
        "two_column" => {
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let body_h = (h * 0.87 - top).max(240.0);
            let gap = w * 0.028;
            let col_w = (content_w - gap) / 2.0;

            if let Some(cols) = page_obj.get("columns").and_then(Value::as_array) {
                for (ci, col) in cols.iter().take(2).enumerate() {
                    let cx = margin_x + ci as f64 * (col_w + gap);
                    let heading = compact_ws(
                        &py_str_or_empty(col.get("heading").or_else(|| col.get("title"))),
                        120,
                    );
                    let pts = string_list(
                        col.get("bullets")
                            .or_else(|| col.get("points"))
                            .or_else(|| col.get("text")),
                    );
                    elements.push(make_shape_el(
                        &format!("col-card-{}", ci + 1),
                        (cx, top, col_w, body_h),
                        "roundRect",
                        "$bg",
                        Some("$hairline"),
                        None,
                    ));
                    let has_heading = !heading.is_empty();
                    if has_heading {
                        elements.push(make_text_el(
                            &format!("col-head-{}", ci + 1),
                            (
                                cx + col_w * 0.07,
                                top + body_h * 0.06,
                                col_w * 0.86,
                                h * 0.065,
                            ),
                            heading,
                            "$body",
                            ("left", "middle"),
                            &[
                                ("bold", json!(true)),
                                ("color", json!("$primary")),
                                ("fontSize", json!(22)),
                            ],
                        ));
                    }
                    let body_y = if !has_heading {
                        top + body_h * 0.08
                    } else {
                        top + body_h * 0.22
                    };
                    let bid = format!("col-body-{}", ci + 1);
                    elements.push(make_text_el(
                        &bid,
                        (
                            cx + col_w * 0.07,
                            body_y,
                            col_w * 0.86,
                            (top + body_h - body_y - 16.0).max(120.0),
                        ),
                        bullet_rich_html(&pts),
                        "$body",
                        ("left", "top"),
                        &[("fontSize", json!(17))],
                    ));
                    reveal_ids.push(bid);
                }
            } else {
                elements.push(make_text_el(
                    "left-points",
                    (margin_x, top, col_w, body_h),
                    bullet_rich_html(&bullets),
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(18))],
                ));
                reveal_ids.push("left-points".into());

                let rx = margin_x + col_w + gap;
                if let Some(src) = page_obj
                    .get("image")
                    .and_then(|v| v.as_str().or_else(|| v.get("src").and_then(Value::as_str)))
                    .filter(|s| !s.trim().is_empty())
                {
                    elements.push(json!({
                        "elementId": "right-image",
                        "elementType": "image",
                        "bounds": bounds(rx, top, col_w, body_h),
                        "src": src,
                        "fit": {"mode": "cover"},
                    }));
                } else if let Some(chart_val) = page_obj.get("chart") {
                    if let Some(el) =
                        build_chart_element("right-chart", chart_val, (rx, top, col_w, body_h))
                    {
                        elements.push(el);
                        reveal_ids.push("right-chart".into());
                    }
                } else if !footer_note.is_empty() {
                    elements.push(make_shape_el(
                        "right-callout-bg",
                        (rx, top, col_w, body_h),
                        "roundRect",
                        "$bg",
                        Some("$accent"),
                        None,
                    ));
                    elements.push(make_text_el(
                        "right-callout",
                        (
                            rx + col_w * 0.08,
                            top + body_h * 0.14,
                            col_w * 0.84,
                            body_h * 0.72,
                        ),
                        footer_note.clone(),
                        "$title",
                        ("left", "middle"),
                        &[("fontSize", json!(26))],
                    ));
                }
            }
        }
        "closing" => {
            elements.push(make_shape_el(
                "chrome-bar",
                (margin_x, h * 0.24, w * 0.08, 6.0),
                "roundRect",
                "$accent",
                None,
                None,
            ));
            elements.push(make_text_el(
                "closing-title",
                (margin_x, h * 0.28, content_w * 0.85, h * 0.18),
                if title.is_empty() {
                    "Thank You".to_owned()
                } else {
                    title.clone()
                },
                "$title",
                ("left", "middle"),
                &[("fontSize", json!(48))],
            ));
            if !subtitle.is_empty() {
                elements.push(make_text_el(
                    "closing-subtitle",
                    (margin_x, h * 0.48, content_w * 0.80, h * 0.11),
                    subtitle.clone(),
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(20)), ("color", json!("$muted"))],
                ));
            }
            if !bullets.is_empty() {
                elements.push(make_text_el(
                    "closing-actions",
                    (margin_x, h * 0.61, content_w * 0.82, h * 0.26),
                    bullet_rich_html(&bullets),
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(18))],
                ));
                reveal_ids.push("closing-actions".into());
            }
        }
        _ => {
            // Default balanced `content` layout
            let top = add_header_chrome(
                &mut elements,
                w,
                h,
                &kicker,
                &title,
                &subtitle,
                page_idx,
                total_pages,
            );
            let has_footer = !footer_note.is_empty();
            let body_h = if has_footer {
                (h * 0.77 - top).max(200.0)
            } else {
                (h * 0.88 - top).max(240.0)
            };
            let body_text = if !bullets.is_empty() {
                bullet_rich_html(&bullets)
            } else {
                compact_ws(&py_str_or_empty(page_obj.get("text")), 1600)
            };
            if !body_text.is_empty() {
                elements.push(make_text_el(
                    "content-body",
                    (margin_x, top, content_w, body_h),
                    body_text,
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(19)), ("lineHeight", json!(1.48))],
                ));
                reveal_ids.push("content-body".into());
            }
            if has_footer {
                elements.push(make_shape_el(
                    "takeaway-bar",
                    (margin_x, top + body_h + h * 0.025, 5.0, h * 0.08),
                    "rect",
                    "$accent",
                    None,
                    None,
                ));
                elements.push(make_text_el(
                    "content-takeaway",
                    (
                        margin_x + 18.0,
                        top + body_h + h * 0.025,
                        content_w - 18.0,
                        h * 0.08,
                    ),
                    footer_note.clone(),
                    "$body",
                    ("left", "middle"),
                    &[
                        ("bold", json!(true)),
                        ("fontSize", json!(16)),
                        ("color", json!("$primary")),
                    ],
                ));
            }
        }
    }

    let motion = if let Some(explicit) = page_obj.get("motion").filter(|v| v.is_object()) {
        explicit.clone()
    } else if auto_motion {
        let mut m = Map::new();
        if !reveal_ids.is_empty() {
            m.insert("reveal".into(), json!(reveal_ids));
        }
        if let Some(emp) = emphasize_id {
            m.insert("emphasize".into(), json!(emp));
        }
        if page_idx > 0 && layout != "cover" && layout != "closing" {
            m.insert("continues".into(), json!(true));
        }
        Value::Object(m)
    } else {
        Value::Null
    };

    let mut page = Map::new();
    page.insert(
        "path".into(),
        json!(format!("pages/{:02}.page", page_idx + 1)),
    );
    page.insert("pageType".into(), json!(layout));
    page.insert("title".into(), json!(title));
    page.insert(
        "background".into(),
        page_obj
            .get("background")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| json!({"type": "solid", "color": "$bg"})),
    );
    page.insert("elements".into(), Value::Array(elements));
    if !components.is_empty() {
        page.insert("components".into(), Value::Array(components));
    }
    if !motion.is_null() {
        page.insert("motion".into(), motion);
    }
    if !notes.is_empty() {
        page.insert("notes".into(), json!(notes));
    }
    Value::Object(page)
}

trait StrExt {
    fn if_empty_then(self, fallback: &str) -> String;
}

impl StrExt for String {
    fn if_empty_then(self, fallback: &str) -> String {
        if self.trim().is_empty() {
            fallback.to_owned()
        } else {
            self
        }
    }
}

fn ensure_unique_element_ids(elements: &mut [Value], page_num: usize) {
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

fn extract_page_title(page: &Value, idx: usize) -> String {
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

fn strip_simple_tags(raw: &str) -> String {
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

/// Compile any raw PPTD deck OR high-level semantic deck payload into a normalized,
/// theme-bound, component-expanded PPTD `deck` object ready for validation, HTML
/// rendering, `.pptd.json` sidecar storage, and native OOXML `.pptx` export.
pub fn compile_deck_spec(payload: &Value) -> RpcResult<(Value, Option<String>)> {
    let src_deck = payload
        .get("deck")
        .filter(|v| v.is_object())
        .unwrap_or(payload);

    let (w_i64, h_i64) = if let (Some(w), Some(h)) = (
        src_deck
            .get("width")
            .or_else(|| payload.get("width"))
            .and_then(Value::as_i64),
        src_deck
            .get("height")
            .or_else(|| payload.get("height"))
            .and_then(Value::as_i64),
    ) {
        (w.max(320), h.max(240))
    } else if let Some(size_val) = src_deck.get("size").or_else(|| payload.get("size")) {
        if let Some(arr) = size_val.as_array().filter(|a| a.len() >= 2) {
            (
                arr[0].as_i64().unwrap_or(1280).max(320),
                arr[1].as_i64().unwrap_or(720).max(240),
            )
        } else {
            normalise_slide_size(Some(size_val))?
        }
    } else {
        (1280, 720)
    };
    let w = w_i64 as f64;
    let h = h_i64 as f64;

    let preset_hint = src_deck
        .get("theme_preset")
        .or_else(|| payload.get("theme_preset"))
        .or_else(|| payload.get("theme").filter(|v| v.is_string()))
        .or_else(|| payload.get("style").filter(|v| v.is_string()))
        .and_then(Value::as_str);
    let theme_input = src_deck.get("theme").or_else(|| payload.get("theme"));
    let (theme, resolved_preset) = resolve_deck_theme(theme_input, preset_hint);

    let raw_pages = src_deck
        .get("pages")
        .or_else(|| src_deck.get("slides"))
        .or_else(|| payload.get("pages"))
        .or_else(|| payload.get("slides"))
        .and_then(Value::as_array)
        .ok_or_else(|| {
            RpcError::value_error(
                "produce_slides requires deck.pages (or slides) as a non-empty array",
            )
        })?;
    if raw_pages.is_empty() {
        return Err(RpcError::value_error(
            "deck must contain at least one slide",
        ));
    }

    let auto_motion = payload
        .get("auto_motion")
        .or_else(|| src_deck.get("auto_motion"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let root = src_deck
        .get("root")
        .or_else(|| payload.get("root"))
        .or_else(|| payload.get("workspace"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let title = compact_ws(
        &py_str_or_empty(
            src_deck
                .get("title")
                .or_else(|| payload.get("title"))
                .or_else(|| payload.get("topic")),
        ),
        180,
    );

    let total = raw_pages.len();
    let mut compiled_pages = Vec::with_capacity(total);
    for (idx, raw_page) in raw_pages.iter().enumerate() {
        let Some(page_obj) = raw_page.as_object() else {
            return Err(RpcError::value_error(format!(
                "slide {} must be an object",
                idx + 1
            )));
        };
        let has_raw_primitives = page_obj
            .get("elements")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
            || page_obj
                .get("components")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty());

        let mut normalized = if has_raw_primitives {
            let mut cloned = page_obj.clone();
            cloned
                .entry("path")
                .or_insert_with(|| json!(format!("pages/{:02}.page", idx + 1)));
            cloned.entry("pageType").or_insert_with(|| json!("content"));
            cloned
                .entry("background")
                .or_insert_with(|| json!({"type": "solid", "color": "$bg"}));
            Value::Object(cloned)
        } else {
            compile_semantic_page(page_obj, idx, total, w, h, auto_motion)
        };

        // Expand any semantic `components` into native editable primitives once so
        // preview, patching, validation, and OOXML export share one exact element tree.
        let mut expanded = expand_page_components(&normalized)?;
        ensure_unique_element_ids(&mut expanded, idx + 1);
        if let Some(obj) = normalized.as_object_mut() {
            obj.insert("elements".into(), Value::Array(expanded));
            obj.remove("components");
            if !obj.contains_key("title") {
                let derived = extract_page_title(&Value::Object(obj.clone()), idx);
                obj.insert("title".into(), json!(derived));
            }
        }
        // Automatically lift any sub-floor text sizes so PowerPoint renders crisp readable copy.
        let raised = raise_to_legibility_floor_data(w_i64, &theme, &normalized);
        let final_page = raised.get("data").cloned().unwrap_or(normalized);
        compiled_pages.push(final_page);
    }

    let deck = json!({
        "title": if title.is_empty() { extract_page_title(&compiled_pages[0], 0) } else { title },
        "width": w_i64,
        "height": h_i64,
        "root": root,
        "theme": theme,
        "theme_preset": resolved_preset,
        "transition": payload
            .get("transition")
            .or_else(|| src_deck.get("transition"))
            .and_then(Value::as_str)
            .unwrap_or("fade"),
        "pages": compiled_pages,
    });
    Ok((deck, resolved_preset))
}

fn summarize_pages(deck: &Value) -> Vec<Value> {
    deck.get("pages")
        .and_then(Value::as_array)
        .map(|pages| {
            pages
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let notes = py_str_or_empty(p.get("notes"));
                    let el_count = p
                        .get("elements")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    json!({
                        "page": i + 1,
                        "title": extract_page_title(p, i),
                        "layout": py_str_or_empty(p.get("pageType")),
                        "element_count": el_count,
                        "has_notes": !notes.trim().is_empty(),
                        "notes_preview": compact_ws(&notes, 160),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Compile, validate, export editable `.pptx`, write companion `.pptd.json` sidecar,
/// and run `pptx_qa` package + layout checks.
pub fn export_deck_with_sidecar(payload: &Value) -> RpcResult<Value> {
    let out_path = payload
        .get("out_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::value_error("produce_slides requires a non-empty 'out_path'"))?;

    let (deck, resolved_preset) = compile_deck_spec(payload)?;
    let width = deck["width"].as_i64().unwrap_or(1280);
    let height = deck["height"].as_i64().unwrap_or(720);
    let root = deck["root"].as_str().unwrap_or("");
    let title = deck["title"].as_str().unwrap_or("");
    let theme = &deck["theme"];
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("zh");

    let mut page_findings: Vec<Value> = Vec::new();
    if let Some(pages) = deck["pages"].as_array() {
        for (i, page) in pages.iter().enumerate() {
            let findings = validate_page_data(
                title,
                [width, height],
                theme,
                root,
                page.get("path")
                    .and_then(Value::as_str)
                    .unwrap_or("slide.page"),
                page,
                None,
                lang,
            );
            if !findings.is_empty() {
                page_findings.push(json!({
                    "page": i + 1,
                    "findings": findings,
                }));
            }
        }
    }

    let mut export_payload = Map::new();
    export_payload.insert("out_path".into(), json!(out_path));
    export_payload.insert("deck".into(), deck.clone());
    export_payload.insert(
        "transition".into(),
        deck.get("transition")
            .cloned()
            .unwrap_or_else(|| json!("fade")),
    );
    if let Some(cf) = payload.get("chart_font") {
        export_payload.insert("chart_font".into(), cf.clone());
    }
    if let Some(fm) = payload.get("font_family_map") {
        export_payload.insert("font_family_map".into(), fm.clone());
    }
    if let Some(ef) = payload.get("embedded_fonts") {
        export_payload.insert("embedded_fonts".into(), ef.clone());
    }
    if let Some(ra) = payload.get("resolved_assets") {
        export_payload.insert("resolved_assets".into(), ra.clone());
    }

    let export_res = write_pptx_package(&Value::Object(export_payload))?;
    let expected_pages = deck["pages"].as_array().map(Vec::len);
    let qa = inspect_pptx_package(out_path, expected_pages);

    // Persist editable `.pptd.json` sidecar atomically beside the `.pptx`.
    let sidecar_path = sidecar_path_for_pptx(Path::new(out_path));
    let sidecar_doc = json!({
        "contract_version": "tofu.pptd/v1",
        "pptx_path": out_path,
        "deck": deck,
        "pptx_qa": qa,
    });
    let sidecar_bytes = serde_json::to_vec_pretty(&sidecar_doc)
        .map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(&sidecar_path, &sidecar_bytes).map_err(RpcError::runtime_error)?;

    let slide_count = expected_pages.unwrap_or(0);
    let pages_outline = summarize_pages(&deck);
    let mut total_editable_elements = 0usize;
    let mut native_charts = 0usize;
    let mut native_tables = 0usize;
    let mut motion_enabled_pages = 0usize;
    if let Some(pages_arr) = deck["pages"].as_array() {
        for p in pages_arr {
            if p.get("motion")
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty())
            {
                motion_enabled_pages += 1;
            }
            if let Some(els) = p.get("elements").and_then(Value::as_array) {
                total_editable_elements += els.len();
                for el in els {
                    match el.get("elementType").and_then(Value::as_str) {
                        Some("chart") => native_charts += 1,
                        Some("table") => native_tables += 1,
                        _ => {}
                    }
                }
            }
        }
    }
    Ok(json!({
        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
        "editable": true,
        "out_path": out_path,
        "pptx_path": out_path,
        "source_path": sidecar_path.to_string_lossy(),
        "title": title,
        "slide_count": slide_count,
        "page_count": slide_count,
        "size": [width, height],
        "theme_preset": resolved_preset,
        "theme_colors": theme.get("colors").cloned().unwrap_or(Value::Null),
        "total_editable_elements": total_editable_elements,
        "native_charts": native_charts,
        "native_tables": native_tables,
        "motion_enabled_pages": motion_enabled_pages,
        "slides_summary": pages_outline,
        "pages_outline": pages_outline,
        "validation_findings": page_findings,
        "pptx_qa": qa,
        "motion": export_res.get("motion").cloned().unwrap_or(Value::Null),
        "font": export_res.get("font").cloned().unwrap_or(Value::Null),
        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
    }))
}

fn load_sidecar_deck(path: &Path) -> RpcResult<(PathBuf, PathBuf, Value)> {
    let sidecar = sidecar_path_for_pptx(path);
    let pptx = pptx_path_for_deck(path);
    let raw = std::fs::read_to_string(&sidecar).map_err(|e| {
        RpcError::runtime_error(format!(
            "editable deck source not found at '{}': {e}",
            sidecar.display()
        ))
    })?;
    let parsed: Value = serde_json::from_str(&raw)
        .map_err(|e| RpcError::value_error(format!("invalid .pptd.json sidecar: {e}")))?;
    let deck = parsed
        .get("deck")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(parsed);
    Ok((pptx, sidecar, deck))
}

fn reexport_sidecar_deck(
    pptx_path: &Path,
    sidecar_path: &Path,
    deck: &Value,
) -> RpcResult<(Value, Value)> {
    let export_payload = json!({
        "out_path": pptx_path.to_string_lossy(),
        "deck": deck,
        "transition": deck.get("transition").and_then(Value::as_str).unwrap_or("fade"),
    });
    let export_res = write_pptx_package(&export_payload)?;
    let expected = deck.get("pages").and_then(Value::as_array).map(Vec::len);
    let qa = inspect_pptx_package(&pptx_path.to_string_lossy(), expected);
    let sidecar_doc = json!({
        "contract_version": "tofu.pptd/v1",
        "pptx_path": pptx_path.to_string_lossy(),
        "deck": deck,
        "pptx_qa": qa,
    });
    let bytes = serde_json::to_vec_pretty(&sidecar_doc)
        .map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(sidecar_path, &bytes).map_err(RpcError::runtime_error)?;
    Ok((export_res, qa))
}

/// Deterministically patch one slide in `<deck>.pptd.json`, re-export `.pptx`, and run `pptx_qa`.
pub fn patch_deck_on_disk(
    path: &Path,
    page_num: usize,
    ops: &[Value],
    notes_override: Option<&str>,
) -> RpcResult<Value> {
    let (pptx_path, sidecar_path, mut deck) = load_sidecar_deck(path)?;
    let deck_root = deck
        .get("root")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let total = deck
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if page_num == 0 || page_num > total {
        return Err(RpcError::value_error(format!(
            "page {page_num} out of range (1..={total})"
        )));
    }
    let page_idx = page_num - 1;
    let current_page = deck["pages"][page_idx].clone();

    let mut all_changes: Vec<Value> = Vec::new();
    let mut updated_page = current_page;

    if !ops.is_empty() {
        let patch_res = apply_ops(&deck_root, &updated_page, ops);
        let patch_errs = patch_res
            .get("errors")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if !patch_errs.is_empty() {
            return Ok(json!({
                "ok": false,
                "page": page_num,
                "errors": patch_errs,
                "changes": [],
            }));
        }
        updated_page = patch_res
            .get("raw")
            .or_else(|| patch_res.get("data"))
            .cloned()
            .unwrap_or(updated_page);
        if let Some(arr) = patch_res.get("changes").and_then(Value::as_array) {
            all_changes.extend(arr.iter().cloned());
        }
    }

    if let Some(notes) = notes_override {
        let before = py_str_or_empty(updated_page.get("notes"));
        if let Some(obj) = updated_page.as_object_mut() {
            obj.insert("notes".into(), json!(notes));
        }
        all_changes.push(json!({
            "op": "set_notes",
            "target": format!("page-{page_num}"),
            "before": compact_ws(&before, 120),
            "after": compact_ws(notes, 120),
        }));
    }

    if all_changes.is_empty() {
        return Ok(json!({
            "ok": false,
            "page": page_num,
            "errors": ["no patch operations or notes provided"],
            "changes": [],
        }));
    }

    let derived_title = extract_page_title(&updated_page, page_idx);
    if let Some(obj) = updated_page.as_object_mut() {
        obj.insert("title".into(), json!(derived_title));
    }
    deck["pages"][page_idx] = updated_page;

    let (export_res, qa) = reexport_sidecar_deck(&pptx_path, &sidecar_path, &deck)?;
    Ok(json!({
        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
        "out_path": pptx_path.to_string_lossy(),
        "pptx_path": pptx_path.to_string_lossy(),
        "source_path": sidecar_path.to_string_lossy(),
        "page": page_num,
        "slide_count": total,
        "changes": all_changes,
        "pptx_qa": qa,
        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
    }))
}

/// Swap deck-level theme preset, palette colors, or font roles with zero LLM calls,
/// re-exporting `.pptx` atomically and re-running `pptx_qa`.
pub fn restyle_deck_on_disk(
    path: &Path,
    preset: Option<&str>,
    colors: Option<&Map<String, Value>>,
    fonts: Option<&Map<String, Value>>,
) -> RpcResult<Value> {
    let (pptx_path, sidecar_path, deck) = load_sidecar_deck(path)?;
    let mut errors = Vec::new();
    let mut changes = Vec::new();

    let theme_tokens = if let Some(p_name) = preset.map(str::trim).filter(|s| !s.is_empty()) {
        match find_theme_preset(p_name) {
            Some(found) => {
                changes.push(json!({"op": "set_theme_preset", "after": found.id}));
                Some(preset_to_theme_tokens(found))
            }
            None => {
                return Ok(json!({
                    "ok": false,
                    "errors": [format!("unknown theme preset '{p_name}'")],
                    "available_themes": list_theme_presets().iter().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect::<Vec<_>>(),
                }));
            }
        }
    } else {
        None
    };

    if let Some(cmap) = colors {
        if !cmap.is_empty() {
            errors.extend(validate_palette_colors(
                Some(&Value::Object(cmap.clone())),
                true,
            ));
            changes.push(json!({"op": "set_colors", "after": cmap}));
        }
    }
    if let Some(fmap) = fonts {
        if !fmap.is_empty() {
            errors.extend(validate_font_roles(
                Some(&Value::Object(fmap.clone())),
                true,
            ));
            changes.push(json!({"op": "set_fonts", "after": fmap}));
        }
    }
    if !errors.is_empty() {
        return Ok(json!({
            "ok": false,
            "errors": errors,
            "available_themes": list_theme_presets().iter().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect::<Vec<_>>(),
        }));
    }
    if changes.is_empty() {
        return Ok(json!({
            "ok": false,
            "errors": ["provide theme_preset, colors, or fonts to restyle"],
            "available_themes": list_theme_presets().iter().filter_map(|t| t["id"].as_str().map(str::to_owned)).collect::<Vec<_>>(),
        }));
    }

    let mut mutated = apply_manifest_theme_mutation(&deck, theme_tokens.as_ref(), colors, fonts);
    if let Some(p_name) = preset.and_then(find_theme_preset).map(|p| p.id) {
        if let Some(obj) = mutated.as_object_mut() {
            obj.insert("theme_preset".into(), json!(p_name));
        }
    }
    // Keep table firstRowStyle ink synced with new `$bg`
    if let Some(bg_hex) = mutated["theme"]["colors"]["bg"].as_str().map(str::to_owned) {
        if let Some(first_row) = mutated
            .get_mut("theme")
            .and_then(|t| t.get_mut("tableStyles"))
            .and_then(|ts| ts.get_mut("default"))
            .and_then(|d| d.get_mut("firstRowStyle"))
            .and_then(Value::as_object_mut)
        {
            first_row.insert("color".into(), json!(bg_hex));
        }
    }

    let (export_res, qa) = reexport_sidecar_deck(&pptx_path, &sidecar_path, &mutated)?;
    let slide_count = mutated
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    Ok(json!({
        "ok": qa.get("ok").and_then(Value::as_bool).unwrap_or(true),
        "out_path": pptx_path.to_string_lossy(),
        "pptx_path": pptx_path.to_string_lossy(),
        "source_path": sidecar_path.to_string_lossy(),
        "slide_count": slide_count,
        "theme_preset": mutated.get("theme_preset").cloned().unwrap_or(Value::Null),
        "theme_colors": mutated["theme"]["colors"].clone(),
        "changes": changes,
        "pptx_qa": qa,
        "bytes": export_res.get("bytes").cloned().unwrap_or(Value::Null),
    }))
}

/// JSON-payload wrapper for [`patch_deck_on_disk`] used by in-process tools (`patch_slides`)
/// and HTTP routes (`/api/v4/motion/cinema/slides/patch`).
pub fn patch_deck_from_payload(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload
        .get("path")
        .or_else(|| payload.get("pptx_path"))
        .or_else(|| payload.get("source_path"))
        .or_else(|| payload.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::value_error("patch_slides requires 'path'"))?;
    let default_page = payload
        .get("page")
        .and_then(Value::as_u64)
        .map(|n| n as usize)
        .filter(|&n| n >= 1)
        .unwrap_or(1);

    let mut page_ops: Vec<Value> = Vec::new();
    let mut notes_override = payload
        .get("notes")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut effective_page = default_page;

    if let Some(ops) = payload.get("ops").and_then(Value::as_array) {
        for op in ops {
            if let Some(p) = op
                .get("page")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .filter(|&n| n >= 1)
            {
                effective_page = p;
            }
            if op.get("op").and_then(Value::as_str) == Some("set_notes") {
                if let Some(n) = op
                    .get("notes")
                    .or_else(|| op.get("text"))
                    .and_then(Value::as_str)
                {
                    notes_override = Some(n.to_owned());
                }
            } else {
                page_ops.push(op.clone());
            }
        }
    }

    patch_deck_on_disk(
        Path::new(raw_path),
        effective_page,
        &page_ops,
        notes_override.as_deref(),
    )
}

/// JSON-payload wrapper for [`restyle_deck_on_disk`] used by in-process tools (`restyle_slides`)
/// and HTTP routes (`/api/v4/motion/cinema/slides/patch`).
pub fn restyle_deck_from_payload(payload: &Value) -> RpcResult<Value> {
    let raw_path = payload
        .get("path")
        .or_else(|| payload.get("pptx_path"))
        .or_else(|| payload.get("source_path"))
        .or_else(|| payload.get("out_path"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::value_error("restyle_slides requires 'path'"))?;
    let preset = payload
        .get("theme_preset")
        .or_else(|| payload.get("preset"))
        .and_then(Value::as_str)
        .or_else(|| payload.get("theme").and_then(Value::as_str));
    let colors = payload
        .get("colors")
        .or_else(|| payload.get("theme").and_then(|t| t.get("colors")))
        .and_then(Value::as_object);
    let fonts = payload
        .get("fonts")
        .or_else(|| payload.get("theme").and_then(|t| t.get("fonts")))
        .and_then(Value::as_object);
    restyle_deck_on_disk(Path::new(raw_path), preset, colors, fonts)
}

/// Inspect a deck manifest for browser Deck Studio preview + element-level editing.
/// Reads `<deck>.pptd.json` when available; otherwise falls back to read-only `.pptx` geometry.
pub fn inspect_deck_manifest(path: &Path) -> RpcResult<Value> {
    let sidecar = sidecar_path_for_pptx(path);
    let pptx = pptx_path_for_deck(path);
    if sidecar.is_file() {
        let (_, _, deck) = load_sidecar_deck(path)?;
        let pages = deck
            .get("pages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let page_entries: Vec<Value> = pages
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let elements: Vec<Value> = p
                    .get("elements")
                    .and_then(Value::as_array)
                    .map(|els| {
                        els.iter()
                            .filter_map(|el| {
                                let eid = el.get("elementId").and_then(Value::as_str)?;
                                let etype = el.get("elementType").and_then(Value::as_str)?;
                                let content = el.get("content");
                                Some(json!({
                                    "elementId": eid,
                                    "elementType": etype,
                                    "bounds": el.get("bounds").cloned().unwrap_or(Value::Null),
                                    "text": content.and_then(|c| c.get("text")).and_then(Value::as_str),
                                    "style": content.map(|c| json!({
                                        "style": c.get("style").cloned().unwrap_or(Value::Null),
                                        "fontSize": c.get("fontSize").cloned().unwrap_or(Value::Null),
                                        "color": c.get("color").cloned().unwrap_or(Value::Null),
                                        "bold": c.get("bold").cloned().unwrap_or(Value::Null),
                                        "align": c.get("align").cloned().unwrap_or(Value::Null),
                                    })),
                                }))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                json!({
                    "page": i + 1,
                    "title": extract_page_title(p, i),
                    "layout": py_str_or_empty(p.get("pageType")),
                    "notes": py_str_or_empty(p.get("notes")),
                    "elements": elements,
                })
            })
            .collect();
        let qa = if pptx.is_file() {
            inspect_pptx_package(&pptx.to_string_lossy(), Some(pages.len()))
        } else {
            Value::Null
        };
        return Ok(json!({
            "ok": true,
            "editable": true,
            "title": deck.get("title").cloned().unwrap_or_else(|| json!("Presentation")),
            "width": deck.get("width").and_then(Value::as_i64).unwrap_or(1280),
            "height": deck.get("height").and_then(Value::as_i64).unwrap_or(720),
            "slide_count": pages.len(),
            "theme_preset": deck.get("theme_preset").cloned().unwrap_or(Value::Null),
            "theme_colors": deck["theme"]["colors"].clone(),
            "available_themes": list_theme_presets(),
            "pages": page_entries,
            "pptx_qa": qa,
        }));
    }

    if pptx.is_file() {
        let pstr = pptx.to_string_lossy().into_owned();
        let meta = pptx_template_metadata(&pstr)?;
        let geom = pptx_geometry(&pstr)?;
        let qa = inspect_pptx_package(&pstr, None);
        return Ok(json!({
            "ok": true,
            "editable": false,
            "title": pptx.file_stem().and_then(|s| s.to_str()).unwrap_or("Presentation"),
            "slide_count": qa.get("slides").cloned().unwrap_or(json!(0)),
            "metadata": meta,
            "geometry": geom,
            "available_themes": list_theme_presets(),
            "pages": [],
            "pptx_qa": qa,
        }));
    }

    Err(RpcError::runtime_error(format!(
        "presentation not found: {}",
        path.display()
    )))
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
    if !deck_root.is_empty() {
        if let Ok(canon_root) = std::fs::canonicalize(root) {
            if !canon_target.starts_with(&canon_root) {
                return None;
            }
        }
    }
    let ext = canon_target.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        _ => return None,
    };
    let bytes = std::fs::read(&canon_target).ok()?;
    if bytes.is_empty() || bytes.len() > 16 * 1024 * 1024 {
        return None;
    }
    Some(format!("data:{mime};base64,{}", encode_base64_std(&bytes)))
}

fn inline_local_page_images(page: &Value, deck_root: &str) -> Value {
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

/// Render slide `page_num` (1-based) from `<deck>.pptd.json` to self-contained HTML+SVG.
pub fn render_deck_page_html_from_disk(path: &Path, page_num: usize) -> RpcResult<Option<String>> {
    let (_, _, deck) = load_sidecar_deck(path)?;
    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .ok_or_else(|| RpcError::value_error("deck missing pages"))?;
    if page_num == 0 || page_num > pages.len() {
        return Ok(None);
    }
    let width = deck.get("width").and_then(Value::as_i64).unwrap_or(1280);
    let height = deck.get("height").and_then(Value::as_i64).unwrap_or(720);
    let root = deck
        .get("root")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            path.parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
    let theme = &deck["theme"];
    let page = inline_local_page_images(&pages[page_num - 1], &root);
    let font_map = HashMap::new();
    let rendered = render_page_html(width, height, &root, theme, &page, &font_map, "MiSans", "");
    Ok(rendered
        .get("html")
        .and_then(Value::as_str)
        .map(str::to_owned))
}

/// Extract ordered narration segments from a `.pptd.json` deck's speaker notes
/// (falling back to slide title + top text when notes are absent) for seamless
/// Slide-to-Narrated-Video conversion.
pub fn extract_deck_narration_segments(deck: &Value) -> Vec<Value> {
    let Some(pages) = deck.get("pages").and_then(Value::as_array) else {
        return Vec::new();
    };
    pages
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let notes = compact_ws(&py_str_or_empty(p.get("notes")), 1200);
            let text = if !notes.is_empty() {
                notes
            } else {
                extract_page_title(p, i)
            };
            if text.is_empty() {
                return None;
            }
            Some(json!({
                "id": format!("slide-{:02}", i + 1),
                "page": i + 1,
                "title": extract_page_title(p, i),
                "text": text,
                "pause_after_s": 0.45,
            }))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(tag: &str) -> PathBuf {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tofu-deck-composer-{tag}-{}-{stamp}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn semantic_multi_layout_deck_exports_editable_pptx_sidecar_and_passes_qa() {
        let dir = temp_dir("multi");
        let out_pptx = dir.join("launch.pptx");
        let payload = json!({
            "out_path": out_pptx.to_string_lossy(),
            "title": "ToFu Q4 Product Launch",
            "theme_preset": "midnight_tech",
            "slides": [
                {
                    "layout": "cover",
                    "kicker": "Q4 2026",
                    "title": "ToFu Studio 2.0",
                    "subtitle": "Editable PPTX & Synchronized Audio-Video Production",
                    "meta": "Product Engineering · Dec 2026",
                    "notes": "Welcome everyone to the Q4 launch of ToFu Studio 2.0."
                },
                {
                    "layout": "kpi_grid",
                    "title": "Measured Production Gains",
                    "metrics": [
                        {"value": "3.4×", "label": "Faster Deck Export", "support": "Pure-Rust OOXML packaging"},
                        {"value": "100%", "label": "Editable Primitives", "support": "Native text, tables, charts"},
                        {"value": "-14 LUFS", "label": "Broadcast Mix", "support": "Auto voiceover ducking"}
                    ],
                    "notes": "Every metric is backed by deterministic Rust verification."
                },
                {
                    "layout": "chart_insight",
                    "title": "Latency Dropped Across Every Stage",
                    "chart": {
                        "chartType": "column",
                        "categories": ["Plan", "Render", "QA", "Export"],
                        "series": [{"name": "ms", "values": [12, 48, 21, 95]}]
                    },
                    "bullets": [
                        "Zero Chromium dependency: instant pure-Rust HTML/SVG previews",
                        "Atomic writes: previous deliverable stays intact on failure"
                    ],
                    "notes": "Here we compare latency across the four export stages."
                },
                {
                    "layout": "table_summary",
                    "title": "Lead vs Worker Responsibility Split",
                    "table": {
                        "headers": ["Stage", "Lead (Coordinator)", "Worker (L2)"],
                        "rows": [
                            ["Planning & Budget", "Owns quote + approval", "Inherits approved cap"],
                            ["Authoring & Render", "Delegates cleanly", "Owns PPTX & A/V build"],
                            ["Acceptance QA", "Runs slides_qa & inspect", "Self-checks before handoff"]
                        ]
                    },
                    "notes": "Clear separation avoids deadlocks and keeps context lean."
                },
                {
                    "layout": "process",
                    "title": "Four-Step Verified Workflow",
                    "items": [
                        {"label": "Plan", "detail": "Structure outline & theme"},
                        {"label": "Produce", "detail": "Generate editable PPTX"},
                        {"label": "QA", "detail": "Verify layout & XML"},
                        {"label": "Edit", "detail": "Live browser patch/restyle"}
                    ],
                    "notes": "Every step writes a verifiable receipt."
                },
                {
                    "layout": "closing",
                    "title": "Ready for Production",
                    "subtitle": "Open in PowerPoint, WPS, Keynote, or edit live in ToFu",
                    "bullets": ["Try restyling with 8 built-in contrast-safe themes"]
                }
            ]
        });

        let receipt = export_deck_with_sidecar(&payload).expect("export semantic deck");
        assert_eq!(receipt["ok"], true, "receipt: {receipt}");
        assert_eq!(receipt["slide_count"], 6);
        assert_eq!(receipt["theme_preset"], "midnight_tech");
        assert_eq!(receipt["pptx_qa"]["ok"], true);
        assert_eq!(receipt["pptx_qa"]["slides"], 6);
        assert!(receipt["pptx_qa"]["editableTextBoxes"].as_u64().unwrap() >= 12);
        assert_eq!(receipt["pptx_qa"]["nativeCharts"], 1);
        assert_eq!(receipt["pptx_qa"]["nativeTables"], 1);

        let sidecar = sidecar_path_for_pptx(&out_pptx);
        assert!(sidecar.is_file(), "sidecar .pptd.json must exist");

        // Manifest & pure-Rust HTML preview work directly from sidecar
        let manifest = inspect_deck_manifest(&out_pptx).expect("manifest");
        assert_eq!(manifest["editable"], true);
        assert_eq!(manifest["slide_count"], 6);
        let html = render_deck_page_html_from_disk(&out_pptx, 2)
            .expect("render html")
            .expect("page 2 html");
        assert!(html.contains("data-element-id=\"kpi-1--value\""));
        assert!(
            html.contains("#0B1220"),
            "dark theme background must be applied"
        );

        // Deterministic live patch updates text + notes and re-exports valid PPTX
        let patched = patch_deck_on_disk(
            &out_pptx,
            1,
            &[json!({"op": "set_text", "target": "cover-title", "text": "ToFu Studio 2.1"})],
            Some("Updated welcome narration."),
        )
        .expect("patch deck");
        assert_eq!(patched["ok"], true, "patched: {patched}");
        assert_eq!(patched["pptx_qa"]["ok"], true);

        // Zero-LLM theme swap restyles all pages cleanly
        let restyled =
            restyle_deck_on_disk(&out_pptx, Some("warm_studio"), None, None).expect("restyle deck");
        assert_eq!(restyled["ok"], true, "restyled: {restyled}");
        assert_eq!(restyled["theme_preset"], "warm_studio");
        let html_after = render_deck_page_html_from_disk(&out_pptx, 2)
            .expect("render html after")
            .expect("page 2 html");
        assert!(
            html_after.contains("#F7F3EC"),
            "warm_studio background must take effect"
        );

        // Narration script extraction feeds slide-to-video smoothly
        let (_, _, loaded_deck) = load_sidecar_deck(&out_pptx).unwrap();
        let segs = extract_deck_narration_segments(&loaded_deck);
        assert_eq!(segs.len(), 6);
        assert_eq!(segs[0]["text"], "Updated welcome narration.");

        std::fs::remove_dir_all(&dir).expect("cleanup temp dir");
    }
}
