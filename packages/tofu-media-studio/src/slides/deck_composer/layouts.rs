//! Semantic layout inference and 12 native editable slide layout compilers
//! (`cover`, `section`, `agenda`, `kpi_grid`, `two_column`, `chart_insight`,
//! `table_summary`, `comparison`, `timeline`, `process`, `quote`, `code_demo`,
//! `content`, `closing`).

#![forbid(unsafe_code)]

use serde_json::{json, Map, Value};

use super::primitives::{
    bounds, build_chart_element, build_table_element, bullet_rich_html, make_shape_el,
    make_text_el, string_list,
};
use super::SEMANTIC_LAYOUTS;
use crate::common::{compact_ws, py_round, py_str_or_empty};

pub(super) fn infer_semantic_layout(
    page: &Map<String, Value>,
    page_idx: usize,
    total_pages: usize,
) -> String {
    if let Some(explicit) = page
        .get("layout")
        .or_else(|| page.get("pageType"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase().replace('-', "_"))
        .filter(|s| SEMANTIC_LAYOUTS.contains(&s.as_str()))
    {
        return explicit;
    }
    if page
        .get("figure_path")
        .or_else(|| page.get("figure_pptd"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return "figure_embed".to_owned();
    }
    if page
        .get("html")
        .or_else(|| page.get("diagram_html"))
        .or_else(|| page.get("svg"))
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
    {
        return "html_diagram".to_owned();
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

pub(super) fn add_header_chrome(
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

/// Compile a high-level semantic slide definition into native editable PPTD elements/components.
pub(super) fn compile_semantic_page(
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
                    (cx + card_w * 0.08, top + 22.0, 56.0, 5.0),
                    "roundRect",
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
        "html_diagram" | "figure_embed" => {
            let full_bleed = page_obj
                .get("full_bleed")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let top = if full_bleed {
                h * 0.04
            } else {
                add_header_chrome(
                    &mut elements,
                    w,
                    h,
                    &kicker,
                    &title,
                    &subtitle,
                    page_idx,
                    total_pages,
                )
            };
            let has_footer = !footer_note.is_empty();
            let has_side_bullets = !bullets.is_empty() && !full_bleed;
            let bottom_y = if has_footer { h * 0.80 } else { h * 0.90 };
            let body_h = (bottom_y - top).max(200.0);
            let gap = w * 0.025;
            let diag_w = if has_side_bullets {
                content_w * 0.64
            } else if full_bleed {
                w - w * 0.04
            } else {
                content_w
            };
            let diag_x = if full_bleed { w * 0.02 } else { margin_x };

            if has_side_bullets {
                let rx = diag_x + diag_w + gap;
                let rw = content_w - diag_w - gap;
                elements.push(make_shape_el(
                    "diagram-insight-panel",
                    (rx, top, rw, body_h),
                    "roundRect",
                    "$bg",
                    Some("$hairline"),
                    None,
                ));
                elements.push(make_text_el(
                    "diagram-insight-heading",
                    (rx + rw * 0.07, top + body_h * 0.05, rw * 0.86, h * 0.055),
                    compact_ws(&py_str_or_empty(page_obj.get("insight_title")), 80)
                        .if_empty_then("Key Takeaways"),
                    "$body",
                    ("left", "middle"),
                    &[
                        ("bold", json!(true)),
                        ("color", json!("$primary")),
                        ("fontSize", json!(19)),
                    ],
                ));
                elements.push(make_text_el(
                    "diagram-insight-body",
                    (
                        rx + rw * 0.07,
                        top + body_h * 0.19,
                        rw * 0.86,
                        body_h * 0.76,
                    ),
                    bullet_rich_html(&bullets),
                    "$body",
                    ("left", "top"),
                    &[("fontSize", json!(16))],
                ));
                reveal_ids.push("diagram-insight-body".into());
            }
            if has_footer {
                elements.push(make_shape_el(
                    "diagram-takeaway-bar",
                    (margin_x, bottom_y + h * 0.018, 5.0, h * 0.075),
                    "rect",
                    "$accent",
                    None,
                    None,
                ));
                elements.push(make_text_el(
                    "diagram-takeaway",
                    (
                        margin_x + 18.0,
                        bottom_y + h * 0.018,
                        content_w - 18.0,
                        h * 0.075,
                    ),
                    footer_note.clone(),
                    "$body",
                    ("left", "middle"),
                    &[
                        ("bold", json!(true)),
                        ("fontSize", json!(15)),
                        ("color", json!("$primary")),
                    ],
                ));
            }
            // Transient placeholder consumed by `compile_deck_spec_with_assets` to
            // extract native editable vector primitives from HTML/SVG or a paper figure.
            elements.push(json!({
                "__visual_slot__": {
                    "kind": layout,
                    "bounds": [diag_x, top, diag_w, body_h],
                }
            }));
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
