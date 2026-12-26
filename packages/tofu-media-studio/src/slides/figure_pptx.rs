//! Native editable OOXML vector PPTX exporter & lossless Paper-to-Slide vector
//! embedding bridge (`VisualScene` / `FigureVectorScene` <-> PPTD v1).
//!
//! Converts a Chromium-extracted `VisualScene` (shapes, rounded cards, macro-stage
//! zones, native HTML `<table>` -> OOXML `<a:tbl>`, connectors with DrawingML
//! arrowheads, wrapped/editable text boxes, crisp vector SVG math/icon assets,
//! and embedded curated images) into:
//! 1. Standalone single-slide editable `.pptx` + `.pptd.json` (preserving exact
//!    academic `palette_tokens` and `data-region` metadata so figures can be
//!    restyled with `restyle_slides`), AND
//! 2. Direct lossless vector slide embedding (`scene_to_pptd_elements` and
//!    `embed_pptd_figure_into_slide`) so conference talks can embed paper figures
//!    as 100% editable native vector objects with automatic theme-token adaptation
//!    and step-by-step `data-region` `motion.reveal` animations.

#![forbid(unsafe_code)]

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use super::deck_composer::load_sidecar_deck;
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

/// Element counts & ordered region reveal targets emitted by [`scene_to_pptd_elements`].
#[derive(Debug, Clone, Default)]
pub struct SceneConversionCounts {
    pub shapes: usize,
    pub connectors: usize,
    pub text_boxes: usize,
    pub tables: usize,
    pub vector_svg_assets: usize,
    pub raster_images: usize,
}

impl SceneConversionCounts {
    pub fn total(&self) -> usize {
        self.shapes
            + self.connectors
            + self.text_boxes
            + self.tables
            + self.vector_svg_assets
            + self.raster_images
    }
}

/// Output of mapping a `VisualScene` into PPTD elements placed inside a target canvas box.
#[derive(Debug, Clone)]
pub struct ScenePptdBundle {
    pub elements: Vec<Value>,
    /// Ordered region names with their member element IDs (usable for PowerPoint `motion.reveal`).
    pub region_groups: Vec<(String, Vec<String>)>,
    pub counts: SceneConversionCounts,
    pub created_asset_dir: bool,
}

fn pick_color_or_token<'a>(
    el: &'a Value,
    token_field: &str,
    hex_field: &str,
    use_tokens: bool,
) -> Option<&'a str> {
    if use_tokens {
        if let Some(tok) = el
            .get(token_field)
            .and_then(Value::as_str)
            .filter(|s| s.starts_with('$'))
        {
            return Some(tok);
        }
    }
    el.get(hex_field)
        .and_then(Value::as_str)
        .filter(|s| s.starts_with('#') || s.starts_with('$'))
}

/// Convert a `VisualScene` JSON payload into native editable PPTD elements scaled
/// cleanly (aspect-preserving) into `target_bounds = [dst_x, dst_y, dst_w, dst_h]`.
#[allow(clippy::too_many_arguments)]
pub fn scene_to_pptd_elements(
    scene: &Value,
    target_bounds: [f64; 4],
    id_prefix: &str,
    use_tokens: bool,
    asset_dir: &Path,
    media_name: &str,
    resolved_assets: &mut HashMap<String, String>,
) -> RpcResult<ScenePptdBundle> {
    let width_pt = scene["width_pt"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 10.0)
        .ok_or_else(|| RpcError::value_error("FigureVectorScene missing positive width_pt"))?;
    let height_pt = scene["height_pt"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 10.0)
        .ok_or_else(|| RpcError::value_error("FigureVectorScene missing positive height_pt"))?;
    let raw_elements = scene["elements"]
        .as_array()
        .ok_or_else(|| RpcError::value_error("FigureVectorScene missing elements array"))?;

    let [dst_x, dst_y, dst_w, dst_h] = target_bounds;
    let sx = dst_w / width_pt;
    let sy = dst_h / height_pt;
    let eff_scale = sx.min(sy).max(0.1);
    let fitted_w = width_pt * eff_scale;
    let fitted_h = height_pt * eff_scale;
    let ox = dst_x + (dst_w - fitted_w) * 0.5;
    let oy = dst_y + (dst_h - fitted_h) * 0.5;

    let mut created_asset_dir = false;
    let mut pptd_elements: Vec<Value> = Vec::with_capacity(raw_elements.len());
    let mut counts = SceneConversionCounts::default();
    let mut region_order: Vec<String> = Vec::new();
    let mut region_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

    let mut track_region = |el: &Value, eid: &str| {
        if let Some(reg) = el
            .get("region")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !region_map.contains_key(reg) {
                region_order.push(reg.to_string());
            }
            region_map
                .entry(reg.to_string())
                .or_default()
                .push(eid.to_string());
        }
    };

    let element_id = |idx: usize, el: &Value| {
        let base_id = el["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("el_{}", idx + 1));
        if id_prefix.is_empty() {
            base_id
        } else {
            format!("{id_prefix}-{base_id}")
        }
    };
    // Raw scenes can bypass VisualElement deserialization. Check before
    // writing any assets: PPTD rich sub/sup runs are not Office Math.
    let marker = |v: &Value| v.as_str().is_some_and(|s| s.contains("{{MATH:"));
    let row = |v: &Value| v.as_array().is_some_and(|cells| cells.iter().any(marker));
    for (idx, el) in raw_elements.iter().enumerate() {
        let unsupported = match el["kind"].as_str() {
            Some("math_text" | "MathText") => true,
            Some("text") => marker(&el["text"]),
            Some("table") => {
                row(&el["headers"])
                    || el["rows"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(row))
            }
            _ => false,
        };
        if unsupported {
            return Err(RpcError::value_error(format!(
                "Figure math not converted for {}: editable Office Math is unsupported",
                element_id(idx, el)
            )));
        }
    }
    for (idx, el) in raw_elements.iter().enumerate() {
        let kind = el["kind"].as_str().unwrap_or("");
        let eid = element_id(idx, el);

        match kind {
            "shape" => {
                let Some(b) = el["bounds_pt"].as_array().filter(|a| a.len() >= 4) else {
                    continue;
                };
                let x = round2(ox + b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(oy + b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(0.0) * eff_scale).max(0.5));
                let h = round2((b[3].as_f64().unwrap_or(0.0) * eff_scale).max(0.5));
                let shape_name = el["shape_name"].as_str().unwrap_or("rect");
                let fill_col = pick_color_or_token(el, "fill_token", "fill_hex", use_tokens);
                let fill_alpha = el["fill_alpha"].as_f64().unwrap_or(1.0).clamp(0.0, 1.0);
                let stroke_col = pick_color_or_token(el, "stroke_token", "stroke_hex", use_tokens);
                let stroke_w = round2(el["stroke_width_pt"].as_f64().unwrap_or(0.0) * eff_scale);
                let s_style = stroke_style(el["stroke_style"].as_str().unwrap_or("solid"));

                let mut obj = json!({
                    "elementId": eid,
                    "elementType": "shape",
                    "shapeName": shape_name,
                    "bounds": [x, y, w, h],
                    "opacity": fill_alpha,
                });
                if let Some(reg) = el.get("region").and_then(Value::as_str) {
                    obj["region"] = json!(reg);
                }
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
                if let Some(fc) = fill_col {
                    obj["fill"] = json!({ "type": "solid", "color": fc });
                } else {
                    obj["fill"] = json!({ "type": "none" });
                }
                if let Some(sc) = stroke_col {
                    if stroke_w > 0.05 {
                        obj["border"] = json!({
                            "color": sc,
                            "width": stroke_w,
                            "style": s_style
                        });
                    }
                }
                track_region(el, &eid);
                pptd_elements.push(obj);
                counts.shapes += 1;
            }
            "connector" => {
                let Some(pts_arr) = el["points_pt"].as_array().filter(|a| a.len() >= 2) else {
                    continue;
                };
                let mut pts: Vec<(f64, f64)> = Vec::with_capacity(pts_arr.len());
                for p in pts_arr {
                    if let Some(pair) = p.as_array().filter(|a| a.len() >= 2) {
                        let px = ox + pair[0].as_f64().unwrap_or(0.0) * eff_scale;
                        let py = oy + pair[1].as_f64().unwrap_or(0.0) * eff_scale;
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
                let stroke_col = pick_color_or_token(el, "stroke_token", "stroke_hex", use_tokens)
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
                        "color": stroke_col,
                        "width": stroke_w,
                        "style": s_style
                    }
                });
                if let Some(reg) = el.get("region").and_then(Value::as_str) {
                    obj["region"] = json!(reg);
                }
                if a_start || a_end {
                    obj["arrow"] = json!([a_start, a_end]);
                }
                track_region(el, &eid);
                pptd_elements.push(obj);
                counts.connectors += 1;
            }
            "text" => {
                let Some(b) = el["bounds_pt"].as_array().filter(|a| a.len() >= 4) else {
                    continue;
                };
                let text = el["text"].as_str().unwrap_or("").trim();
                if text.is_empty() {
                    continue;
                }
                let x = round2(ox + b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(oy + b[1].as_f64().unwrap_or(0.0) * eff_scale);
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
                let color_col = pick_color_or_token(el, "color_token", "color_hex", use_tokens)
                    .unwrap_or("#1E293B");
                let align = match el["align"].as_str().unwrap_or("left") {
                    "center" => "center",
                    "right" => "right",
                    _ => "left",
                };
                let wrap = el["wrap"].as_bool().unwrap_or(false);
                let line_height = el["line_height"]
                    .as_f64()
                    .filter(|v| v.is_finite() && (1.0..=2.2).contains(v))
                    .unwrap_or(1.15);
                let mut obj = json!({
                    "elementId": eid,
                    "elementType": "text",
                    "bounds": [x, y, w, h],
                    "content": {
                        "text": text,
                        "wrap": wrap,
                        "fit": "none",
                        "align": [align, "middle"],
                        "fontSize": font_size,
                        "fontFamily": { "latin": font_family, "ea": font_family },
                        "bold": bold,
                        "italic": italic,
                        "color": color_col,
                        "lineHeight": line_height
                    }
                });
                if el["rotation"].is_number() {
                    obj["rotation"] = el["rotation"].clone();
                }
                if let Some(reg) = el.get("region").and_then(Value::as_str) {
                    obj["region"] = json!(reg);
                }
                track_region(el, &eid);
                pptd_elements.push(obj);
                counts.text_boxes += 1;
            }
            "table" => {
                let Some(b) = el["bounds_pt"].as_array().filter(|a| a.len() >= 4) else {
                    continue;
                };
                let x = round2(ox + b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(oy + b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(60.0) * eff_scale).max(16.0));
                let h = round2((b[3].as_f64().unwrap_or(24.0) * eff_scale).max(12.0));
                let font_size =
                    round2((el["font_size_pt"].as_f64().unwrap_or(9.0) * eff_scale).max(6.0));
                let header_bg = el["header_bg"].as_str().unwrap_or("$primary");
                let header_color = el["header_color"].as_str().unwrap_or("$bg");
                let body_color = el["body_color"].as_str().unwrap_or("$ink");
                let mut all_rows: Vec<Value> = Vec::new();
                if let Some(hdrs) = el["headers"].as_array().filter(|a| !a.is_empty()) {
                    let row: Vec<Value> = hdrs
                        .iter()
                        .map(|cell| {
                            json!({
                                "text": cell.as_str().unwrap_or(""),
                                "bold": true,
                                "fontSize": font_size,
                                "fill": header_bg,
                                "color": header_color,
                            })
                        })
                        .collect();
                    all_rows.push(Value::Array(row));
                }
                if let Some(rows) = el["rows"].as_array() {
                    for r in rows {
                        if let Some(cells) = r.as_array().filter(|a| !a.is_empty()) {
                            let row: Vec<Value> = cells
                                .iter()
                                .map(|cell| {
                                    json!({
                                        "text": cell.as_str().unwrap_or(""),
                                        "fontSize": font_size,
                                        "color": body_color,
                                    })
                                })
                                .collect();
                            all_rows.push(Value::Array(row));
                        }
                    }
                }
                if all_rows.is_empty() {
                    continue;
                }
                let cols = all_rows
                    .iter()
                    .filter_map(|r| r.as_array().map(Vec::len))
                    .max()
                    .unwrap_or(1)
                    .max(1);
                let raw_cw: Vec<f64> = el["col_widths_pt"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_f64).collect())
                    .unwrap_or_default();
                let cw_sum: f64 = raw_cw.iter().copied().sum();
                let col_widths: Vec<f64> = if raw_cw.len() == cols && cw_sum > 1.0 {
                    raw_cw
                        .iter()
                        .map(|v| round2((*v / cw_sum).max(0.05)))
                        .collect()
                } else {
                    vec![round2(1.0 / cols as f64); cols]
                };
                let rcount = all_rows.len().max(1);
                let row_heights = vec![round2(1.0 / rcount as f64); rcount];
                let mut obj = json!({
                    "elementId": eid,
                    "elementType": "table",
                    "bounds": [x, y, w, h],
                    "style": "default",
                    "columnWidths": col_widths,
                    "rowHeights": row_heights,
                    "rows": all_rows,
                });
                if let Some(reg) = el.get("region").and_then(Value::as_str) {
                    obj["region"] = json!(reg);
                }
                track_region(el, &eid);
                pptd_elements.push(obj);
                counts.tables += 1;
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
                let x = round2(ox + b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(oy + b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(8.0) * eff_scale).max(1.0));
                let h = round2((b[3].as_f64().unwrap_or(8.0) * eff_scale).max(1.0));
                let file = format!(
                    "{}_{idx}.{ext}",
                    if id_prefix.is_empty() {
                        "image"
                    } else {
                        id_prefix
                    }
                );
                let key = format!("{media_name}/{file}");
                let abs_asset = asset_dir.join(file);
                atomic_write_bytes(&abs_asset, &bytes).map_err(RpcError::runtime_error)?;
                resolved_assets.insert(key.clone(), abs_asset.to_string_lossy().into_owned());
                let mut obj = json!({
                    "elementId": eid,
                    "elementType": "image",
                    "bounds": [x, y, w, h],
                    "src": key,
                    "fit": { "mode": fit }
                });
                if let Some(reg) = el.get("region").and_then(Value::as_str) {
                    obj["region"] = json!(reg);
                }
                track_region(el, &eid);
                pptd_elements.push(obj);
                if ext == "svg" {
                    counts.vector_svg_assets += 1;
                } else {
                    counts.raster_images += 1;
                }
            }
            _ => {}
        }
    }

    let region_groups: Vec<(String, Vec<String>)> = region_order
        .into_iter()
        .filter_map(|r| region_map.remove(&r).map(|ids| (r, ids)))
        .collect();

    Ok(ScenePptdBundle {
        elements: pptd_elements,
        region_groups,
        counts,
        created_asset_dir,
    })
}

/// Convert a `VisualScene` JSON value into a standalone native editable `.pptx`
/// (and optional `.pptd.json` sidecar) preserving exact figure aspect ratio,
/// native tables, semantic `PaletteTokens`, and `data-region` grouping.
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
    let mut resolved_assets: HashMap<String, String> = HashMap::new();

    // Standalone figures preserve concrete palette_tokens on deck theme while keeping
    // explicit tokens on elements whenever bound so `restyle_slides` works cleanly.
    let use_tokens = scene
        .get("palette_tokens")
        .and_then(Value::as_object)
        .is_some();
    let bundle = scene_to_pptd_elements(
        scene,
        [0.0, 0.0, slide_w, slide_h],
        "",
        use_tokens,
        asset_dir,
        &media_name,
        &mut resolved_assets,
    )?;

    let palette_obj = scene.get("palette_tokens").and_then(Value::as_object);
    let theme_colors = json!({
        "bg": palette_obj.and_then(|p| p.get("bg")).and_then(Value::as_str).unwrap_or(bg_hex),
        "ink": palette_obj.and_then(|p| p.get("ink")).and_then(Value::as_str).unwrap_or("#1E293B"),
        "muted": palette_obj.and_then(|p| p.get("muted")).and_then(Value::as_str).unwrap_or("#64748B"),
        "primary": palette_obj.and_then(|p| p.get("primary")).and_then(Value::as_str).unwrap_or("#1D4E6E"),
        "accent": palette_obj.and_then(|p| p.get("accent")).and_then(Value::as_str).unwrap_or("#A83E30"),
        "hairline": palette_obj.and_then(|p| p.get("hairline")).and_then(Value::as_str).unwrap_or("#CBD5E1"),
    });

    let region_meta: Vec<Value> = bundle
        .region_groups
        .iter()
        .map(|(reg, ids)| json!({ "region": reg, "elements": ids }))
        .collect();

    let deck = json!({
        "schema": "tofu.pptd/v1",
        "title": figure_title.unwrap_or("Academic Vector Figure"),
        "width": slide_w,
        "height": slide_h,
        "theme": {
            "colors": theme_colors,
            "tableStyles": {
                "default": {
                    "border": { "color": "$hairline", "width": 0.75 },
                    "firstRowStyle": { "fill": "$primary", "color": "$bg", "bold": true }
                }
            }
        },
        "pages": [{
            "pageId": "figure_1",
            "background": { "type": "solid", "color": if use_tokens { "$bg" } else { bg_hex } },
            "regions": region_meta,
            "elements": bundle.elements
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

    if bundle.created_asset_dir && sidecar_media.is_none() {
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
        "regions": region_meta,
        "element_counts": {
            "shapes": bundle.counts.shapes,
            "connectors": bundle.counts.connectors,
            "text_boxes": bundle.counts.text_boxes,
            "tables": bundle.counts.tables,
            "vector_svg_assets": bundle.counts.vector_svg_assets,
            "raster_images": bundle.counts.raster_images,
            "total": bundle.counts.total()
        },
        "pptx_receipt": exported
    }))
}

/// Paper-to-Slide Bridge: import a paper figure's `.pptd.json` (or companion `.pptx`)
/// directly into a target slide bounding box as 100% native editable vector elements,
/// remapping figure colors to slide theme tokens (`$ink`, `$primary`, `$accent`, `$bg`,
/// `$hairline`) when `remap_theme_tokens` is true, and returning ordered `data-region`
/// reveal groups for PowerPoint step-by-step animation.
pub fn embed_pptd_figure_into_slide(
    figure_path: &Path,
    target_bounds: [f64; 4],
    id_prefix: &str,
    remap_theme_tokens: bool,
    resolved_assets: &mut HashMap<String, String>,
) -> RpcResult<(Vec<Value>, Vec<String>)> {
    let (_pptx_p, sidecar_path, fig_deck) = load_sidecar_deck(figure_path)?;
    let fig_w = fig_deck["width"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 10.0)
        .ok_or_else(|| RpcError::value_error("figure sidecar missing positive width"))?;
    let fig_h = fig_deck["height"]
        .as_f64()
        .filter(|v| v.is_finite() && *v > 10.0)
        .ok_or_else(|| RpcError::value_error("figure sidecar missing positive height"))?;
    let Some(first_page) = fig_deck["pages"].as_array().and_then(|p| p.first()) else {
        return Err(RpcError::value_error("figure sidecar has no pages"));
    };
    let Some(raw_elements) = first_page["elements"].as_array() else {
        return Err(RpcError::value_error("figure sidecar page has no elements"));
    };

    let fig_dir = sidecar_path.parent().unwrap_or_else(|| Path::new("."));
    let fig_colors = fig_deck["theme"]["colors"].as_object();
    let color_to_token = |hex: &str| -> String {
        if !remap_theme_tokens || hex.starts_with('$') {
            return hex.to_string();
        }
        let up = hex.trim().to_ascii_uppercase();
        if let Some(cols) = fig_colors {
            for (slot, val) in cols {
                if val
                    .as_str()
                    .is_some_and(|v| v.trim().to_ascii_uppercase() == up)
                {
                    return format!("${slot}");
                }
            }
        }
        match up.as_str() {
            "#FFFFFF" | "#FAF8F5" => "$bg".to_string(),
            "#1E293B" | "#181C24" | "#0F172A" | "#111827" => "$ink".to_string(),
            "#64748B" | "#475569" => "$muted".to_string(),
            "#CBD5E1" | "#E2E8F0" => "$hairline".to_string(),
            "#1D4E6E" | "#0072B2" | "#1E40AF" => "$primary".to_string(),
            "#A83E30" | "#D55E00" | "#9F1239" => "$accent".to_string(),
            _ => hex.to_string(),
        }
    };

    let [dst_x, dst_y, dst_w, dst_h] = target_bounds;
    let eff_scale = (dst_w / fig_w).min(dst_h / fig_h).max(0.1);
    let fitted_w = fig_w * eff_scale;
    let fitted_h = fig_h * eff_scale;
    let ox = dst_x + (dst_w - fitted_w) * 0.5;
    let oy = dst_y + (dst_h - fitted_h) * 0.5;

    let mut out_elements = Vec::with_capacity(raw_elements.len());
    let mut region_first_ids: Vec<(String, String)> = Vec::new();
    let mut seen_regions: HashMap<String, usize> = HashMap::new();

    for (idx, raw_el) in raw_elements.iter().enumerate() {
        let mut el = raw_el.clone();
        let Some(obj) = el.as_object_mut() else {
            continue;
        };
        let orig_id = obj
            .get("elementId")
            .and_then(Value::as_str)
            .unwrap_or("el")
            .to_string();
        let new_id = format!("{id_prefix}-{orig_id}-{idx}");
        obj.insert("elementId".into(), json!(new_id));

        if let Some(b) = obj.get("bounds").and_then(Value::as_array) {
            if b.len() >= 4 {
                let x = round2(ox + b[0].as_f64().unwrap_or(0.0) * eff_scale);
                let y = round2(oy + b[1].as_f64().unwrap_or(0.0) * eff_scale);
                let w = round2((b[2].as_f64().unwrap_or(1.0) * eff_scale).max(0.5));
                let h = round2((b[3].as_f64().unwrap_or(1.0) * eff_scale).max(0.5));
                obj.insert("bounds".into(), json!([x, y, w, h]));
            }
        }
        if let Some(vb) = obj.get("viewBox").and_then(Value::as_array) {
            if vb.len() >= 2 && obj.get("elementType").and_then(Value::as_str) == Some("line") {
                let bw = round2((vb[0].as_f64().unwrap_or(1.0) * eff_scale).max(0.5));
                let bh = round2((vb[1].as_f64().unwrap_or(1.0) * eff_scale).max(0.5));
                obj.insert("viewBox".into(), json!([bw, bh]));
                if let Some(pts_s) = obj.get("points").and_then(Value::as_str) {
                    let scaled_pts: String = pts_s
                        .split_whitespace()
                        .filter_map(|pair| {
                            let (a, b) = pair.split_once(',')?;
                            let px: f64 = a.parse().ok()?;
                            let py: f64 = b.parse().ok()?;
                            Some(format!("{:.2},{:.2}", px * eff_scale, py * eff_scale))
                        })
                        .collect::<Vec<_>>()
                        .join(" ");
                    if !scaled_pts.is_empty() {
                        obj.insert("points".into(), json!(scaled_pts));
                    }
                }
            }
        }
        if let Some(content) = obj.get_mut("content").and_then(Value::as_object_mut) {
            if let Some(fs) = content.get("fontSize").and_then(Value::as_f64) {
                content.insert("fontSize".into(), json!(round2((fs * eff_scale).max(8.0))));
            }
            if let Some(col) = content
                .get("color")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                content.insert("color".into(), json!(color_to_token(&col)));
            }
        }
        if let Some(fill) = obj.get_mut("fill").and_then(Value::as_object_mut) {
            if let Some(col) = fill.get("color").and_then(Value::as_str).map(str::to_owned) {
                fill.insert("color".into(), json!(color_to_token(&col)));
            }
        }
        if let Some(border) = obj.get_mut("border").and_then(Value::as_object_mut) {
            if let Some(bw) = border.get("width").and_then(Value::as_f64) {
                border.insert("width".into(), json!(round2((bw * eff_scale).max(0.5))));
            }
            if let Some(col) = border
                .get("color")
                .and_then(Value::as_str)
                .map(str::to_owned)
            {
                border.insert("color".into(), json!(color_to_token(&col)));
            }
        }
        if obj.get("elementType").and_then(Value::as_str) == Some("table") {
            if let Some(rows) = obj.get_mut("rows").and_then(Value::as_array_mut) {
                for row in rows.iter_mut() {
                    if let Some(cells) = row.as_array_mut() {
                        for cell in cells.iter_mut() {
                            if let Some(cobj) = cell.as_object_mut() {
                                if let Some(fs) = cobj.get("fontSize").and_then(Value::as_f64) {
                                    cobj.insert(
                                        "fontSize".into(),
                                        json!(round2((fs * eff_scale).max(8.0))),
                                    );
                                }
                                if let Some(col) =
                                    cobj.get("color").and_then(Value::as_str).map(str::to_owned)
                                {
                                    cobj.insert("color".into(), json!(color_to_token(&col)));
                                }
                                if let Some(fill) =
                                    cobj.get("fill").and_then(Value::as_str).map(str::to_owned)
                                {
                                    cobj.insert("fill".into(), json!(color_to_token(&fill)));
                                }
                            }
                        }
                    }
                }
            }
        }
        if obj.get("elementType").and_then(Value::as_str) == Some("image") {
            if let Some(src) = obj.get("src").and_then(Value::as_str).map(str::to_owned) {
                let candidate = fig_dir.join(&src);
                if candidate.is_file() {
                    let key = format!("{id_prefix}/{src}");
                    resolved_assets.insert(key.clone(), candidate.to_string_lossy().into_owned());
                    obj.insert("src".into(), json!(key));
                }
            }
        }

        if let Some(reg) = obj
            .get("region")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !seen_regions.contains_key(reg) {
                seen_regions.insert(reg.to_string(), region_first_ids.len());
                region_first_ids.push((reg.to_string(), new_id.clone()));
            }
        }
        out_elements.push(el);
    }

    let reveal_ids: Vec<String> = region_first_ids.into_iter().map(|(_, id)| id).collect();
    Ok((out_elements, reveal_ids))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn figure_export_rejects_math_without_writing_assets() {
        let dir = std::env::temp_dir().join(format!("tofu-figure-refuse-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let scene = json!({"width_pt":200,"height_pt":100,"elements":[
            {"kind":"image", "bounds_pt":[0,0,40,40], "data_uri":format!("data:image/svg+xml;base64,{}", STANDARD.encode(r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#))},
            {"kind":"text", "bounds_pt":[0,40,100,24], "text":"{{MATH:x}}"}
        ]});
        let pptx = dir.join("fig.pptx");
        let sidecar = dir.join("fig.pptd.json");
        for side in [None, Some(sidecar.as_path())] {
            let err = export_figure_scene_to_pptx(&scene, &pptx, side, 1.0, None).unwrap_err();
            assert!(err.message.contains("not converted"));
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn figure_math_preserves_editable_rich_scripts_and_plain_unicode() {
        use crate::slides::ooxml;
        let dir = std::env::temp_dir().join(format!("tofu-rich-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let pptx = dir.join("fig.pptx");
        let sidecar = dir.join("fig.pptd.json");
        let rich = "α<sub>i</sub> + β<sup>2</sup>";
        let plain = "plain_1 中文 Δ ≤ Ω²";
        let scene = json!({"width_pt":200,"height_pt":100,"elements":[
            {"kind":"text","bounds_pt":[0,0,180,24],"text":rich},
            {"kind":"text","bounds_pt":[0,30,180,24],"text":plain}
        ]});
        export_figure_scene_to_pptx(&scene, &pptx, Some(&sidecar), 1., None).unwrap();
        let (els, _) = embed_pptd_figure_into_slide(
            &sidecar,
            [0., 0., 200., 100.],
            "fig",
            false,
            &mut HashMap::new(),
        )
        .unwrap();
        assert_eq!(els[0]["content"]["text"], rich);
        assert_eq!(els[1]["content"]["text"], plain);
        let bytes = std::fs::read(pptx).unwrap();
        let entries = ooxml::parse_zip_directory(&bytes).unwrap();
        let slide = entries
            .iter()
            .find(|e| e.name == "ppt/slides/slide1.xml")
            .unwrap();
        let xml = String::from_utf8(
            ooxml::read_zip_entry(&bytes, slide, slide.uncompressed_size).unwrap(),
        )
        .unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        for expected in [
            plain,
            "α",
            "β",
            r#"baseline="-25000""#,
            r#"baseline="30000""#,
            "<a:t>i</a:t>",
            "<a:t>2</a:t>",
        ] {
            assert!(xml.contains(expected), "missing {expected}: {xml}");
        }
        assert!(!xml.contains("<p:pic>") && !xml.contains("&lt;sub"));
    }

    #[test]
    fn figure_math_refuses_unconverted_nodes_and_markers() {
        for element in [
            json!({"kind":"math_text", "latex":r"\alpha_i^2"}),
            json!({"kind":"MathText", "latex":r"\alpha_i^2"}),
            json!({"kind":"text", "text":r"Loss {{MATH:\alpha_i^2}}"}),
            json!({"kind":"table", "headers":["{{MATH:x}}"], "rows":[["1"]]}),
            json!({"kind":"table", "rows":[["{{MATH:x}}"]]}),
        ] {
            let mut scene = json!({"width_pt":200,"height_pt":100,"elements":[element]});
            scene["elements"][0]["bounds_pt"] = json!([0, 0, 100, 24]);
            let err = scene_to_pptd_elements(
                &scene,
                [0., 0., 200., 100.],
                "fig",
                false,
                &std::env::temp_dir(),
                "media",
                &mut HashMap::new(),
            )
            .unwrap_err();
            assert!(err.message.contains("fig-el_1") && err.message.contains("not converted"));
        }
    }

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
    fn exports_vector_scene_with_native_table_tokens_regions_and_embeds_into_slide() {
        let dir = std::env::temp_dir().join(format!("tofu-fig-pptx-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let pptx_path = dir.join("fig_overview.pptx");
        let pptd_path = dir.join("fig_overview.pptd.json");
        let scene = json!({
            "width_pt": 468.54,
            "height_pt": 204.42,
            "background_hex": "#FFFFFF",
            "palette_tokens": {
                "bg": "#FFFFFF",
                "ink": "#1E293B",
                "muted": "#64748B",
                "primary": "#1D4E6E",
                "accent": "#A83E30",
                "hairline": "#CBD5E1"
            },
            "elements": [
                {
                    "kind": "shape",
                    "id": "stage_1",
                    "region": "panel_a",
                    "shape_name": "roundRect",
                    "bounds_pt": [10.0, 10.0, 210.0, 184.0],
                    "corner_radius_pt": 6.0,
                    "fill_hex": "#F1F5F9",
                    "fill_alpha": 1.0,
                    "stroke_hex": "#CBD5E1",
                    "stroke_token": "$hairline",
                    "stroke_width_pt": 0.9,
                    "stroke_style": "dashed"
                },
                {
                    "kind": "shape",
                    "id": "mod_enc",
                    "region": "panel_a",
                    "shape_name": "roundRect",
                    "bounds_pt": [24.0, 44.0, 180.0, 46.0],
                    "corner_radius_pt": 4.0,
                    "fill_hex": "#FFFFFF",
                    "fill_token": "$bg",
                    "fill_alpha": 1.0,
                    "stroke_hex": "#1D4E6E",
                    "stroke_token": "$primary",
                    "stroke_width_pt": 1.0,
                    "stroke_style": "solid"
                },
                {
                    "kind": "text",
                    "id": "txt_enc",
                    "region": "panel_a",
                    "bounds_pt": [32.0, 56.0, 164.0, 18.0],
                    "text": "Stage 1: Boundary Estimator",
                    "font_family": "Inter",
                    "font_size_pt": 9.0,
                    "bold": true,
                    "italic": false,
                    "color_hex": "#1E293B",
                    "color_token": "$ink",
                    "align": "center"
                },
                {
                    "kind": "connector",
                    "id": "conn_1",
                    "region": "panel_a",
                    "points_pt": [[220.0, 100.0], [268.0, 100.0]],
                    "stroke_hex": "#1D4E6E",
                    "stroke_token": "$primary",
                    "stroke_width_pt": 1.2,
                    "stroke_style": "dotted",
                    "arrow_start": "none",
                    "arrow_end": "triangle"
                },
                {
                    "kind": "table",
                    "id": "tbl_1",
                    "region": "panel_b",
                    "bounds_pt": [275.0, 20.0, 180.0, 90.0],
                    "headers": ["Method", "EM (%)"],
                    "rows": [["Baseline", "61.4"], ["Ours", "78.2"]],
                    "col_widths_pt": [110.0, 70.0],
                    "font_size_pt": 8.5
                },
                {
                    "kind": "svg_asset",
                    "id": "math_1",
                    "region": "panel_b",
                    "bounds_pt": [280.0, 126.0, 42.0, 16.0],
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
        assert_eq!(out["element_counts"]["tables"], 1);
        assert_eq!(out["element_counts"]["vector_svg_assets"], 1);
        assert!(pptx_path.is_file());
        assert!(pptd_path.is_file());

        // Verify OOXML contains native <a:tbl> alongside native shapes/connectors/SVG media.
        let bytes = std::fs::read(&pptx_path).expect("read pptx");
        use crate::slides::ooxml;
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
        assert!(xml.contains("<a:tbl>"), "native table XML missing");
        assert!(xml.contains("Baseline"));
        assert!(xml.contains("78.2"));
        assert!(xml.contains("<p:cxnSp>"));

        // Paper-to-Slide Bridge: embed the exported figure into a 1280x720 slide canvas!
        let mut slide_assets = HashMap::new();
        let (embedded_els, reveal_ids) = embed_pptd_figure_into_slide(
            &pptd_path,
            [70.0, 140.0, 1140.0, 480.0],
            "fig1",
            true,
            &mut slide_assets,
        )
        .expect("embed into slide");
        assert_eq!(embedded_els.len(), 6);
        assert_eq!(
            reveal_ids.len(),
            2,
            "two data-regions should produce two reveal steps"
        );
        assert_eq!(
            slide_assets.len(),
            1,
            "SVG math asset carried into slide resolved_assets"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plain_label_styles_survive_figure_export() {
        use crate::slides::ooxml::{
            clark, parse_xml_strict, parse_zip_directory, read_zip_entry, NS_A, NS_P,
        };
        let dir = std::env::temp_dir().join(format!("tofu-labels-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pptx = dir.join("labels.pptx");
        let pptd = dir.join("labels.pptd.json");
        let scene = json!({"width_pt":400, "height_pt":320, "elements":[
            {"kind":"text","id":"base","text":"Default","bounds_pt":[40,20,120,30]},
            {"kind":"text","id":"flat","text":"Flat","bounds_pt":[40,90,120,30],"font_family":"Georgia","font_size_pt":13.25,"rotation":0},
            {"kind":"text","id":"up","text":"Up","bounds_pt":[40,170,120,30],"font_family":"Courier New","font_size_pt":16.5,"rotation":-30},
            {"kind":"text","id":"down","text":"Down","bounds_pt":[40,250,120,30],"font_family":"Cambria","font_size_pt":11.75,"rotation":22.5}
        ]});
        export_figure_scene_to_pptx(&scene, &pptx, Some(&pptd), 1.0, None).unwrap();
        let deck: Value = serde_json::from_slice(&std::fs::read(pptd).unwrap()).unwrap();
        let bytes = std::fs::read(pptx).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        let entry = parse_zip_directory(&bytes)
            .unwrap()
            .into_iter()
            .find(|e| e.name == "ppt/slides/slide1.xml")
            .unwrap();
        let slide =
            parse_xml_strict(&read_zip_entry(&bytes, &entry, entry.uncompressed_size).unwrap())
                .unwrap();
        let shapes = slide.findall_path(&[
            &clark(NS_P, "cSld"),
            &clark(NS_P, "spTree"),
            &clark(NS_P, "sp"),
        ]);
        let labels = deck["pages"][0]["elements"].as_array().unwrap();
        assert_eq!(labels.len(), 4);
        assert_eq!(shapes.len(), 4);
        let mut angles = Vec::new();
        for (i, source) in scene["elements"].as_array().unwrap().iter().enumerate() {
            let content = &labels[i]["content"];
            let node = |name| shapes[i].find_descendant(&clark(NS_A, name)).unwrap();
            let family = source["font_family"].as_str().unwrap_or("Inter");
            let size = source["font_size_pt"].as_f64().unwrap_or(8.0);
            assert_eq!(content["text"], source["text"]);
            assert_eq!(node("t").text, source["text"]);
            assert_eq!(content["fontSize"], size);
            assert_eq!(
                node("rPr").get_attr("sz").unwrap(),
                format!("{:.0}", size * 100.0)
            );
            for script in ["latin", "ea"] {
                assert_eq!(content["fontFamily"][script], family);
                assert_eq!(node(script).get_attr("typeface"), Some(family));
            }
            angles.push((labels[i]["rotation"].as_f64(), node("xfrm").get_attr("rot")));
        }
        assert_eq!(
            angles,
            [
                (None, None),
                (Some(0.0), None),
                (Some(-30.0), Some("-1800000")),
                (Some(22.5), Some("1350000"))
            ]
        );
    }

    #[test]
    fn plain_label_rotation_roundtrips_through_visual_scene() {
        let input = json!({"width_pt":300,"height_pt":200,"elements":[{"kind":"text","id":"axis","text":"Axis","bounds_pt":[60,60,100,30],"color_hex":"#111111","font_family":"Georgia","font_size_pt":12.5,"rotation":-90.0}]});
        let scene: tofu_visual::scene::VisualScene = serde_json::from_value(input).unwrap();
        assert_eq!(
            serde_json::to_value(scene).unwrap()["elements"][0]["rotation"],
            -90.0
        );
    }
}
