//! Unified Single-Pass Chromium CDP Layout QA, Deterministic Auto-Repair
//! (`line_break_repairs` + `relayout_repairs`), Freeform `html_diagram` Vector
//! Slide Compiler, and Lossless `figure_embed` Paper-to-Slide Bridge.
//!
//! Connects `slides::layout_qa` (previously unwired after Python cutover) and
//! `tofu_visual` (`dom_qa`, `scene`, `grounding`, `math`, `icons`, `session`)
//! directly into `produce_slides` and `slides_qa`.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

use super::primitives::inline_local_page_images;
use crate::common::{py_str_or_empty, RpcError, RpcResult};
use crate::slides::author::visible_text_values;
use crate::slides::figure_pptx::{embed_pptd_figure_into_slide, scene_to_pptd_elements};
use crate::slides::html_sanitize::sanitize_hex_color_strict;
use crate::slides::layout_qa::{
    analyze_page_measurement, apply_relayout, heading_ids, line_break_repairs, relayout_repairs,
    MEASURE_JS,
};
use crate::slides::patch::apply_ops;
use crate::slides::render_html::render_page_html;
use tofu_visual::dom_qa::{DomQaPolicy, UnifiedDomAudit};
use tofu_visual::grounding::audit_numeric_grounding;
use tofu_visual::scene::PaletteTokens;
use tofu_visual::session::{
    discover_chromium, execute_canvas_batch, execute_single_canvas, VisualCanvasJob,
};

/// Build a theme-bound HTML wrapper for a freeform `html_diagram` slide block,
/// expanding `{{MATH:...}}` and `{{ICON:...}}` macros and exposing deck palette
/// CSS variables (`--slide-bg`, `--slide-ink`, `--slide-primary`, `--slide-accent`,
/// `--slide-muted`, `--slide-hairline`).
fn prepare_slide_diagram_html(
    raw_html: &str,
    theme: &Value,
    width_px: u32,
    height_px: u32,
) -> String {
    let mut expanded = tofu_visual::math::expand_math_macros_with_default_pt(raw_html, 14.0);
    expanded = tofu_visual::icons::expand_icon_macros(&expanded);

    let cols = theme.get("colors").and_then(Value::as_object);
    let color_of = |k: &str, def: &str| -> String {
        cols.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .map(|s| sanitize_hex_color_strict(s, def))
            .unwrap_or_else(|| sanitize_hex_color_strict(def, "#000000"))
    };
    let bg = color_of("bg", "#FFFFFF");
    let ink = color_of("ink", "#1E293B");
    let primary = color_of("primary", "#1D4E6E");
    let accent = color_of("accent", "#A83E30");
    let muted = color_of("muted", "#64748B");
    let hairline = color_of("hairline", "#CBD5E1");

    let style_block = format!(
        "<style id=\"tofu-slide-diagram\">\n\
         :root {{ --slide-bg: {bg}; --slide-ink: {ink}; --slide-primary: {primary}; \
         --slide-accent: {accent}; --slide-muted: {muted}; --slide-hairline: {hairline}; }}\n\
         * {{ box-sizing: border-box; }}\n\
         html, body {{ margin: 0; padding: 0; width: {width_px}px; height: {height_px}px; \
         overflow: hidden; background: {bg}; color: {ink}; \
         font-family: 'MiSans', 'Noto Sans CJK SC', 'Inter', sans-serif; font-size: 14px; }}\n\
         </style>\n"
    );

    let lower = expanded.to_ascii_lowercase();
    if lower.contains("<html") {
        if let Some(pos) = lower.find("</head>") {
            let mut out = String::with_capacity(expanded.len() + style_block.len());
            out.push_str(&expanded[..pos]);
            out.push_str(&style_block);
            out.push_str(&expanded[pos..]);
            return out;
        }
        return format!("{style_block}{expanded}");
    }
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">{style_block}</head><body>{expanded}</body></html>"
    )
}

fn theme_to_palette_tokens(theme: &Value) -> PaletteTokens {
    let cols = theme.get("colors").and_then(Value::as_object);
    let get = |k: &str, def: &str| {
        cols.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .map(|s| sanitize_hex_color_strict(s, def))
            .unwrap_or_else(|| sanitize_hex_color_strict(def, "#000000"))
    };
    PaletteTokens {
        bg: get("bg", "#FFFFFF"),
        ink: get("ink", "#1E293B"),
        muted: get("muted", "#64748B"),
        primary: get("primary", "#1D4E6E"),
        accent: get("accent", "#A83E30"),
        hairline: get("hairline", "#CBD5E1"),
    }
}

/// Compile a freeform HTML+CSS+SVG vector diagram (`layout: "html_diagram"`) into
/// native editable PPTD elements (shapes, connectors, native tables, wrapped text,
/// SVG math/icon assets) placed inside `target_bounds` using ONE Chromium CDP pass.
#[allow(clippy::too_many_arguments)]
pub fn compile_html_diagram_elements(
    raw_html: &str,
    theme: &Value,
    target_bounds: [f64; 4],
    id_prefix: &str,
    asset_dir: &Path,
    media_name: &str,
    resolved_assets: &mut HashMap<String, String>,
) -> RpcResult<(Vec<Value>, Vec<String>, Option<UnifiedDomAudit>)> {
    let Some(chromium) = discover_chromium(None) else {
        return Err(RpcError::runtime_error(
            "html_diagram requires Chromium headless shell to extract native editable vector elements",
        ));
    };
    let vp_w = target_bounds[2].round().clamp(160.0, 1920.0) as u32;
    let vp_h = target_bounds[3].round().clamp(120.0, 1080.0) as u32;
    let width_pt = f64::from(vp_w) * 72.0 / 96.0;
    let height_pt = f64::from(vp_h) * 72.0 / 96.0;
    let html = prepare_slide_diagram_html(raw_html, theme, vp_w, vp_h);
    let palette_tokens = theme_to_palette_tokens(theme);

    let job = VisualCanvasJob {
        html,
        viewport_width: vp_w,
        viewport_height: vp_h,
        width_pt,
        height_pt,
        capture_scale: 1.0,
        omit_background: false,
        qa_policy: Some(DomQaPolicy::slide_page(10.0)),
        extract_scene: true,
        palette_tokens: Some(palette_tokens),
        extra_probes: Vec::new(),
        print_pdf: None,
        capture_png: false,
    };
    let outcome = execute_single_canvas(&chromium, job)
        .map_err(|e| RpcError::runtime_error(format!("html_diagram CDP extraction failed: {e}")))?;
    let scene = outcome.scene.ok_or_else(|| {
        RpcError::runtime_error("html_diagram CDP session returned no VisualScene")
    })?;
    let scene_val = serde_json::to_value(&scene)
        .map_err(|e| RpcError::runtime_error(format!("VisualScene serialization failed: {e}")))?;
    let bundle = scene_to_pptd_elements(
        &scene_val,
        target_bounds,
        id_prefix,
        true,
        asset_dir,
        media_name,
        resolved_assets,
    )?;

    // Pick the first element of each declared data-region as a PowerPoint click reveal target.
    let reveal_ids: Vec<String> = bundle
        .region_groups
        .iter()
        .filter_map(|(_, ids)| ids.first().cloned())
        .collect();
    Ok((bundle.elements, reveal_ids, outcome.dom_audit))
}

/// Paper-to-Slide Bridge helper used by `layout: "figure_embed"` slides:
/// imports either a `.pptd.json`/`.pptx` figure sidecar OR an `.html`/`.svg` figure
/// source directly into `target_bounds` as 100% native editable vector elements.
#[allow(clippy::too_many_arguments)]
pub fn compile_figure_embed_elements(
    figure_path: &Path,
    theme: &Value,
    target_bounds: [f64; 4],
    id_prefix: &str,
    remap_theme_tokens: bool,
    asset_dir: &Path,
    media_name: &str,
    resolved_assets: &mut HashMap<String, String>,
) -> RpcResult<(Vec<Value>, Vec<String>)> {
    let ext = figure_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext == "html" || ext == "htm" || ext == "svg" {
        let raw = std::fs::read_to_string(figure_path).map_err(|e| {
            RpcError::runtime_error(format!(
                "failed reading figure source '{}': {e}",
                figure_path.display()
            ))
        })?;
        let (els, reveals, _) = compile_html_diagram_elements(
            &raw,
            theme,
            target_bounds,
            id_prefix,
            asset_dir,
            media_name,
            resolved_assets,
        )?;
        return Ok((els, reveals));
    }
    embed_pptd_figure_into_slide(
        figure_path,
        target_bounds,
        id_prefix,
        remap_theme_tokens,
        resolved_assets,
    )
}

fn build_slide_measure_probe(page: &Value) -> String {
    let els = page
        .get("elements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let headings = heading_ids(els);
    let headings_json = serde_json::to_string(&headings).unwrap_or_else(|_| "[]".to_string());
    format!("({MEASURE_JS})({headings_json})")
}

/// Run single-pass Chromium CDP layout measurement + WCAG contrast + arrow CTM +
/// CJK phrase-break QA across all pages of `deck`, optionally applying deterministic
/// zero-LLM repairs (`line_break_repairs` + `relayout_repairs`) monotonically.
pub fn run_deck_cdp_layout_qa_and_repair(
    deck: &mut Value,
    deck_root: &str,
    auto_repair: bool,
    source_evidence: Option<&str>,
) -> Value {
    let Some(chromium) = discover_chromium(None) else {
        return json!({
            "active": false,
            "ok": true,
            "skipped_reason": "chromium_unavailable",
            "pages_measured": 0,
            "total_findings": 0,
            "auto_repaired_pages": [],
            "pages": [],
        });
    };
    run_deck_cdp_layout_qa_with_chromium(&chromium, deck, deck_root, auto_repair, source_evidence)
}

fn run_deck_cdp_layout_qa_with_chromium(
    chromium: &Path,
    deck: &mut Value,
    deck_root: &str,
    auto_repair: bool,
    source_evidence: Option<&str>,
) -> Value {
    let width = deck["width"]
        .as_i64()
        .or_else(|| {
            deck.get("size")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .and_then(Value::as_i64)
        })
        .unwrap_or(1280)
        .max(320) as u32;
    let height = deck["height"]
        .as_i64()
        .or_else(|| {
            deck.get("size")
                .and_then(Value::as_array)
                .and_then(|a| a.get(1))
                .and_then(Value::as_i64)
        })
        .unwrap_or(720)
        .max(240) as u32;
    let theme = deck.get("theme").cloned().unwrap_or_else(|| json!({}));
    let pages_len = deck
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::len)
        .unwrap_or(0);
    if pages_len == 0 {
        return json!({
            "active": true,
            "ok": true,
            "pages_measured": 0,
            "total_findings": 0,
            "auto_repaired_pages": [],
            "pages": [],
        });
    }

    let build_jobs = |deck_val: &Value, indices: &[usize]| -> Vec<VisualCanvasJob> {
        let font_map = HashMap::new();
        indices
            .iter()
            .filter_map(|&idx| {
                let page = deck_val.get("pages")?.get(idx)?;
                let inlined = inline_local_page_images(page, deck_root);
                let rendered = render_page_html(
                    i64::from(width),
                    i64::from(height),
                    deck_root,
                    &theme,
                    &inlined,
                    &font_map,
                    "MiSans",
                    "",
                );
                let html = rendered["html"].as_str().unwrap_or("").to_string();
                let measure_expr = build_slide_measure_probe(page);
                Some(VisualCanvasJob {
                    html,
                    viewport_width: width,
                    viewport_height: height,
                    width_pt: f64::from(width) * 72.0 / 96.0,
                    height_pt: f64::from(height) * 72.0 / 96.0,
                    capture_scale: 1.0,
                    omit_background: false,
                    qa_policy: Some(DomQaPolicy::slide_page(11.0)),
                    extract_scene: false,
                    palette_tokens: None,
                    extra_probes: vec![("slide_measure".to_string(), measure_expr)],
                    print_pdf: None,
                    capture_png: false,
                })
            })
            .collect()
    };

    let all_indices: Vec<usize> = (0..pages_len).collect();
    let initial_jobs = build_jobs(deck, &all_indices);
    let mut outcomes = match execute_canvas_batch(chromium, &initial_jobs) {
        Ok(outcomes) => outcomes,
        Err(err) => {
            return json!({
                "active": false,
                "ok": false,
                "skipped_reason": "cdp_execution_failed",
                "error": err.to_string(),
                "pages_measured": 0,
                "total_findings": 0,
                "auto_repaired_pages": [],
                "pages": [],
            });
        }
    };

    let analyze_one =
        |page: &Value, idx: usize, outcome: &tofu_visual::session::VisualCanvasOutcome| {
            let meas = outcome
                .extra_probe_results
                .get("slide_measure")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let layout_analysis = analyze_page_measurement(&meas, page, idx, 2.0);
            let mut findings: Vec<Value> = layout_analysis["findings"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            let line_breaks: Vec<Value> = layout_analysis["line_breaks"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            // Merge unified arrow-anchoring and aesthetic-restraint findings from tofu-visual DOM QA.
            let mut whitespace_ratio = 0.35;
            let mut dom_findings: Vec<String> = Vec::new();
            if let Some(ref dom) = outcome.dom_audit {
                whitespace_ratio = dom.telemetry.whitespace_ratio;
                for f in &dom.findings {
                    if f.starts_with("dom.arrow_")
                        || f.starts_with("dom.ai_pastel_")
                        || f.starts_with("dom.excessive_accent_")
                    {
                        dom_findings.push(f.clone());
                        findings.push(json!({
                            "kind": "visual_dom",
                            "severity": "major",
                            "page": idx + 1,
                            "message": f,
                        }));
                    }
                }
            }
            (findings, line_breaks, whitespace_ratio, dom_findings)
        };

    let mut page_reports: Vec<(Vec<Value>, Vec<Value>, f64, Vec<String>)> =
        Vec::with_capacity(pages_len);
    let mut repair_candidates: Vec<(usize, Value)> = Vec::new();

    if let Some(pages_arr) = deck.get("pages").and_then(Value::as_array) {
        for (idx, (page, outcome)) in pages_arr.iter().zip(outcomes.iter()).enumerate() {
            let (findings, line_breaks, ws, dom_f) = analyze_one(page, idx, outcome);
            if auto_repair && (!findings.is_empty() || !line_breaks.is_empty()) {
                let mut cand = page.clone();
                let mut mutated = false;
                // 1. Apply deterministic CJK/heading phrase-break `<br/>` repairs.
                let lb_map = line_break_repairs(&cand, &line_breaks);
                if !lb_map.is_empty() {
                    let ops: Vec<Value> = lb_map
                        .into_iter()
                        .map(|(eid, text_val)| {
                            json!({
                                "op": "set_text",
                                "target": eid,
                                "text": text_val,
                            })
                        })
                        .collect();
                    let patched = apply_ops(deck_root, &cand, &ops);
                    if patched["errors"].as_array().is_none_or(Vec::is_empty) {
                        if let Some(next_p) = patched.get("raw").or_else(|| patched.get("data")) {
                            cand = next_p.clone();
                            mutated = true;
                        }
                    }
                }
                // 2. Apply deterministic relayout geometry repairs (overflow / collision nudging).
                let relayout = relayout_repairs(&cand, &findings, i64::from(height), "lower");
                if !relayout.is_empty() {
                    let next_p = apply_relayout(&cand, &Value::Object(relayout));
                    if next_p != cand {
                        cand = next_p;
                        mutated = true;
                    }
                }
                if mutated {
                    repair_candidates.push((idx, cand));
                }
            }
            page_reports.push((findings, line_breaks, ws, dom_f));
        }
    }

    // Re-verify ONLY repaired pages in one follow-up CDP pass and adopt strictly monotonically.
    let mut auto_repaired_pages: Vec<usize> = Vec::new();
    if auto_repair && !repair_candidates.is_empty() {
        let mut scratch_deck = deck.clone();
        let mut retry_indices = Vec::with_capacity(repair_candidates.len());
        for (idx, cand_page) in &repair_candidates {
            if let Some(pages_mut) = scratch_deck.get_mut("pages").and_then(Value::as_array_mut) {
                if let Some(slot) = pages_mut.get_mut(*idx) {
                    *slot = cand_page.clone();
                    retry_indices.push(*idx);
                }
            }
        }
        let retry_jobs = build_jobs(&scratch_deck, &retry_indices);
        if let Ok(retry_outcomes) = execute_canvas_batch(chromium, &retry_jobs) {
            for ((idx, cand_page), retry_out) in repair_candidates.into_iter().zip(retry_outcomes) {
                let (next_f, next_lb, next_ws, next_dom) = analyze_one(&cand_page, idx, &retry_out);
                let prev_score = page_reports[idx].0.len() * 2 + page_reports[idx].1.len();
                let next_score = next_f.len() * 2 + next_lb.len();
                if next_score < prev_score {
                    if let Some(pages_mut) = deck.get_mut("pages").and_then(Value::as_array_mut) {
                        if let Some(slot) = pages_mut.get_mut(idx) {
                            *slot = cand_page;
                        }
                    }
                    page_reports[idx] = (next_f, next_lb, next_ws, next_dom);
                    outcomes[idx] = retry_out;
                    auto_repaired_pages.push(idx + 1);
                }
            }
        }
    }

    // Optional deterministic ExactDecimal numeric grounding check across visible slide text,
    // excluding structural slide chrome (page counters like "02 / 08" and agenda indices)
    // and table styling metadata (like cell `fontSize`).
    let mut all_texts = Vec::new();
    if let Some(pages_arr) = deck.get("pages").and_then(Value::as_array) {
        for p in pages_arr {
            if let Some(els) = p.get("elements").and_then(Value::as_array) {
                let mut non_table_els = Vec::new();
                for el in els {
                    let eid = el.get("elementId").and_then(Value::as_str).unwrap_or("");
                    if eid == "slide-pagenum" || eid.starts_with("agenda-num-") {
                        continue;
                    }
                    if el.get("elementType").and_then(Value::as_str) == Some("table") {
                        if let Some(rows) = el.get("rows").and_then(Value::as_array) {
                            for row in rows {
                                if let Some(cells) = row.as_array() {
                                    for cell in cells {
                                        if let Some(s) = cell.as_str() {
                                            all_texts.push(s.to_string());
                                        } else if let Some(s) =
                                            cell.get("text").and_then(Value::as_str)
                                        {
                                            all_texts.push(s.to_string());
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        non_table_els.push(el.clone());
                    }
                }
                if !non_table_els.is_empty() {
                    all_texts.extend(visible_text_values(&json!({ "elements": non_table_els })));
                }
            }
        }
    }
    let grounding = source_evidence
        .filter(|s| !s.trim().is_empty())
        .map(|src| audit_numeric_grounding(&all_texts, src, true));

    let mut total_findings = 0usize;
    let mut pages_json = Vec::with_capacity(pages_len);
    for (idx, (findings, line_breaks, ws, dom_f)) in page_reports.into_iter().enumerate() {
        total_findings += findings.len();
        let title = deck["pages"]
            .get(idx)
            .map(|p| py_str_or_empty(p.get("title")))
            .unwrap_or_default();
        pages_json.push(json!({
            "page": idx + 1,
            "title": title,
            "ok": findings.is_empty(),
            "finding_count": findings.len(),
            "line_break_count": line_breaks.len(),
            "whitespace_ratio": ws,
            "findings": findings,
            "line_breaks": line_breaks,
            "dom_visual_findings": dom_f,
        }));
    }

    let grounding_ok = grounding.as_ref().is_none_or(|g| g.passed);
    json!({
        "active": true,
        "ok": total_findings == 0 && grounding_ok,
        "pages_measured": pages_len,
        "total_findings": total_findings,
        "auto_repaired_pages": auto_repaired_pages,
        "numeric_grounding": grounding,
        "pages": pages_json,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepare_slide_diagram_html_rejects_css_injection_in_theme_colors() {
        let evil_theme = json!({
            "colors": {
                "bg": "#FFF; } </style><script>alert(1)</script>",
                "ink": "#111\" onload=\"alert(2)",
                "primary": "#1D4E6E",
                "accent": "#A83E30; background:url(javascript:alert(3))",
                "muted": "#64748B",
                "hairline": "#CBD5E1"
            }
        });
        let html = prepare_slide_diagram_html("<div>Safe</div>", &evil_theme, 800, 450);
        assert!(!html.contains("<script>"), "{html}");
        assert!(!html.contains("onload="), "{html}");
        assert!(!html.contains("javascript:"), "{html}");
        assert!(html.contains("--slide-bg: #FFFFFF;"), "{html}");
        assert!(html.contains("--slide-ink: #1E293B;"), "{html}");
        assert!(html.contains("--slide-primary: #1D4E6E;"), "{html}");
        assert!(html.contains("--slide-accent: #A83E30;"), "{html}");

        let tokens = theme_to_palette_tokens(&evil_theme);
        assert_eq!(tokens.bg, "#FFFFFF");
        assert_eq!(tokens.ink, "#1E293B");
        assert_eq!(tokens.primary, "#1D4E6E");
        assert_eq!(tokens.accent, "#A83E30");
    }

    #[test]
    fn cdp_execution_failure_fails_closed_with_ok_false() {
        let mut deck = json!({
            "width": 1280,
            "height": 720,
            "theme": {"colors": {"bg": "#FFFFFF", "ink": "#111111"}},
            "pages": [{
                "title": "Slide 1",
                "elements": [{
                    "elementId": "t1",
                    "elementType": "text",
                    "bounds": [40, 40, 400, 60],
                    "content": {"text": "Hello"}
                }]
            }]
        });
        let bogus_chromium = Path::new("/nonexistent/tofu-missing-chromium-binary");
        let report =
            run_deck_cdp_layout_qa_with_chromium(bogus_chromium, &mut deck, "", true, None);
        assert_eq!(report["active"], false);
        assert_eq!(
            report["ok"], false,
            "CDP failure must fail closed: {report}"
        );
        assert_eq!(report["skipped_reason"], "cdp_execution_failed");
        assert!(
            report["error"]
                .as_str()
                .is_some_and(|msg| !msg.trim().is_empty()),
            "expected diagnostic error message: {report}"
        );
    }

    #[test]
    fn relayout_repairs_lower_direction_nudges_lower_element_downward() {
        let page = json!({
            "elements": [
                {
                    "elementId": "upper",
                    "elementType": "text",
                    "bounds": [80.0, 60.0, 500.0, 40.0],
                    "content": {"text": "Heading", "align": ["left", "top"]}
                },
                {
                    "elementId": "lower",
                    "elementType": "text",
                    "bounds": [80.0, 90.0, 500.0, 60.0],
                    "content": {"text": "Body", "align": ["left", "top"]}
                }
            ]
        });
        let findings = vec![json!({
            "type": "text_collision",
            "elements": ["upper", "lower"],
            "measured": {
                "upper": {"lines": {"top": 60.0, "bottom": 100.0}, "reserve": 8.0},
                "lower": {"lines": {"top": 90.0, "bottom": 130.0}, "reserve": 0.0}
            }
        })];
        let repairs = relayout_repairs(&page, &findings, 720, "lower");
        assert!(
            repairs.contains_key("lower"),
            "expected 'lower' element to be nudged down, got {repairs:?}"
        );
        assert!(
            !repairs.contains_key("upper"),
            "upper element must stay put when moving lower: {repairs:?}"
        );
        let new_y = repairs["lower"]["bounds"][1].as_f64().unwrap();
        assert!(new_y > 90.0, "expected lower y > 90.0, got {new_y}");
    }
}
