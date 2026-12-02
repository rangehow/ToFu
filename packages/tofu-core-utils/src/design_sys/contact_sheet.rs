//! Contact sheet grid geometry calculation (pure Rust).

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

const LABEL_HEIGHT: i64 = 34;
const GUTTER: i64 = 12;
const BG_COLOR: &str = "#181818";

pub fn op_layout(payload: &Value) -> CoreUtilsResult<Value> {
    let items = payload
        .get("items")
        .and_then(Value::as_array)
        .ok_or_else(|| CoreUtilsError::value_error("contact sheet has no readable images"))?;
    if items.is_empty() {
        return Err(CoreUtilsError::value_error(
            "contact sheet has no readable images",
        ));
    }

    let req_cols = payload.get("columns").and_then(Value::as_i64).unwrap_or(4);
    let tile_width = payload
        .get("tile_width")
        .and_then(Value::as_i64)
        .unwrap_or(320);
    let label_prefix = payload
        .get("label_prefix")
        .and_then(Value::as_str)
        .unwrap_or("Page");

    let count = items.len() as i64;
    let columns = req_cols.clamp(1, count);

    let mut resized: Vec<(i64, i64, i64)> = Vec::with_capacity(items.len());
    let mut tile_h: i64 = 1;
    for (idx, item) in items.iter().enumerate() {
        let number = item
            .get("number")
            .and_then(Value::as_i64)
            .unwrap_or((idx + 1) as i64);
        let src_w = item
            .get("width")
            .and_then(Value::as_i64)
            .unwrap_or(1)
            .max(1);
        let src_h = item.get("height").and_then(Value::as_i64).unwrap_or(1);
        let ratio = (tile_width as f64) / (src_w as f64);
        let dst_h = ((src_h as f64) * ratio).round_ties_even() as i64;
        let dst_h = dst_h.max(1);
        if dst_h > tile_h {
            tile_h = dst_h;
        }
        resized.push((number, tile_width, dst_h));
    }

    let rows = (count + columns - 1) / columns;
    let sheet_width = columns * tile_width + (columns - 1) * GUTTER;
    let sheet_height = rows * (tile_h + LABEL_HEIGHT) + (rows - 1) * GUTTER;

    let mut placements: Vec<Value> = Vec::with_capacity(resized.len());
    for (slot, (number, rw, rh)) in resized.into_iter().enumerate() {
        let slot_i = slot as i64;
        let row = slot_i / columns;
        let col = slot_i % columns;
        let x = col * (tile_width + GUTTER);
        let y = row * (tile_h + LABEL_HEIGHT + GUTTER);
        placements.push(json!({
            "slot": slot_i,
            "number": number,
            "resize_width": rw,
            "resize_height": rh,
            "x": x,
            "y": y,
            "label_x": x + 8,
            "label_y": y + 10,
            "paste_y": y + LABEL_HEIGHT,
            "label": format!("{label_prefix} {number}"),
        }));
    }

    Ok(json!({
        "columns": columns,
        "rows": rows,
        "tile_width": tile_width,
        "tile_height": tile_h,
        "label_height": LABEL_HEIGHT,
        "gutter": GUTTER,
        "sheet_width": sheet_width,
        "sheet_height": sheet_height,
        "background": BG_COLOR,
        "placements": placements,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_contact_sheet_layout_basic() {
        let out = op_layout(&json!({
            "items": [
                {"number": 1, "width": 160, "height": 90},
                {"number": 2, "width": 160, "height": 90},
                {"number": 3, "width": 160, "height": 90},
            ],
            "columns": 2,
            "tile_width": 320,
            "label_prefix": "Page",
        }))
        .unwrap();
        assert_eq!(out["columns"], 2);
        assert_eq!(out["rows"], 2);
        assert_eq!(out["sheet_width"], 2 * 320 + 12);
        assert_eq!(out["sheet_height"], 2 * (180 + 34) + 12);
        assert_eq!(out["placements"][2]["label"], "Page 3");
        assert_eq!(out["placements"][2]["x"], 0);
        assert_eq!(out["placements"][2]["paste_y"], 180 + 34 + 12 + 34);
    }

    #[test]
    fn test_contact_sheet_layout_empty_fails() {
        let err = op_layout(&json!({"items": []})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
        assert!(err.message.contains("no readable images"));
    }
}
