//! Pure-Rust render plan validation, redaction planning, draw-op planning,
//! and font family-key normalization (`render.py`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};
use crate::schema::as_strict_i64;

const PAGE_SIZE_TOLERANCE_PT: f64 = 0.5;
const MATCH_TOP_TOLERANCE_PT: f64 = 3.0;
const REDACT_MARGIN_PT: f64 = 1.0;

const STYLE_TOKENS: &[&str] = &[
    "regular",
    "book",
    "roman",
    "normal",
    "bold",
    "italic",
    "oblique",
    "light",
    "medium",
    "semibold",
    "demibold",
    "black",
    "thin",
    "extrabold",
    "extralight",
];

fn page_id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(\d+)\s*$").unwrap())
}

fn word_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[a-z0-9]+").unwrap())
}

fn input_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("RenderInputError", msg)
}

fn inv_err(msg: impl Into<String>) -> RpcError {
    RpcError::custom("RenderInvariantError", msg)
}

fn parse_bbox(v: &Value) -> Option<[f64; 4]> {
    let a = v.as_array()?;
    if a.len() != 4 {
        return None;
    }
    Some([
        a[0].as_f64()?,
        a[1].as_f64()?,
        a[2].as_f64()?,
        a[3].as_f64()?,
    ])
}

pub fn family_key(name: &str) -> String {
    let lowered = name.to_lowercase();
    let mut words: Vec<&str> = word_re().find_iter(&lowered).map(|m| m.as_str()).collect();
    while words.len() > 1 && STYLE_TOKENS.contains(words.last().unwrap()) {
        words.pop();
    }
    words.concat()
}

pub fn family_key_op(payload: &Value) -> RpcResult<Value> {
    let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
    Ok(Value::String(family_key(name)))
}

pub fn plan_page_render(payload: &Value) -> RpcResult<Value> {
    let page_count = payload
        .get("page_count")
        .and_then(as_strict_i64)
        .unwrap_or(0);
    let plan = payload.get("plan").unwrap_or(&Value::Null);
    let page_id = plan.get("page_id").and_then(Value::as_str).unwrap_or("");

    // 1. Resolve page index (if phase == "resolve_index", stop here so Python opens that page)
    let explicit_val = payload.get("explicit_page_index").unwrap_or(&Value::Null);
    let index: i64 = if explicit_val.is_null() {
        page_id_re()
            .captures(page_id)
            .and_then(|c| c.get(1))
            .and_then(|m| m.as_str().parse::<i64>().ok())
            .unwrap_or(0)
    } else {
        match as_strict_i64(explicit_val) {
            Some(v) => v,
            None => {
                return Err(input_err(format!(
                    "page index {explicit_val} is outside the source document ({page_count} page(s))"
                )));
            }
        }
    };
    if index < 0 || index >= page_count {
        return Err(input_err(format!(
            "page index {index} is outside the source document ({page_count} page(s))"
        )));
    }
    if payload.get("phase").and_then(Value::as_str) == Some("resolve_index") {
        return Ok(json!({"page_index": index}));
    }

    // 2. Validate page dimensions & placed/refused disjointness
    let src_w = payload
        .get("source_width")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let src_h = payload
        .get("source_height")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let plan_w = plan
        .get("page_width")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let plan_h = plan
        .get("page_height")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    if (src_w - plan_w).abs() > PAGE_SIZE_TOLERANCE_PT
        || (src_h - plan_h).abs() > PAGE_SIZE_TOLERANCE_PT
    {
        return Err(input_err(format!(
            "plan page '{page_id}' is {plan_w:.2}x{plan_h:.2}pt but source page {index} is {src_w:.2}x{src_h:.2}pt"
        )));
    }
    let refused: HashSet<String> = plan
        .get("refusal_block_ids")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let placements = plan
        .get("placements")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for p in placements {
        let bid = p.get("block_id").and_then(Value::as_str).unwrap_or("");
        if refused.contains(bid) {
            return Err(inv_err(format!("block '{bid}' is both placed and refused")));
        }
    }

    // 3. Protected fixed rects & validated flowable placements
    let mut protected: Vec<[f64; 4]> = Vec::new();
    let mut columns: HashMap<i64, [f64; 4]> = HashMap::new();
    if let Some(cols) = plan.get("columns").and_then(Value::as_array) {
        for c in cols {
            if let (Some(cid), Some(b)) = (
                c.get("column_id").and_then(Value::as_i64),
                c.get("bbox").and_then(parse_bbox),
            ) {
                columns.insert(cid, b);
            }
        }
    }
    let mut flowable_boxes: Vec<[f64; 4]> = Vec::new();
    for p in placements {
        let bid = p.get("block_id").and_then(Value::as_str).unwrap_or("");
        let preserved_geom = p
            .get("preserved_geometry")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let bbox = p.get("bbox").and_then(parse_bbox).unwrap_or([0.0; 4]);
        if preserved_geom {
            protected.push(bbox);
            continue;
        }
        let lines = p
            .get("lines")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if lines.is_empty() {
            continue;
        }
        let col_id = p.get("column").and_then(Value::as_i64);
        let Some(band) = col_id.and_then(|c| columns.get(&c)) else {
            return Err(inv_err(format!(
                "block '{bid}' names unknown column {:?} on page {index}",
                col_id
            )));
        };
        for line in lines {
            let lbox = line.get("bbox").and_then(parse_bbox).unwrap_or([0.0; 4]);
            if lbox[0] < band[0] - PAGE_SIZE_TOLERANCE_PT
                || lbox[2] > band[2] + PAGE_SIZE_TOLERANCE_PT
                || lbox[1] < band[1] - PAGE_SIZE_TOLERANCE_PT
                || lbox[3] > band[3] + PAGE_SIZE_TOLERANCE_PT
            {
                return Err(inv_err(format!(
                    "line of block '{bid}' escapes column {:?}: {lbox:?} not inside {band:?}",
                    col_id
                )));
            }
            if let Some(runs) = line.get("runs").and_then(Value::as_array) {
                for run in runs {
                    let rx0 = run.get("x0").and_then(Value::as_f64).unwrap_or(0.0);
                    let rx1 = run.get("x1").and_then(Value::as_f64).unwrap_or(0.0);
                    if rx0 < lbox[0] - PAGE_SIZE_TOLERANCE_PT
                        || rx1 > lbox[2] + PAGE_SIZE_TOLERANCE_PT
                    {
                        return Err(inv_err(format!(
                            "run of block '{bid}' escapes its line: {rx0:.2}..{rx1:.2} vs {:.2}..{:.2}",
                            lbox[0], lbox[2]
                        )));
                    }
                }
            }
        }
        let match_box = p.get("source_bbox").and_then(parse_bbox).unwrap_or(bbox);
        flowable_boxes.push(match_box);
    }

    // 4. Redaction & preserved source text planning
    let source_blocks = payload
        .get("source_blocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut preserved: Vec<Value> = Vec::new();
    let mut redact_rects: Vec<[f64; 4]> = Vec::new();
    for sb in source_blocks {
        let Some(bbox) = sb.get("bbox").and_then(parse_bbox) else {
            continue;
        };
        let text = sb.get("text").and_then(Value::as_str).unwrap_or("");
        let cx = (bbox[0] + bbox[2]) / 2.0;
        let cy = (bbox[1] + bbox[3]) / 2.0;
        if protected
            .iter()
            .any(|r| r[0] <= cx && cx <= r[2] && r[1] <= cy && cy <= r[3])
        {
            preserved.push(json!({
                "bbox": bbox,
                "text": text,
                "reason": "inside a fixed figure/table",
            }));
            continue;
        }
        let matched = flowable_boxes.iter().any(|fb| {
            let overlap = bbox[2].min(fb[2]) - bbox[0].max(fb[0]);
            overlap > 0.5 && (bbox[1] - fb[1]).abs() <= MATCH_TOP_TOLERANCE_PT
        });
        if !matched {
            preserved.push(json!({
                "bbox": bbox,
                "text": text,
                "reason": "no placed block owns this source text",
            }));
            continue;
        }
        if let Some(lines) = sb.get("lines").and_then(Value::as_array) {
            for line in lines {
                if let Some([x0, y0, x1, y1]) = parse_bbox(line) {
                    redact_rects.push([
                        x0 - REDACT_MARGIN_PT,
                        y0 - REDACT_MARGIN_PT,
                        x1 + REDACT_MARGIN_PT,
                        y1 + REDACT_MARGIN_PT,
                    ]);
                }
            }
        }
    }

    // 5. Draw operations planning
    let mut draw_ops: Vec<Value> = Vec::new();
    let mut drawn_blocks: Vec<Value> = Vec::new();
    for p in placements {
        let bid = p.get("block_id").and_then(Value::as_str).unwrap_or("");
        let lines = p
            .get("lines")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        if lines.is_empty() {
            continue;
        }
        drawn_blocks.push(Value::String(bid.to_owned()));
        if refused.contains(bid) {
            continue;
        }
        for line in lines {
            let baseline_y = line
                .get("baseline_y")
                .and_then(Value::as_f64)
                .unwrap_or(-1.0);
            if !(0.0 <= baseline_y && baseline_y <= src_h + 0.5) {
                return Err(inv_err(format!(
                    "block '{bid}' baseline {baseline_y:.2} is outside page {index}"
                )));
            }
            if let Some(runs) = line.get("runs").and_then(Value::as_array) {
                for run in runs {
                    let rtext = run.get("text").and_then(Value::as_str).unwrap_or("");
                    if rtext.trim().is_empty() {
                        continue;
                    }
                    draw_ops.push(json!({
                        "font_path": run.get("font_path").and_then(Value::as_str).unwrap_or(""),
                        "font_family": run.get("font_family").and_then(Value::as_str).unwrap_or(""),
                        "x0": run.get("x0").and_then(Value::as_f64).unwrap_or(0.0),
                        "baseline_y": baseline_y,
                        "text": rtext,
                        "font_size_pt": run.get("font_size_pt").and_then(Value::as_f64).unwrap_or(10.0),
                    }));
                }
            }
        }
    }

    Ok(json!({
        "page_index": index,
        "redact_rects": redact_rects,
        "preserved_source_text": preserved,
        "draw_ops": draw_ops,
        "drawn_blocks": drawn_blocks,
    }))
}
