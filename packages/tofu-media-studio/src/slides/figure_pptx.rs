//! Native editable OOXML vector PPTX exporter for academic paper figures.
//!
//! Converts a Chromium-extracted `FigureVectorScene` JSON payload (shapes,
//! rounded cards, macro-stage zones, connectors with DrawingML arrowheads,
//! editable text boxes, crisp vector SVG math/icon assets, and embedded curated
//! visual assets such as photos/illustrations) into a single-slide `.pptx`
//! (plus optional `.pptd.json` sidecar) via ToFu's single pure-Rust OOXML
//! authority (`super::export_pptx::write_pptx_package`).
//!
//! Every stage container, module box, connector/arrow, and text label becomes a
//! first-class native editable PowerPoint/WPS/Keynote vector object — never a
//! flat screenshot or jagged autotrace polygon.

#![forbid(unsafe_code)]

use base64::{engine::general_purpose::STANDARD, Engine as _};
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

fn has_arrow(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "triangle" | "arrow" | "stealth" | "end" | "start"
    )
}

fn stroke_style(raw: &str) -> &'static str {
    match raw.trim().to_ascii_lowercase().as_str() {
        "dashed" | "dash" => "dash",
        "dotted" | "dot" => "dot",
        _ => "solid",
    }
}

/// Decode a base64 `data:image/...` URI into raw bytes plus a file extension
/// supported by the OOXML media packer (`png`, `jpg`, `gif`, `svg`).
fn decode_image_data_uri(uri: &str) -> Option<(Vec<u8>, &'static str)> {
    let rest = uri.trim().strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    if !meta.to_ascii_lowercase().contains(";base64") {
        return None;
    }
    let mime = meta.split(';').next().unwrap_or("").to_ascii_lowercase();
    let ext = match mime.as_str() {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        _ => return None,
    };
    let bytes = STANDARD.decode(payload.trim()).ok()?;
    if bytes.is_empty() {
        return None;
    }
    Some((bytes, ext))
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

    // Paired PPTD sidecars must still resolve their pictures after the OOXML writer exits.
    let sidecar_media = pptd_out_path.map(|p| p.with_extension("media"));
    let scratch_dir = pptx_out_path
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
    let asset_dir = sidecar_media.as_ref().unwrap_or(&scratch_dir);
    let media_name = asset_dir.file_name().unwrap_or_default().to_string_lossy();
    let mut created_asset_dir = false;
    let mut resolved_assets: HashMap<String, String> = HashMap::new();
    let mut pptd_elements: Vec<Value> = Vec::with_capacity(raw_elements.len());

    let mut shape_count = 0usize;
    let mut connector_count = 0usize;
    let mut text_count = 0usize;
    let mut svg_asset_count = 0usize;
    let mut raster_image_count = 0usize;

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
                let a_start = has_arrow(el["arrow_start"].as_str().unwrap_or("none"));
                let a_end = has_arrow(el["arrow_end"].as_str().unwrap_or("none"));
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
                if a_start || a_end {
                    obj["arrow"] = json!([a_start, a_end]);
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
                        // Chromium already laid out each label. PPTD `style` is a named
                        // theme reference; local overrides belong directly on content.
                        "wrap": false,
                        "fit": "none",
                        "align": [align, "middle"],
                        "fontSize": font_size,
                        "fontFamily": { "latin": font_family, "ea": font_family },
                        "bold": bold,
                        "italic": italic,
                        "color": color_hex,
                        "lineHeight": 1.15
                    }
                }));
                text_count += 1;
            }
            "svg_asset" | "image" => {
                let b = el["bounds_pt"]
                    .as_array()
                    .filter(|a| a.len() >= 4)
                    .ok_or_else(|| {
                        RpcError::value_error(format!("missing bounds for picture {eid}"))
                    })?;
                let (bytes, ext, fit) = if kind == "svg_asset" {
                    let markup = el["svg_markup"].as_str().unwrap_or("").trim();
                    if !markup.contains("<svg") {
                        return Err(RpcError::value_error(format!(
                            "invalid SVG for picture {eid}"
                        )));
                    }
                    (markup.as_bytes().to_vec(), "svg", "fill")
                } else {
                    let (bytes, ext) = decode_image_data_uri(el["data_uri"].as_str().unwrap_or(""))
                        .ok_or_else(|| {
                            RpcError::value_error(format!("invalid or unsupported picture {eid}"))
                        })?;
                    (bytes, ext, "contain")
                };
                if !created_asset_dir {
                    std::fs::create_dir_all(asset_dir).map_err(|e| {
                        RpcError::runtime_error(format!("failed creating picture directory: {e}"))
                    })?;
                    created_asset_dir = true;
                }
                let x = round2(b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(8.0) * eff_scale).max(1.0));
                let h = round2((b[3].as_f64().unwrap_or(8.0) * eff_scale).max(1.0));
                let file = format!("image_{idx}.{ext}");
                let key = format!("{media_name}/{file}");
                let abs_asset = asset_dir.join(file);
                atomic_write_bytes(&abs_asset, &bytes).map_err(RpcError::runtime_error)?;
                resolved_assets.insert(key.clone(), abs_asset.to_string_lossy().into_owned());
                pptd_elements.push(json!({
                    "elementId": eid,
                    "elementType": "image",
                    "bounds": [x, y, w, h],
                    "src": key,
                    "fit": { "mode": fit }
                }));
                if ext == "svg" {
                    svg_asset_count += 1;
                } else {
                    raster_image_count += 1;
                }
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

    if created_asset_dir && sidecar_media.is_none() {
        let _ = std::fs::remove_dir_all(asset_dir);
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
            "raster_images": raster_image_count,
            "total": shape_count + connector_count + text_count + svg_asset_count + raster_image_count
        },
        "pptx_receipt": exported
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_image_uris_are_not_dropped_or_misclassified() {
        let dir = std::env::temp_dir().join(format!("tofu-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pptx = dir.join("pictures.pptx");
        let sidecar = dir.join("pictures.pptd.json");
        let mut scene = json!({"width_pt": 300, "height_pt": 120, "elements": [
            {"kind":"image", "id":"ship", "bounds_pt":[0,0,40,40], "data_uri":format!("data:image/svg+xml;base64,{}", STANDARD.encode(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><circle cx="5" cy="5" r="4"/></svg>"#))},
            {"kind":"image", "id":"photo", "bounds_pt":[50,0,40,40], "data_uri":"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="}
        ]});
        let result = export_figure_scene_to_pptx(&scene, &pptx, Some(&sidecar), 1.0, None).unwrap();
        assert_eq!(result["element_counts"]["vector_svg_assets"], 1);
        assert_eq!(result["element_counts"]["raster_images"], 1);
        let deck: Value = serde_json::from_slice(&std::fs::read(sidecar).unwrap()).unwrap();
        for el in deck["pages"][0]["elements"].as_array().unwrap() {
            assert!(dir.join(el["src"].as_str().unwrap()).is_file());
        }
        scene["elements"][0]["data_uri"] = json!("data:image/png;base64,!");
        assert!(export_figure_scene_to_pptx(&scene, &pptx, None, 1.0, None).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exports_vector_figure_scene_into_editable_ooxml_pptx() {
        let dir = std::env::temp_dir().join(format!("tofu-fig-pptx-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let pptx_path = dir.join("fig_overview.pptx");
        let pptd_path = dir.join("fig_overview.pptd.json");
        let scene = json!({
            "width_pt": 468.54,
            "height_pt": 204.42,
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
                    "stroke_style": "dotted",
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
        use crate::slides::{deck_composer, ooxml};
        let entries = ooxml::parse_zip_directory(&bytes).unwrap();
        assert!(entries.iter().any(|e| e.name == "ppt/media/image1.svg"));
        let slide = entries
            .iter()
            .find(|e| e.name == "ppt/slides/slide1.xml")
            .unwrap();
        let xml = String::from_utf8(
            ooxml::read_zip_entry(&bytes, slide, slide.uncompressed_size).unwrap(),
        )
        .unwrap();
        assert!(xml.contains(r#"sz="900" b="1""#));
        assert!(xml.contains(r#"wrap="none""#));
        assert!(xml.contains(r#"<a:srgbClr val="1E293B""#));
        assert!(xml.contains("<p:cxnSp>"));
        assert!(xml.contains(r#"<a:tailEnd type="triangle"/>"#));
        assert!(!xml.contains("<a:headEnd"));
        assert!(xml.contains(r#"<a:prstDash val="dash"/>"#));
        assert!(xml.contains(r#"<a:prstDash val="sysDot"/>"#));
        let manifest = deck_composer::inspect_deck_manifest(&pptx_path).unwrap();
        assert_eq!(manifest["width"], 469);
        assert_eq!(manifest["height"], 205);
        let html = deck_composer::render_deck_page_html_from_disk(&pptx_path, 1)
            .unwrap()
            .unwrap();
        assert!(html.contains("width:469px; height:205px"));
        assert!(html.contains("font-size:9.0px"));
        // Inline SVG baselines displace short lines and markers below their bounds.
        assert!(html.contains(".el.shape > svg, .el.line > svg { display:block; }"));
        assert!(html.contains("marker-end="));
        assert!(!html.contains("marker-start="));
        assert!(html.contains(r#"stroke-dasharray="8,5""#));
        assert!(html.contains(r#"stroke-dasharray="2,4""#));
        assert!(html.contains("data:image/svg+xml;base64,"));
        let sheet = dir.join("preview.jpg");
        deck_composer::render_deck_contact_sheet_with(&pptx_path, &sheet, None, 469, |batch| {
            assert_eq!((batch[0].1, batch[0].2), (469, 205));
            let mut png = std::io::Cursor::new(Vec::new());
            image::RgbImage::new(469, 205)
                .write_to(&mut png, image::ImageFormat::Png)
                .unwrap();
            Ok(vec![png.into_inner()])
        })
        .unwrap();
        // After moving the files together, edits must still embed the same picture.
        let moved = dir.join("moved");
        std::fs::create_dir_all(&moved).unwrap();
        for file in [&pptx_path, &pptd_path, &pptd_path.with_extension("media")] {
            std::fs::rename(file, moved.join(file.file_name().unwrap())).unwrap();
        }
        let edited = moved.join("fig_overview.pptx");
        let patch = deck_composer::patch_deck_on_disk(&edited, 1, &[], Some("Edited")).unwrap();
        assert_eq!(patch["ok"], true);
        let after = std::fs::read(&edited).unwrap();
        let media = ooxml::parse_zip_directory(&after)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "ppt/media/image1.svg")
            .unwrap();
        assert_eq!(
            ooxml::read_zip_entry(&after, &media, media.uncompressed_size).unwrap(),
            scene["elements"][4]["svg_markup"]
                .as_str()
                .unwrap()
                .as_bytes()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
