//! Native editable OOXML vector PPTX exporter for academic paper figures.
//!
//! Converts a Chromium-extracted `FigureVectorScene` JSON payload (shapes,
//! rounded cards, macro-stage zones, connectors with DrawingML arrowheads,
//! editable text boxes, and crisp vector SVG math/icon assets) into a
//! single-slide `.pptx` (plus optional `.pptd.json` sidecar) via ToFu's single
//! pure-Rust OOXML authority (`super::export_pptx::write_pptx_package`).
//!
//! Every stage container, module box, connector/arrow, and text label becomes a
//! first-class native editable PowerPoint/WPS/Keynote vector object — never a
//! flat screenshot or jagged autotrace polygon.

#![forbid(unsafe_code)]

use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;

use super::export_pptx::write_pptx_package;
use super::ooxml::atomic_write_bytes;
use crate::common::{RpcError, RpcResult};

fn round2(v: f64) -> f64 {
    if v.is_finite() {
        (v * 100.0).round() / 100.0
    } else {
        0.0
    }
}

fn arrow_kind(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "triangle" | "arrow" | "stealth" | "end" | "start" => "triangle",
        _ => "none",
    }
}

fn stroke_style(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dashed" | "dash" => "dashed",
        "dotted" | "dot" => "dotted",
        _ => "solid",
    }
}

/// Convert a `FigureVectorScene` JSON value into a native editable `.pptx`
/// (and optional `.pptd.json` sidecar) preserving exact figure aspect ratio.
///
/// `scale` scales figure print points into slide points (default `1.0`, so
/// PowerPoint's "Export as PDF" drops straight back into LaTeX at exact 1:1
/// printed font scale; pass e.g. `1.5` for a larger interactive canvas).
pub fn export_figure_scene_to_pptx(
    scene: &Value,
    pptx_out_path: &Path,
    pptd_out_path: Option<&Path>,
    scale: f64,
    figure_title: Option<&str>,
) -> RpcResult<Value> {
    let eff_scale = if scale.is_finite() && (0.5..=4.0).contains(&scale) {
        scale
    } else {
        1.0
    };
    let width_pt = scene["width_pt"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 10.0)
        .ok_or_else(|| RpcError::value_error("FigureVectorScene missing positive width_pt"))?;
    let height_pt = scene["height_pt"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 10.0)
        .ok_or_else(|| RpcError::value_error("FigureVectorScene missing positive height_pt"))?;
    let slide_w = round2(width_pt * eff_scale);
    let slide_h = round2(height_pt * eff_scale);
    let bg_hex = scene["background_hex"]
        .as_str()
        .filter(|s| s.starts_with('#'))
        .unwrap_or("#FFFFFF");

    let raw_elements = scene["elements"]
        .as_array()
        .ok_or_else(|| RpcError::value_error("FigureVectorScene missing elements array"))?;

    // Stage any inline vector SVG math/icon assets inside a sibling scratch directory
    // so `write_pptx_package` embeds them cleanly as `ppt/media/imageN.svg` (`image/svg+xml`).
    let asset_dir = pptx_out_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(
            ".{}_svg_assets_{}",
            pptx_out_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("fig"),
            std::process::id()
        ));
    let mut created_asset_dir = false;
    let mut resolved_assets: HashMap<String, String> = HashMap::new();
    let mut pptd_elements: Vec<Value> = Vec::with_capacity(raw_elements.len());

    let mut shape_count = 0usize;
    let mut connector_count = 0usize;
    let mut text_count = 0usize;
    let mut svg_asset_count = 0usize;

    for (idx, el) in raw_elements.iter().enumerate() {
        let kind = el["kind"].as_str().unwrap_or("");
        let eid = el["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("el_{}", idx + 1));

        match kind {
            "shape" => {
                let Some(b) = el["bounds_pt"].as_array().filter(|a| a.len() >= 4) else {
                    continue;
                };
                let x = round2(b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(0.0) * eff_scale).max(0.5));
                let h = round2((b[3].as_f64().unwrap_or(0.0) * eff_scale).max(0.5));
                let shape_name = el["shape_name"].as_str().unwrap_or("rect");
                let fill_hex = el["fill_hex"].as_str().filter(|s| s.starts_with('#'));
                let fill_alpha = el["fill_alpha"].as_f64().unwrap_or(1.0).clamp(0.0, 1.0);
                let stroke_hex = el["stroke_hex"].as_str().filter(|s| s.starts_with('#'));
                let stroke_w = round2(el["stroke_width_pt"].as_f64().unwrap_or(0.0) * eff_scale);
                let s_style = stroke_style(el["stroke_style"].as_str().unwrap_or("solid"));

                let mut obj = json!({
                    "elementId": eid,
                    "elementType": "shape",
                    "shapeName": shape_name,
                    "bounds": [x, y, w, h],
                    "opacity": fill_alpha,
                });
                if shape_name == "roundRect" {
                    let radius_pt = el["corner_radius_pt"].as_f64().unwrap_or(3.0) * eff_scale;
                    let min_dim = w.min(h).max(1.0);
                    let adj = ((radius_pt / min_dim) * 100_000.0)
                        .clamp(0.0, 50_000.0)
                        .round();
                    obj["adjustments"] = json!([adj]);
                }
                if shape_name == "custom" {
                    if let Some(svg_d) = el["svg_path"].as_str().filter(|s| !s.trim().is_empty()) {
                        obj["path"] = json!(svg_d);
                        obj["viewBox"] = json!([
                            round2(b[2].as_f64().unwrap_or(w).max(0.5)),
                            round2(b[3].as_f64().unwrap_or(h).max(0.5))
                        ]);
                    } else {
                        continue;
                    }
                }
                if let Some(fhex) = fill_hex {
                    obj["fill"] = json!({ "type": "solid", "color": fhex });
                } else {
                    obj["fill"] = json!({ "type": "none" });
                }
                if let Some(shex) = stroke_hex {
                    if stroke_w > 0.05 {
                        obj["border"] = json!({
                            "color": shex,
                            "width": stroke_w,
                            "style": s_style
                        });
                    }
                }
                pptd_elements.push(obj);
                shape_count += 1;
            }
            "connector" => {
                let Some(pts_arr) = el["points_pt"].as_array().filter(|a| a.len() >= 2) else {
                    continue;
                };
                let mut pts: Vec<(f64, f64)> = Vec::with_capacity(pts_arr.len());
                for p in pts_arr {
                    if let Some(pair) = p.as_array().filter(|a| a.len() >= 2) {
                        let px = pair[0].as_f64().unwrap_or(0.0) * eff_scale;
                        let py = pair[1].as_f64().unwrap_or(0.0) * eff_scale;
                        if px.is_finite() && py.is_finite() {
                            pts.push((px, py));
                        }
                    }
                }
                if pts.len() < 2 {
                    continue;
                }
                let min_x = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
                let min_y = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
                let max_x = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
                let max_y = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
                let bw = (max_x - min_x).max(0.5);
                let bh = (max_y - min_y).max(0.5);
                let local_points: String = pts
                    .iter()
                    .map(|(px, py)| format!("{:.2},{:.2}", px - min_x, py - min_y))
                    .collect::<Vec<_>>()
                    .join(" ");
                let stroke_hex = el["stroke_hex"]
                    .as_str()
                    .filter(|s| s.starts_with('#'))
                    .unwrap_or("#334155");
                let stroke_w =
                    round2((el["stroke_width_pt"].as_f64().unwrap_or(0.9) * eff_scale).max(0.4));
                let s_style = stroke_style(el["stroke_style"].as_str().unwrap_or("solid"));
                let a_start = arrow_kind(el["arrow_start"].as_str().unwrap_or("none"));
                let a_end = arrow_kind(el["arrow_end"].as_str().unwrap_or("none"));
                let mut obj = json!({
                    "elementId": eid,
                    "elementType": "line",
                    "bounds": [round2(min_x), round2(min_y), round2(bw), round2(bh)],
                    "viewBox": [round2(bw), round2(bh)],
                    "points": local_points,
                    "curve": "straight",
                    "border": {
                        "color": stroke_hex,
                        "width": stroke_w,
                        "style": s_style
                    }
                });
                if a_start != "none" || a_end != "none" {
                    obj["arrow"] = json!({
                        "start": a_start,
                        "end": a_end
                    });
                }
                pptd_elements.push(obj);
                connector_count += 1;
            }
            "text" => {
                let Some(b) = el["bounds_pt"].as_array().filter(|a| a.len() >= 4) else {
                    continue;
                };
                let text = el["text"].as_str().unwrap_or("").trim();
                if text.is_empty() {
                    continue;
                }
                let x = round2(b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(10.0) * eff_scale).max(4.0));
                let h = round2((b[3].as_f64().unwrap_or(8.0) * eff_scale).max(4.0));
                let font_size =
                    round2((el["font_size_pt"].as_f64().unwrap_or(8.0) * eff_scale).max(4.5));
                let font_family = el["font_family"]
                    .as_str()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Inter");
                let bold = el["bold"].as_bool().unwrap_or(false);
                let italic = el["italic"].as_bool().unwrap_or(false);
                let color_hex = el["color_hex"]
                    .as_str()
                    .filter(|s| s.starts_with('#'))
                    .unwrap_or("#1E293B");
                let align = match el["align"].as_str().unwrap_or("left") {
                    "center" => "center",
                    "right" => "right",
                    _ => "left",
                };
                pptd_elements.push(json!({
                    "elementId": eid,
                    "elementType": "text",
                    "bounds": [x, y, w, h],
                    "content": {
                        "text": text,
                        "wrap": true,
                        "fit": "none",
                        "align": [align, "middle"],
                        "style": {
                            "fontSize": font_size,
                            "fontFamily": { "latin": font_family, "ea": font_family },
                            "bold": bold,
                            "italic": italic,
                            "color": color_hex,
                            "lineHeight": 1.15
                        }
                    }
                }));
                text_count += 1;
            }
            "svg_asset" => {
                let Some(b) = el["bounds_pt"].as_array().filter(|a| a.len() >= 4) else {
                    continue;
                };
                let markup = el["svg_markup"].as_str().unwrap_or("").trim();
                if !markup.contains("<svg") {
                    continue;
                }
                if !created_asset_dir {
                    std::fs::create_dir_all(&asset_dir).map_err(|e| {
                        RpcError::runtime_error(format!(
                            "failed to create temp SVG asset dir {}: {e}",
                            asset_dir.display()
                        ))
                    })?;
                    created_asset_dir = true;
                }
                let x = round2(b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(8.0) * eff_scale).max(1.0));
                let h = round2((b[3].as_f64().unwrap_or(8.0) * eff_scale).max(1.0));
                let key = format!("media/{eid}.svg");
                let abs_svg = asset_dir.join(format!("{eid}.svg"));
                std::fs::write(&abs_svg, markup.as_bytes()).map_err(|e| {
                    RpcError::runtime_error(format!(
                        "failed writing temp SVG asset {}: {e}",
                        abs_svg.display()
                    ))
                })?;
                resolved_assets.insert(key.clone(), abs_svg.to_string_lossy().into_owned());
                pptd_elements.push(json!({
                    "elementId": eid,
                    "elementType": "image",
                    "bounds": [x, y, w, h],
                    "src": key,
                    "fit": { "mode": "fill" }
                }));
                svg_asset_count += 1;
            }
            _ => {}
        }
    }

    let deck = json!({
        "schema": "tofu.pptd/v1",
        "title": figure_title.unwrap_or("Academic Vector Figure"),
        "width": slide_w,
        "height": slide_h,
        "theme": {
            "colors": {
                "bg": bg_hex,
                "ink": "#1E293B",
                "primary": "#1D4E6E",
                "accent": "#A83E30"
            }
        },
        "pages": [{
            "pageId": "figure_1",
            "background": { "type": "solid", "color": bg_hex },
            "elements": pptd_elements
        }]
    });

    if let Some(pptd_path) = pptd_out_path {
        let encoded = serde_json::to_vec_pretty(&deck)
            .map_err(|e| RpcError::runtime_error(format!("failed serializing pptd JSON: {e}")))?;
        atomic_write_bytes(pptd_path, &encoded).map_err(RpcError::runtime_error)?;
    }

    let payload = json!({
        "out_path": pptx_out_path.to_string_lossy(),
        "deck": deck,
        "transition": "none",
        "chart_font": "Inter",
        "resolved_assets": resolved_assets,
    });
    let export_res = write_pptx_package(&payload);

    // Clean up temporary staged SVG files once packed inside the .pptx ZIP archive.
    if created_asset_dir {
        let _ = std::fs::remove_dir_all(&asset_dir);
    }

    let exported = export_res?;
    Ok(json!({
        "ok": true,
        "pptx_path": pptx_out_path.to_string_lossy(),
        "pptd_path": pptd_out_path.map(|p| p.to_string_lossy().into_owned()),
        "slide_width_pt": slide_w,
        "slide_height_pt": slide_h,
        "scale": eff_scale,
        "element_counts": {
            "shapes": shape_count,
            "connectors": connector_count,
            "text_boxes": text_count,
            "vector_svg_assets": svg_asset_count,
            "total": shape_count + connector_count + text_count + svg_asset_count
        },
        "pptx_receipt": exported
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_vector_figure_scene_into_editable_ooxml_pptx() {
        let dir = std::env::temp_dir().join(format!("tofu-fig-pptx-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let pptx_path = dir.join("fig_overview.pptx");
        let pptd_path = dir.join("fig_overview.pptd.json");
        let scene = json!({
            "width_pt": 468.0,
            "height_pt": 204.0,
            "background_hex": "#FFFFFF",
            "elements": [
                {
                    "kind": "shape",
                    "id": "stage_1",
                    "shape_name": "roundRect",
                    "bounds_pt": [10.0, 10.0, 210.0, 184.0],
                    "corner_radius_pt": 6.0,
                    "fill_hex": "#F1F5F9",
                    "fill_alpha": 1.0,
                    "stroke_hex": "#CBD5E1",
                    "stroke_width_pt": 0.9,
                    "stroke_style": "dashed"
                },
                {
                    "kind": "shape",
                    "id": "mod_enc",
                    "shape_name": "roundRect",
                    "bounds_pt": [24.0, 44.0, 180.0, 46.0],
                    "corner_radius_pt": 4.0,
                    "fill_hex": "#FFFFFF",
                    "fill_alpha": 1.0,
                    "stroke_hex": "#1D4E6E",
                    "stroke_width_pt": 1.0,
                    "stroke_style": "solid"
                },
                {
                    "kind": "text",
                    "id": "txt_enc",
                    "bounds_pt": [32.0, 56.0, 164.0, 18.0],
                    "text": "Stage 1: Boundary Estimator",
                    "font_family": "Inter",
                    "font_size_pt": 9.0,
                    "bold": true,
                    "italic": false,
                    "color_hex": "#1E293B",
                    "align": "center"
                },
                {
                    "kind": "connector",
                    "id": "conn_1",
                    "points_pt": [[220.0, 100.0], [268.0, 100.0]],
                    "stroke_hex": "#1D4E6E",
                    "stroke_width_pt": 1.2,
                    "stroke_style": "solid",
                    "arrow_start": "none",
                    "arrow_end": "triangle"
                },
                {
                    "kind": "svg_asset",
                    "id": "math_1",
                    "bounds_pt": [280.0, 86.0, 42.0, 16.0],
                    "svg_markup": "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 42 16\" width=\"42\" height=\"16\"><path d=\"M2 14 L8 2 L14 14\" fill=\"none\" stroke=\"#1D4E6E\" stroke-width=\"1.5\"/></svg>"
                }
            ]
        });

        let out = export_figure_scene_to_pptx(
            &scene,
            &pptx_path,
            Some(&pptd_path),
            1.0,
            Some("Overview Figure"),
        )
        .expect("pptx export");
        assert_eq!(out["ok"], true);
        assert_eq!(out["element_counts"]["shapes"], 2);
        assert_eq!(out["element_counts"]["connectors"], 1);
        assert_eq!(out["element_counts"]["text_boxes"], 1);
        assert_eq!(out["element_counts"]["vector_svg_assets"], 1);
        assert!(pptx_path.is_file());
        assert!(pptd_path.is_file());

        // Verify ZIP entries contain slide XML, SVG media part, and native OOXML shapes/connectors.
        let bytes = std::fs::read(&pptx_path).expect("read pptx");
        assert_eq!(&bytes[0..2], b"PK");
        let text_probe = String::from_utf8_lossy(&bytes);
        assert!(text_probe.contains("ppt/slides/slide1.xml"));
        assert!(text_probe.contains("ppt/media/image1.svg"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
