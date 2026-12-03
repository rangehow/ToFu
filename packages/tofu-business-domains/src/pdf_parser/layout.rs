//! Pure-Rust bridge from extracted PDF structure to the re-layout input model (`layout.py`).

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};

const CAPTION_ATTACH_GAP_PT: f64 = 48.0;
const INK_SLACK_RATIO: f64 = 0.05;

fn layout_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("LayoutInputError", msg)
}

#[derive(Clone, Copy)]
struct Rect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

impl Rect {
    fn width(self) -> f64 {
        self.x1 - self.x0
    }
    fn height(self) -> f64 {
        self.y1 - self.y0
    }
    fn contains(self, other: Rect, tol: f64) -> bool {
        other.x0 >= self.x0 - tol
            && other.y0 >= self.y0 - tol
            && other.x1 <= self.x1 + tol
            && other.y1 <= self.y1 + tol
    }
    fn horizontally_overlaps(self, other: Rect) -> bool {
        self.x1.min(other.x1) - self.x0.max(other.x0) > 1e-6
    }
    fn to_arr(self) -> [f64; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }
}

fn parse_rect(v: &Value) -> Option<Rect> {
    let arr = v.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    let x0 = arr[0].as_f64()?;
    let y0 = arr[1].as_f64()?;
    let x1 = arr[2].as_f64()?;
    let y1 = arr[3].as_f64()?;
    if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
        return None;
    }
    Some(Rect { x0, y0, x1, y1 })
}

fn check_valid_rect(r: Rect) -> RpcResult<()> {
    if r.x1 <= r.x0 || r.y1 <= r.y0 {
        return Err(layout_err(format!(
            "Rect must have positive width and height, got ({}, {}, {}, {})",
            r.x0, r.y0, r.x1, r.y1
        )));
    }
    Ok(())
}

fn flowable_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "paragraph" => Some("text"),
        "list" => Some("list"),
        "caption" => Some("caption"),
        "heading" | "title" => Some("heading"),
        _ => None,
    }
}

fn fixed_kind(kind: &str) -> Option<&'static str> {
    match kind {
        "figure" => Some("figure"),
        "table" => Some("table"),
        _ => None,
    }
}

fn content_bounds(raw_blocks: &[Value], page_height: f64) -> (f64, f64) {
    let mut top = 0.0_f64;
    let mut bottom = page_height;
    for raw in raw_blocks {
        let kind = raw.get("kind").and_then(Value::as_str).unwrap_or("");
        let Some(r) = raw.get("bbox").and_then(parse_rect) else {
            continue;
        };
        if kind == "header" {
            top = top.max(r.y1);
        } else if kind == "footer" {
            bottom = bottom.min(r.y0);
        }
    }
    if bottom - top <= 0.0 {
        (0.0, page_height)
    } else {
        (top, bottom)
    }
}

fn max_span_size(raw_blocks: &[Value], column_id: Option<i64>) -> f64 {
    let Some(cid) = column_id else {
        return 0.0;
    };
    let mut max_s = 0.0_f64;
    for raw in raw_blocks {
        if raw.get("column").and_then(Value::as_i64) != Some(cid) {
            continue;
        }
        if let Some(lines) = raw.get("lines").and_then(Value::as_array) {
            for line in lines {
                if let Some(spans) = line.get("spans").and_then(Value::as_array) {
                    for span in spans {
                        if let Some(sz) = span.get("font_size").and_then(Value::as_f64) {
                            max_s = max_s.max(sz);
                        }
                    }
                }
            }
        }
    }
    max_s
}

fn ink_to_advance_slack(font_size: f64, page: Rect) -> f64 {
    (font_size.max(7.0) * INK_SLACK_RATIO).min(page.width() * 0.02)
}

#[derive(Clone, Copy)]
struct Col {
    column_id: i64,
    bbox: Rect,
}

fn nearest_column(rect: Rect, columns: &[Col]) -> i64 {
    let center = (rect.x0 + rect.x1) / 2.0;
    let mut best_id = columns[0].column_id;
    let mut best_key = f64::INFINITY;
    for col in columns {
        // Matches Python layout.py:288 exact key (1.0 when inside column, else edge distance).
        let key = if col.bbox.x0 <= center && center <= col.bbox.x1 {
            1.0
        } else {
            (center - col.bbox.x0)
                .abs()
                .min((center - col.bbox.x1).abs())
        };
        if key < best_key {
            best_key = key;
            best_id = col.column_id;
        }
    }
    best_id
}

#[derive(Clone)]
struct FontSpec {
    family: String,
    size_pt: f64,
    leading_pt: f64,
    weight: String,
}

fn compute_leading(lines: &[Value], size: f64) -> f64 {
    let tops: Vec<f64> = lines
        .iter()
        .filter_map(|l| l.get("bbox").and_then(parse_rect).map(|r| r.y0))
        .collect();
    let mut deltas: Vec<f64> = tops
        .windows(2)
        .filter_map(|w| {
            let d = w[1] - w[0];
            if d > 0.1 {
                Some(d)
            } else {
                None
            }
        })
        .collect();
    if deltas.is_empty() {
        return size * 1.2;
    }
    deltas.sort_by(|a, b| a.total_cmp(b));
    let mid = deltas.len() / 2;
    if deltas.len() % 2 == 1 {
        deltas[mid]
    } else {
        (deltas[mid - 1] + deltas[mid]) / 2.0
    }
}

fn compute_font_spec(raw: &Value, rect: Rect) -> FontSpec {
    let lines = raw
        .get("lines")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut weighted: Vec<((String, u64, String), f64, usize)> = Vec::new();
    for line in lines {
        if let Some(spans) = line.get("spans").and_then(Value::as_array) {
            for span in spans {
                let text = span.get("text").and_then(Value::as_str).unwrap_or("");
                if text.trim().is_empty() {
                    continue;
                }
                let fam = span
                    .get("font_family")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("unknown")
                    .to_owned();
                let sz = span.get("font_size").and_then(Value::as_f64).unwrap_or(0.0);
                let sz_bits = if sz == 0.0 {
                    0.0_f64.to_bits()
                } else {
                    sz.to_bits()
                };
                let wt = if span.get("font_weight").and_then(Value::as_str) == Some("bold") {
                    "bold".to_owned()
                } else {
                    "regular".to_owned()
                };
                let key = (fam, sz_bits, wt);
                let add = text.chars().count();
                if let Some(entry) = weighted.iter_mut().find(|e| e.0 == key) {
                    entry.2 += add;
                } else {
                    weighted.push((key, sz, add));
                }
            }
        }
    }
    if weighted.is_empty() {
        let size = rect.height().max(1.0);
        let sz = size.min(12.0);
        return FontSpec {
            family: "unknown".to_owned(),
            size_pt: sz,
            leading_pt: (sz * 1.2).max(size),
            weight: "regular".to_owned(),
        };
    }
    let mut best_idx = 0usize;
    for i in 1..weighted.len() {
        if weighted[i].2 > weighted[best_idx].2 {
            best_idx = i;
        }
    }
    let ((family, _, weight), mut size, _) = weighted[best_idx].clone();
    if size <= 0.0 {
        size = rect.height().max(1.0);
    }
    let leading = compute_leading(lines, size);
    FontSpec {
        family,
        size_pt: size,
        leading_pt: leading.max(size * 1.02),
        weight,
    }
}

#[derive(Clone)]
struct AdaptedBlock {
    block_id: String,
    kind: String,
    bbox: Rect,
    column: i64,
    font: Option<FontSpec>,
    attached_to: Option<String>,
    source_text: String,
    is_fixed: bool,
}

fn adapt_one_page(page: &Value) -> RpcResult<Value> {
    if page.get("supported").and_then(Value::as_bool) != Some(true) {
        return Err(layout_err(format!(
            "page {:?} has no usable text layer: {:?}",
            page.get("page_number"),
            page.get("unsupported_reason")
        )));
    }
    let width = page
        .get("width")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| layout_err("page has no usable size"))?;
    let height = page
        .get("height")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite())
        .ok_or_else(|| layout_err("page has no usable size"))?;
    if width <= 0.0 || height <= 0.0 {
        return Err(layout_err(format!(
            "page has non-positive size: {width}x{height}"
        )));
    }
    let page_number = page.get("page_number").and_then(Value::as_i64).unwrap_or(0);
    let page_rect = Rect {
        x0: 0.0,
        y0: 0.0,
        x1: width,
        y1: height,
    };
    let raw_blocks = page
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let (content_top, content_bottom) = content_bounds(raw_blocks, height);

    let mut columns: Vec<Col> = Vec::new();
    if let Some(raw_cols) = page.get("columns").and_then(Value::as_array) {
        for raw in raw_cols {
            let Some(r) = raw.get("bbox").and_then(parse_rect) else {
                continue;
            };
            let idx_opt = raw.get("index").and_then(Value::as_i64);
            let x1 = r.x1 + ink_to_advance_slack(max_span_size(raw_blocks, idx_opt), page_rect);
            let band = Rect {
                x0: page_rect.x0.max(r.x0.min(page_rect.x1)),
                y0: page_rect.y0.max(r.y0.min(content_top).min(page_rect.y1)),
                x1: page_rect.x0.max(x1.min(page_rect.x1)),
                y1: page_rect.y0.max(r.y1.max(content_bottom).min(page_rect.y1)),
            };
            if band.width() <= 0.0 || band.height() <= 0.0 {
                continue;
            }
            columns.push(Col {
                column_id: idx_opt.unwrap_or(columns.len() as i64),
                bbox: band,
            });
        }
    }
    if columns.is_empty() {
        columns.push(Col {
            column_id: 0,
            bbox: Rect {
                x0: page_rect.x0,
                y0: content_top,
                x1: page_rect.x1,
                y1: content_bottom,
            },
        });
    }
    columns.sort_by(|a, b| {
        a.bbox
            .x0
            .total_cmp(&b.bbox.x0)
            .then_with(|| a.column_id.cmp(&b.column_id))
    });
    let mut column_ids: HashSet<i64> = HashSet::new();
    for col in &columns {
        if !column_ids.insert(col.column_id) {
            return Err(layout_err(format!(
                "page {page_number} reports duplicate column id {}",
                col.column_id
            )));
        }
    }

    let mut blocks: Vec<AdaptedBlock> = Vec::new();
    let mut preserved: Vec<Value> = Vec::new();

    for raw in raw_blocks {
        let kind = raw.get("kind").and_then(Value::as_str);
        let index_val = raw.get("index").filter(|v| !v.is_null());
        let rect_opt = raw.get("bbox").and_then(parse_rect);
        let (Some(idx_v), Some(rect)) = (index_val, rect_opt) else {
            return Err(layout_err(format!(
                "page {page_number} has a malformed block"
            )));
        };
        check_valid_rect(rect)?;
        let idx_str = match idx_v {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let block_id = format!("p{page_number}-b{idx_str}");
        if !page_rect.contains(rect, 1e-3) {
            return Err(layout_err(format!(
                "block '{block_id}' lies outside page {page_number}"
            )));
        }
        let kind_str = kind.unwrap_or("None");
        if matches!(kind, Some("header" | "footer")) {
            preserved.push(json!({
                "block_id": block_id,
                "kind": kind_str,
                "bbox": rect.to_arr(),
                "reason": format!("running {kind_str}"),
            }));
            continue;
        }
        if let Some(fk) = kind.and_then(fixed_kind) {
            blocks.push(AdaptedBlock {
                block_id,
                kind: fk.to_owned(),
                bbox: rect,
                column: nearest_column(rect, &columns),
                font: None,
                attached_to: None,
                source_text: String::new(),
                is_fixed: true,
            });
            continue;
        }
        let Some(flk) = kind.and_then(flowable_kind) else {
            preserved.push(json!({
                "block_id": block_id,
                "kind": kind_str,
                "bbox": rect.to_arr(),
                "reason": "unknown block kind",
            }));
            continue;
        };
        let text = raw.get("text").and_then(Value::as_str).unwrap_or("").trim();
        if text.is_empty() {
            preserved.push(json!({
                "block_id": block_id,
                "kind": kind_str,
                "bbox": rect.to_arr(),
                "reason": "empty text",
            }));
            continue;
        }
        let raw_col = raw.get("column").and_then(Value::as_i64);
        let col_id = match raw_col {
            Some(c) if column_ids.contains(&c) => c,
            _ => {
                if columns.len() == 1 {
                    columns[0].column_id
                } else {
                    preserved.push(json!({
                        "block_id": block_id,
                        "kind": kind_str,
                        "bbox": rect.to_arr(),
                        "reason": "full-width flowable on a multi-column page",
                    }));
                    continue;
                }
            }
        };
        let assigned = columns.iter().find(|c| c.column_id == col_id).unwrap();
        let left = rect.x0.max(assigned.bbox.x0);
        let right = rect.x1.min(assigned.bbox.x1);
        if right <= left {
            preserved.push(json!({
                "block_id": block_id,
                "kind": kind_str,
                "bbox": rect.to_arr(),
                "reason": "block does not lie inside its column",
            }));
            continue;
        }
        let spec = compute_font_spec(raw, rect);
        let clipped = Rect {
            x0: left,
            y0: rect.y0.max(content_top),
            x1: (right + spec.size_pt * INK_SLACK_RATIO).min(assigned.bbox.x1),
            y1: rect.y1.min(content_bottom),
        };
        if clipped.height() <= 0.0 {
            preserved.push(json!({
                "block_id": block_id,
                "kind": kind_str,
                "bbox": rect.to_arr(),
                "reason": "block does not lie inside the page measure",
            }));
            continue;
        }
        blocks.push(AdaptedBlock {
            block_id,
            kind: flk.to_owned(),
            bbox: clipped,
            column: col_id,
            font: Some(spec),
            attached_to: None,
            source_text: text.to_owned(),
            is_fixed: false,
        });
    }

    // Link captions to nearest fixed block
    let fixed_elems: Vec<(String, Rect)> = blocks
        .iter()
        .filter(|b| b.is_fixed)
        .map(|b| (b.block_id.clone(), b.bbox))
        .collect();
    for block in &mut blocks {
        if block.kind != "caption" || block.attached_to.is_some() {
            continue;
        }
        let mut best: Option<(f64, String)> = None;
        for (eid, erect) in &fixed_elems {
            if !block.bbox.horizontally_overlaps(*erect) {
                continue;
            }
            let gap = (block.bbox.y1 - erect.y0)
                .abs()
                .min((erect.y1 - block.bbox.y0).abs());
            if gap <= CAPTION_ATTACH_GAP_PT {
                let better = match &best {
                    None => true,
                    Some((bg, bid)) => gap < *bg || (gap == *bg && eid < bid),
                };
                if better {
                    best = Some((gap, eid.clone()));
                }
            }
        }
        if let Some((_, attached)) = best {
            block.attached_to = Some(attached);
        }
    }

    let cols_json: Vec<Value> = columns
        .iter()
        .map(|c| json!({"column_id": c.column_id, "bbox": c.bbox.to_arr()}))
        .collect();
    let blocks_json: Vec<Value> = blocks
        .iter()
        .map(|b| {
            json!({
                "block_id": b.block_id,
                "kind": b.kind,
                "bbox": b.bbox.to_arr(),
                "column": b.column,
                "font": b.font.as_ref().map(|f| json!({
                    "family": f.family,
                    "size_pt": f.size_pt,
                    "leading_pt": f.leading_pt,
                    "weight": f.weight,
                })),
                "attached_to": b.attached_to,
                "source_text": b.source_text,
            })
        })
        .collect();

    Ok(json!({
        "page_id": format!("page-{page_number}"),
        "page": page_rect.to_arr(),
        "columns": cols_json,
        "blocks": blocks_json,
        "preserved": preserved,
    }))
}

pub fn page_layout_from_structure(payload: &Value) -> RpcResult<Value> {
    adapt_one_page(payload.get("page").unwrap_or(&Value::Null))
}

pub fn page_layouts_from_structure(payload: &Value) -> RpcResult<Value> {
    let pages = payload
        .get("structure")
        .and_then(|s| s.get("pages"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut out = Vec::new();
    for p in pages {
        if p.get("supported").and_then(Value::as_bool) == Some(true) {
            out.push(adapt_one_page(p)?);
        }
    }
    Ok(Value::Array(out))
}
