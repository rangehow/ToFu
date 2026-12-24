//! High-level editable slide-deck composer, `.pptd.json` sidecar persistence,
//! durable undo/redo history, live deterministic page/element patching & restyling,
//! browser preview manifest builder, contact-sheet visual QA renderer, and
//! speaker-notes-to-narration extractor.
//!
//! Modular layout:
//! - [`primitives`]: element builders, ID deduplication, image data-URI inlining, page renumbering
//! - [`layouts`]: 14 semantic layout compilers (including freeform `html_diagram` & lossless `figure_embed`) + layout inference + header chrome
//! - [`visual_qa`]: single-pass Chromium CDP layout QA, deterministic auto-repair, HTML vector diagram compiler & paper-to-slide bridge
//! - [`io_and_edit`]: sidecar I/O, undo/redo history, page ops, element patching, restyling, manifest & contact sheet

#![forbid(unsafe_code)]

mod io_and_edit;
mod layouts;
mod primitives;
#[cfg(test)]
mod tests;
pub mod visual_qa;

use std::collections::HashMap;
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
use super::creative_plan::normalise_deck_plan;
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
pub use self::visual_qa::{
    compile_figure_embed_elements, compile_html_diagram_elements, run_deck_cdp_layout_qa_and_repair,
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
    "html_diagram",
    "figure_embed",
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
    let scenario_hint = payload
        .get("scenario")
        .or_else(|| payload.get("audience"))
        .and_then(Value::as_str);
    let exemplar_pack = tofu_visual::exemplars::resolve_slide_exemplar_pack(
        payload.get("exemplar_pack").and_then(Value::as_str),
        scenario_hint,
    );
    let exemplar_guide = tofu_visual::exemplars::format_slide_exemplar_guide(&exemplar_pack);
    let visual_jury_bars = tofu_visual::exemplars::slide_visual_jury_bars();

    let default_theme = exemplar_pack
        .recommended_theme_presets
        .first()
        .and_then(|id| find_theme_preset(id))
        .map(|p| p.id)
        .unwrap_or("editorial_ink");
    let requested_theme = payload
        .get("theme_preset")
        .or_else(|| payload.get("theme"))
        .or_else(|| payload.get("style"))
        .and_then(Value::as_str)
        .and_then(find_theme_preset)
        .map(|p| p.id)
        .unwrap_or(default_theme);

    let arc = recommend_slide_arc(pages);
    let draft_outline = json!({
        "title": topic,
        "scenario": scenario_hint.unwrap_or(""),
        "pages": arc.iter().map(|slot| json!({
            "pageType": slot["layout"],
            "purpose": slot["role"],
            "key_message": slot["role"],
        })).collect::<Vec<_>>(),
    });
    let creative_plan = normalise_deck_plan(&draft_outline);

    Ok(json!({
        "ok": true,
        "topic": topic,
        "page_count": pages,
        "size": [width, height],
        "recommended_theme": requested_theme,
        "material_cards": cards,
        "recommended_arc": arc,
        "creative_plan": creative_plan,
        "exemplar_pack": exemplar_pack,
        "exemplar_guide": exemplar_guide,
        "visual_jury_bars": visual_jury_bars,
        "theme_presets": list_theme_presets(),
        "supported_layouts": SEMANTIC_LAYOUTS,
        "supported_components": ["metric", "quote", "comparison", "timeline", "process", "code"],
        "supported_charts": ["column", "bar", "line", "pie", "area", "doughnut", "radar"],
        "supported_macros": ["{{MATH:<latex>|<pt>|<hex>}}", "{{ICON:<name>:<tone|#hex>:<px>}}"],
        "icon_catalog_count": tofu_visual::icons::total_icon_count(),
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
    let (deck, preset, _) = compile_deck_spec_with_assets(payload, None)?;
    Ok((deck, preset))
}

fn resolve_figure_source_path(raw: &str, deck_root: &str, out_path: Option<&Path>) -> PathBuf {
    let p = Path::new(raw.trim());
    if p.is_absolute() {
        return p.to_path_buf();
    }
    if !deck_root.is_empty() {
        let joined = Path::new(deck_root).join(p);
        if joined.exists() {
            return joined;
        }
    }
    if let Some(parent) = out_path.and_then(Path::parent) {
        let joined = parent.join(p);
        if joined.exists() {
            return joined;
        }
    }
    if !deck_root.is_empty() {
        Path::new(deck_root).join(p)
    } else {
        p.to_path_buf()
    }
}

/// Like [`compile_deck_spec`], additionally returning resolved media assets
/// generated by `html_diagram` and `figure_embed` slides.
pub fn compile_deck_spec_with_assets(
    payload: &Value,
    out_path: Option<&Path>,
) -> RpcResult<(Value, Option<String>, HashMap<String, String>)> {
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

    let (asset_dir, media_name) = if let Some(out) = out_path {
        let stem = out
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("deck");
        let name = format!("{stem}.pptd.media");
        let dir = out
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .join(&name);
        (dir, name)
    } else {
        let name = "deck.pptd.media".to_string();
        let base = if root.is_empty() {
            std::env::temp_dir()
        } else {
            PathBuf::from(root)
        };
        (base.join(&name), name)
    };
    let mut generated_assets: HashMap<String, String> = HashMap::new();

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

        // Resolve transient `__visual_slot__` markers for `html_diagram` & `figure_embed`.
        let mut visual_slot: Option<(String, [f64; 4])> = None;
        if let Some(els) = normalized.get_mut("elements").and_then(Value::as_array_mut) {
            els.retain(|item| {
                if let Some(slot) = item.get("__visual_slot__") {
                    let kind = slot["kind"].as_str().unwrap_or("").to_string();
                    if let Some(b) = slot["bounds"].as_array().filter(|a| a.len() == 4) {
                        let rect = [
                            b[0].as_f64().unwrap_or(w * 0.055),
                            b[1].as_f64().unwrap_or(h * 0.20),
                            b[2].as_f64().unwrap_or(w * 0.89),
                            b[3].as_f64().unwrap_or(h * 0.68),
                        ];
                        visual_slot = Some((kind, rect));
                    }
                    false
                } else {
                    true
                }
            });
        }
        let mut region_reveals: Vec<String> = Vec::new();
        if let Some((slot_kind, slot_bounds)) = visual_slot {
            let prefix = format!("s{:02}-vis", idx + 1);
            let extracted = if slot_kind == "figure_embed" {
                let raw_fig = page_obj
                    .get("figure_path")
                    .or_else(|| page_obj.get("figure_pptd"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if raw_fig.trim().is_empty() {
                    return Err(RpcError::value_error(format!(
                        "slide {} uses layout 'figure_embed' without 'figure_path'",
                        idx + 1
                    )));
                }
                let fig_path = resolve_figure_source_path(raw_fig, root, out_path);
                let remap_tokens = page_obj
                    .get("remap_theme_tokens")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let (els, reveals) = visual_qa::compile_figure_embed_elements(
                    &fig_path,
                    &theme,
                    slot_bounds,
                    &prefix,
                    remap_tokens,
                    &asset_dir,
                    &media_name,
                    &mut generated_assets,
                )?;
                region_reveals = reveals;
                els
            } else {
                let raw_html = page_obj
                    .get("html")
                    .or_else(|| page_obj.get("diagram_html"))
                    .or_else(|| page_obj.get("svg"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if raw_html.trim().is_empty() {
                    return Err(RpcError::value_error(format!(
                        "slide {} uses layout 'html_diagram' without 'html'/'diagram_html'/'svg'",
                        idx + 1
                    )));
                }
                let (els, reveals, _audit) = visual_qa::compile_html_diagram_elements(
                    raw_html,
                    &theme,
                    slot_bounds,
                    &prefix,
                    &asset_dir,
                    &media_name,
                    &mut generated_assets,
                )?;
                region_reveals = reveals;
                els
            };
            if let Some(els) = normalized.get_mut("elements").and_then(Value::as_array_mut) {
                els.extend(extracted);
            }
        }

        let mut expanded = expand_page_components(&normalized)?;
        ensure_unique_element_ids(&mut expanded, idx + 1);
        if let Some(obj) = normalized.as_object_mut() {
            obj.insert("elements".into(), Value::Array(expanded));
            obj.remove("components");
            if auto_motion && !region_reveals.is_empty() {
                let motion_entry = obj.entry("motion").or_insert_with(|| json!({}));
                if let Some(m_obj) = motion_entry.as_object_mut() {
                    let mut existing: Vec<String> = m_obj
                        .get("reveal")
                        .and_then(Value::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    for rid in region_reveals {
                        if !existing.contains(&rid) {
                            existing.push(rid);
                        }
                    }
                    m_obj.insert("reveal".into(), json!(existing));
                }
            }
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
    Ok((deck, resolved_preset, generated_assets))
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

/// Compile, validate, run single-pass CDP layout QA + deterministic auto-repair,
/// export editable `.pptx`, write companion `.pptd.json` sidecar, seed initial undo
/// history, and run `pptx_qa` package + layout checks.
pub fn export_deck_with_sidecar(payload: &Value) -> RpcResult<Value> {
    let out_path = payload
        .get("out_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| RpcError::value_error("produce_slides requires a non-empty 'out_path'"))?;

    let (mut deck, resolved_preset, generated_assets) =
        compile_deck_spec_with_assets(payload, Some(Path::new(out_path)))?;
    let width = deck["width"].as_i64().unwrap_or(1280);
    let height = deck["height"].as_i64().unwrap_or(720);
    let root = deck["root"].as_str().unwrap_or("").to_string();
    let title = deck["title"].as_str().unwrap_or("").to_string();
    let lang = payload.get("lang").and_then(Value::as_str).unwrap_or("zh");

    let skip_layout_qa = payload
        .get("skip_layout_qa")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let auto_repair = payload
        .get("auto_repair")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let source_evidence = payload
        .get("source_evidence")
        .or_else(|| payload.get("material"))
        .and_then(Value::as_str);

    let qa_root = if !root.is_empty() {
        root.clone()
    } else {
        Path::new(out_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    };
    let layout_qa = if skip_layout_qa {
        json!({
            "active": false,
            "ok": true,
            "skipped_reason": "skip_layout_qa",
            "pages_measured": 0,
            "total_findings": 0,
            "auto_repaired_pages": [],
            "pages": [],
        })
    } else {
        visual_qa::run_deck_cdp_layout_qa_and_repair(
            &mut deck,
            &qa_root,
            auto_repair,
            source_evidence,
        )
    };

    let theme = &deck["theme"];
    let mut page_findings: Vec<Value> = Vec::new();
    if let Some(pages) = deck["pages"].as_array() {
        for (i, page) in pages.iter().enumerate() {
            let findings = validate_page_data(
                &title,
                [width, height],
                theme,
                &root,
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

    let mut merged_assets = Map::new();
    for (k, v) in &generated_assets {
        merged_assets.insert(k.clone(), json!(v));
    }
    if let Some(user_assets) = payload.get("resolved_assets").and_then(Value::as_object) {
        for (k, v) in user_assets {
            merged_assets.insert(k.clone(), v.clone());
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
    for key in ["chart_font", "font_family_map", "embedded_fonts"] {
        if let Some(val) = payload.get(key) {
            export_payload.insert(key.into(), val.clone());
        }
    }
    if !merged_assets.is_empty() {
        export_payload.insert(
            "resolved_assets".into(),
            Value::Object(merged_assets.clone()),
        );
    }

    let export_res = write_pptx_package(&Value::Object(export_payload))?;
    let expected_pages = deck["pages"].as_array().map(Vec::len);
    let qa = inspect_pptx_package(out_path, expected_pages);

    let sidecar_path = sidecar_path_for_pptx(Path::new(out_path));
    let mut sidecar_map = Map::new();
    sidecar_map.insert("contract_version".into(), json!("tofu.pptd/v1"));
    sidecar_map.insert("pptx_path".into(), json!(out_path));
    sidecar_map.insert("deck".into(), deck.clone());
    sidecar_map.insert("pptx_qa".into(), qa.clone());
    sidecar_map.insert("layout_qa".into(), layout_qa.clone());
    sidecar_map.insert("validation_findings".into(), json!(page_findings));
    if !merged_assets.is_empty() {
        sidecar_map.insert("resolved_assets".into(), Value::Object(merged_assets));
    }
    let sidecar_bytes = serde_json::to_vec_pretty(&Value::Object(sidecar_map))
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
        "layout_qa": layout_qa,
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
