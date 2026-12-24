//! High-level editable slide-deck composer, `.pptd.json` sidecar persistence,
//! durable undo/redo history, live deterministic page/element patching & restyling,
//! browser preview manifest builder, contact-sheet visual QA renderer, and
//! speaker-notes-to-narration extractor.
//!
//! Modular layout:
//! - [`primitives`]: element builders, ID deduplication, image data-URI inlining, page renumbering
//! - [`layouts`]: 12 semantic layout compilers + layout inference + header chrome
//! - [`io_and_edit`]: sidecar I/O, undo/redo history, page ops, element patching, restyling, manifest & contact sheet

#![forbid(unsafe_code)]

mod io_and_edit;
mod layouts;
mod primitives;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use self::io_and_edit::seed_initial_history_if_missing;
use self::layouts::compile_semantic_page;
pub(super) use self::primitives::ensure_unique_element_ids;
use self::primitives::extract_page_title;
use super::author::{raise_to_legibility_floor_data, validate_page_data};
use super::components::expand_page_components;
use super::contracts::{
    normalise_slide_material, normalise_slide_page_count, normalise_slide_size,
    normalise_slide_topic,
};
use super::export_pptx::write_pptx_package;
use super::material::material_cards;
use super::ooxml::atomic_write_bytes;
use super::pptx_qa::inspect_pptx_package;
use super::theme_ops::{find_theme_preset, list_theme_presets, resolve_deck_theme};
use crate::common::{compact_ws, py_str_or_empty, RpcError, RpcResult};

pub use self::io_and_edit::{
    history_dir_for_sidecar, inspect_deck_manifest, load_sidecar_deck, navigate_deck_history,
    patch_deck_from_payload, patch_deck_on_disk, render_deck_contact_sheet_with,
    render_deck_page_html_from_disk, restyle_deck_from_payload, restyle_deck_on_disk,
};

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
                        "notes_preview": compact_ws(&notes, 100),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Compile, validate, export editable `.pptx`, write companion `.pptd.json` sidecar,
/// seed initial undo history, and run `pptx_qa` package + layout checks.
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
    for key in [
        "chart_font",
        "font_family_map",
        "embedded_fonts",
        "resolved_assets",
    ] {
        if let Some(val) = payload.get(key) {
            export_payload.insert(key.into(), val.clone());
        }
    }

    let export_res = write_pptx_package(&Value::Object(export_payload))?;
    let expected_pages = deck["pages"].as_array().map(Vec::len);
    let qa = inspect_pptx_package(out_path, expected_pages);

    let sidecar_path = sidecar_path_for_pptx(Path::new(out_path));
    let sidecar_doc = json!({
        "contract_version": "tofu.pptd/v1",
        "pptx_path": out_path,
        "deck": deck,
        "pptx_qa": qa,
        "validation_findings": page_findings,
    });
    let sidecar_bytes = serde_json::to_vec_pretty(&sidecar_doc)
        .map_err(|e| RpcError::runtime_error(e.to_string()))?;
    atomic_write_bytes(&sidecar_path, &sidecar_bytes).map_err(RpcError::runtime_error)?;
    let _ = seed_initial_history_if_missing(&sidecar_path, &deck);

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
        "budget_mode": "zero_cost_local",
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

/// Extract ordered narration segments from a `.pptd.json` deck's speaker notes
/// (supporting optional `[Speaker]: text` role prefixes for multi-voice narration,
/// falling back to slide title when notes are absent).
pub fn extract_deck_narration_segments(deck: &Value) -> Vec<Value> {
    let Some(pages) = deck.get("pages").and_then(Value::as_array) else {
        return Vec::new();
    };
    pages
        .iter()
        .enumerate()
        .filter_map(|(i, p)| {
            let notes = compact_ws(&py_str_or_empty(p.get("notes")), 1200);
            let raw_text = if !notes.is_empty() {
                notes
            } else {
                extract_page_title(p, i)
            };
            if raw_text.is_empty() {
                return None;
            }
            let (speaker, text) = parse_speaker_prefix(&raw_text);
            let explicit_voice = p
                .get("voice")
                .or_else(|| p.get("speaker"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            Some(json!({
                "id": format!("slide-{:02}", i + 1),
                "page": i + 1,
                "title": extract_page_title(p, i),
                "speaker": explicit_voice.or(speaker),
                "text": text,
                "pause_after_s": 0.45,
            }))
        })
        .collect()
}

fn parse_speaker_prefix(raw: &str) -> (Option<String>, String) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((tag, body)) = rest.split_once("]:").or_else(|| rest.split_once("]：")) {
            let role = tag.trim();
            let spoken = body.trim();
            if !role.is_empty() && role.chars().count() <= 24 && !spoken.is_empty() {
                return (Some(role.to_owned()), spoken.to_owned());
            }
        }
    }
    (None, trimmed.to_owned())
}
