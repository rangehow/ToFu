//! Pure-Rust structural model extraction from compact PyMuPDF page geometry.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::RpcResult;

const FULL_WIDTH_FRACTION: f64 = 0.70;
const HEADER_BAND: f64 = 0.075;
const FOOTER_BAND: f64 = 0.925;

fn caption_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)^\s*(?:figure|fig\.?|table|scheme|algorithm)\s*(?:[A-Z]?\.?\d+|[IVXLC]+)\b",
        )
        .unwrap()
    })
}

fn list_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\s*(?:[\u{2022}\u{00b7}\u{2219}\u{25e6}\u{2023}\u{25aa}\u{25ab}\-*]|\(?\d{1,3}[.)]|[a-zA-Z][.)])\s+")
            .unwrap()
    })
}

fn subset_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z]{6}\+").unwrap())
}

#[derive(Clone)]
struct Span {
    text: String,
    bbox: [f64; 4],
    font_family: String,
    font_name: String,
    font_size: f64,
    font_weight: String,
    font_style: String,
    font_flags: i64,
}

#[derive(Clone)]
struct Line {
    bbox: [f64; 4],
    text: String,
    spans: Vec<Span>,
    size: f64,
    family: String,
}

#[derive(Clone)]
struct Block {
    bbox: [f64; 4],
    kind: String,
    column: Option<usize>,
    text: String,
    lines: Vec<Line>,
    rows: Option<Vec<Vec<Option<String>>>>,
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}

fn round1_key(bbox: [f64; 4]) -> [i64; 4] {
    [
        (bbox[0] * 10.0).round() as i64,
        (bbox[1] * 10.0).round() as i64,
        (bbox[2] * 10.0).round() as i64,
        (bbox[3] * 10.0).round() as i64,
    ]
}

fn parse_bbox(val: &Value) -> Option<[f64; 4]> {
    let arr = val.as_array()?;
    if arr.len() != 4 {
        return None;
    }
    Some([
        arr[0].as_f64()?,
        arr[1].as_f64()?,
        arr[2].as_f64()?,
        arr[3].as_f64()?,
    ])
}

fn union_bbox(boxes: &[[f64; 4]]) -> [f64; 4] {
    let mut x0 = f64::INFINITY;
    let mut y0 = f64::INFINITY;
    let mut x1 = f64::NEG_INFINITY;
    let mut y1 = f64::NEG_INFINITY;
    for b in boxes {
        x0 = x0.min(b[0]);
        y0 = y0.min(b[1]);
        x1 = x1.max(b[2]);
        y1 = y1.max(b[3]);
    }
    [x0, y0, x1, y1]
}

fn font_family(font_name: &str) -> String {
    let stripped = subset_prefix_re().replace(font_name, "");
    let mut name = stripped.as_ref();
    for marker in ['-', ','] {
        if let Some((head, _)) = name.split_once(marker) {
            name = head;
        }
    }
    if name.is_empty() {
        "unknown".to_owned()
    } else {
        name.to_owned()
    }
}

fn font_weight(font_name: &str, flags: i64) -> String {
    let lowered = font_name.to_lowercase();
    if (flags & 16) != 0
        || ["bold", "black", "heavy", "semibold", "demibold"]
            .iter()
            .any(|t| lowered.contains(t))
    {
        "bold".to_owned()
    } else {
        "normal".to_owned()
    }
}

fn font_style(font_name: &str, flags: i64) -> String {
    let lowered = font_name.to_lowercase();
    if (flags & 2) != 0 || lowered.contains("italic") || lowered.contains("oblique") {
        "italic".to_owned()
    } else {
        "normal".to_owned()
    }
}

fn median_f64(mut vals: Vec<f64>, default: f64) -> f64 {
    if vals.is_empty() {
        return default;
    }
    vals.sort_by(|a, b| a.total_cmp(b));
    let mid = vals.len() / 2;
    if vals.len() % 2 == 1 {
        vals[mid]
    } else {
        (vals[mid - 1] + vals[mid]) / 2.0
    }
}

fn intersects(a: [f64; 4], b: [f64; 4]) -> bool {
    !(a[2] <= b[0] || b[2] <= a[0] || a[3] <= b[1] || b[3] <= a[1])
}

fn row_major(mut members: Vec<(usize, Line)>) -> Vec<(usize, Line)> {
    if members.is_empty() {
        return Vec::new();
    }
    members.sort_by(|a, b| {
        a.1.bbox[1]
            .total_cmp(&b.1.bbox[1])
            .then_with(|| a.1.bbox[0].total_cmp(&b.1.bbox[0]))
    });
    let mut rows: Vec<Vec<(usize, Line)>> = vec![vec![members[0].clone()]];
    for item in members.into_iter().skip(1) {
        let ref_y = rows.last().unwrap()[0].1.bbox[1];
        if (item.1.bbox[1] - ref_y).abs() <= 3.0 {
            rows.last_mut().unwrap().push(item);
        } else {
            rows.push(vec![item]);
        }
    }
    let mut out = Vec::new();
    for mut row in rows {
        row.sort_by(|a, b| a.1.bbox[0].total_cmp(&b.1.bbox[0]));
        out.extend(row);
    }
    out
}

fn detect_column_bands(lines: &[&Line], page_width: f64) -> Vec<(f64, f64)> {
    if lines.is_empty() {
        return vec![(0.0, page_width)];
    }
    let left = lines
        .iter()
        .map(|l| l.bbox[0])
        .fold(f64::INFINITY, f64::min);
    let right = lines
        .iter()
        .map(|l| l.bbox[2])
        .fold(f64::NEG_INFINITY, f64::max);
    if right - left < page_width * 0.15 {
        return vec![(left, right)];
    }
    let intervals: Vec<(f64, f64)> = lines
        .iter()
        .map(|l| (l.bbox[0] - 1.0, l.bbox[2] + 1.0))
        .collect();
    let scan_left = left as i64;
    let scan_right = (right as i64) + 1;
    let mut uncovered: Vec<(i64, i64)> = Vec::new();
    let mut run_start: Option<i64> = None;
    for x in scan_left..=scan_right {
        let xf = x as f64;
        let covered = intervals.iter().any(|(s, e)| *s <= xf && xf <= *e);
        if !covered && run_start.is_none() {
            run_start = Some(x);
        } else if covered {
            if let Some(rs) = run_start.take() {
                uncovered.push((rs, x - 1));
            }
        }
    }
    if let Some(rs) = run_start {
        uncovered.push((rs, scan_right));
    }

    let minimum_gutter = 10.0_f64.max(page_width * 0.015);
    let mut gutters = Vec::new();
    for (start, end) in uncovered {
        if ((end - start + 1) as f64) < minimum_gutter {
            continue;
        }
        let midpoint = ((start + end) as f64) / 2.0;
        if !(page_width * 0.20 <= midpoint && midpoint <= page_width * 0.80) {
            continue;
        }
        gutters.push(midpoint);
    }
    if gutters.is_empty() {
        return vec![(left, right)];
    }
    let mut boundaries = vec![left];
    for gutter in gutters {
        if gutter - *boundaries.last().unwrap() >= page_width * 0.05 {
            boundaries.push(gutter);
        }
    }
    boundaries.push(right);
    boundaries.windows(2).map(|w| (w[0], w[1])).collect()
}

fn band_index(bbox: [f64; 4], bands: &[(f64, f64)]) -> Option<usize> {
    if bands.is_empty() {
        return None;
    }
    let center = (bbox[0] + bbox[2]) / 2.0;
    for (idx, (l, r)) in bands.iter().enumerate() {
        if *l <= center && center <= *r {
            return Some(idx);
        }
    }
    let mut best_i = 0usize;
    let mut best_d = f64::INFINITY;
    for (idx, (l, r)) in bands.iter().enumerate() {
        let d = (center - (l + r) / 2.0).abs();
        if d < best_d {
            best_d = d;
            best_i = idx;
        }
    }
    Some(best_i)
}

fn column_for(
    bbox: [f64; 4],
    bands: &[(f64, f64)],
    content_width: f64,
    column_count: usize,
) -> Option<usize> {
    if column_count <= 1 {
        return if column_count > 0 { Some(0) } else { None };
    }
    let width = bbox[2] - bbox[0];
    if width >= content_width * FULL_WIDTH_FRACTION {
        return None;
    }
    for (idx, (left, right)) in bands.iter().enumerate() {
        if bbox[0] < *right && bbox[2] > *left {
            let center = (bbox[0] + bbox[2]) / 2.0;
            if *left <= center && center <= *right {
                return Some(idx);
            }
        }
    }
    band_index(bbox, bands)
}

fn make_text_block(lines: Vec<Line>, kind: &str, column: Option<usize>) -> Block {
    let boxes: Vec<[f64; 4]> = lines.iter().map(|l| l.bbox).collect();
    let text = lines
        .iter()
        .map(|l| l.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    Block {
        bbox: union_bbox(&boxes),
        kind: kind.to_owned(),
        column,
        text,
        lines,
        rows: None,
    }
}

fn group_running_lines(lines: Vec<Line>, kind: &str) -> Vec<Block> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let mut current = vec![lines[0].clone()];
    for line in lines.into_iter().skip(1) {
        let prev = current.last().unwrap();
        let gap = line.bbox[1] - prev.bbox[3];
        if gap <= 4.0_f64.max(0.6 * prev.size.max(line.size)) {
            current.push(line);
        } else {
            blocks.push(make_text_block(current, kind, None));
            current = vec![line];
        }
    }
    blocks.push(make_text_block(current, kind, None));
    blocks
}

fn same_block(prev: &Line, line: &Line) -> bool {
    let gap = line.bbox[1] - prev.bbox[3];
    if gap < -2.0 {
        return false;
    }
    if gap > 6.0_f64.max(0.8 * prev.size.max(line.size)) {
        return false;
    }
    if (prev.size - line.size).abs() > 0.5 {
        return false;
    }
    prev.family == line.family
}

fn group_text_lines(lines: Vec<Line>, column: usize) -> Vec<Block> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut blocks = Vec::new();
    let mut current = vec![lines[0].clone()];
    for line in lines.into_iter().skip(1) {
        if same_block(current.last().unwrap(), &line) {
            current.push(line);
        } else {
            blocks.push(make_text_block(current, "paragraph", Some(column)));
            current = vec![line];
        }
    }
    blocks.push(make_text_block(current, "paragraph", Some(column)));
    blocks
}

fn max_size(block: &Block) -> f64 {
    block
        .lines
        .iter()
        .flat_map(|l| l.spans.iter())
        .map(|s| s.font_size)
        .fold(0.0, f64::max)
}

fn block_to_json(block: &Block, index: Option<usize>) -> Value {
    let lines_json: Vec<Value> = block
        .lines
        .iter()
        .map(|l| {
            let spans_json: Vec<Value> = l
                .spans
                .iter()
                .map(|s| {
                    json!({
                        "text": s.text,
                        "bbox": s.bbox,
                        "font_family": s.font_family,
                        "font_name": s.font_name,
                        "font_size": s.font_size,
                        "font_weight": s.font_weight,
                        "font_style": s.font_style,
                        "font_flags": s.font_flags,
                    })
                })
                .collect();
            json!({
                "bbox": l.bbox,
                "text": l.text,
                "spans": spans_json,
            })
        })
        .collect();
    let mut obj = serde_json::Map::new();
    obj.insert("bbox".into(), json!(block.bbox));
    obj.insert("kind".into(), Value::String(block.kind.clone()));
    obj.insert(
        "column".into(),
        block.column.map(|c| json!(c)).unwrap_or(Value::Null),
    );
    obj.insert("text".into(), Value::String(block.text.clone()));
    obj.insert("lines".into(), Value::Array(lines_json));
    obj.insert(
        "rows".into(),
        block.rows.as_ref().map(|r| json!(r)).unwrap_or(Value::Null),
    );
    if let Some(i) = index {
        obj.insert("index".into(), json!(i));
        obj.insert("reading_order".into(), json!(i));
    }
    Value::Object(obj)
}

fn extract_page(raw_page: &Value) -> Value {
    let page_number = raw_page
        .get("page_number")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let width = raw_page.get("width").and_then(Value::as_f64).unwrap_or(0.0);
    let height = raw_page
        .get("height")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let mut lines: Vec<Line> = Vec::new();
    if let Some(raw_lines) = raw_page.get("lines").and_then(Value::as_array) {
        for rl in raw_lines {
            let mut spans = Vec::new();
            if let Some(raw_spans) = rl.get("spans").and_then(Value::as_array) {
                for rs in raw_spans {
                    let text = rs.get("text").and_then(Value::as_str).unwrap_or("");
                    if text.is_empty() {
                        continue;
                    }
                    let Some(bbox) = rs.get("bbox").and_then(parse_bbox) else {
                        continue;
                    };
                    let font_name = rs.get("font").and_then(Value::as_str).unwrap_or("");
                    let flags = rs.get("flags").and_then(Value::as_i64).unwrap_or(0);
                    let size = round3(rs.get("size").and_then(Value::as_f64).unwrap_or(0.0));
                    spans.push(Span {
                        text: text.to_owned(),
                        bbox,
                        font_family: font_family(font_name),
                        font_name: font_name.to_owned(),
                        font_size: size,
                        font_weight: font_weight(font_name, flags),
                        font_style: font_style(font_name, flags),
                        font_flags: flags,
                    });
                }
            }
            if spans.is_empty() {
                continue;
            }
            let boxes: Vec<[f64; 4]> = spans.iter().map(|s| s.bbox).collect();
            let bbox = union_bbox(&boxes);
            let text: String = spans.iter().map(|s| s.text.as_str()).collect();
            let size = spans.iter().map(|s| s.font_size).fold(0.0, f64::max);
            // Dominant font family by total char count (first-seen tie-break matches Python `max`).
            let mut best_family = spans[0].font_family.clone();
            let mut best_chars = 0usize;
            for span in &spans {
                let total: usize = spans
                    .iter()
                    .filter(|s| s.font_family == span.font_family)
                    .map(|s| s.text.chars().count())
                    .sum();
                if total > best_chars {
                    best_chars = total;
                    best_family = span.font_family.clone();
                }
            }
            lines.push(Line {
                bbox,
                text,
                spans,
                size,
                family: best_family,
            });
        }
    }

    // Tables
    let mut table_blocks: Vec<Block> = Vec::new();
    let mut table_line_ids: HashSet<usize> = HashSet::new();
    if let Some(raw_tables) = raw_page.get("tables").and_then(Value::as_array) {
        for rt in raw_tables {
            let Some(bbox) = rt.get("bbox").and_then(parse_bbox) else {
                continue;
            };
            let mut members = Vec::new();
            for (idx, line) in lines.iter().enumerate() {
                let cx = (line.bbox[0] + line.bbox[2]) / 2.0;
                let cy = (line.bbox[1] + line.bbox[3]) / 2.0;
                if bbox[0] - 1.0 <= cx
                    && cx <= bbox[2] + 1.0
                    && bbox[1] - 1.0 <= cy
                    && cy <= bbox[3] + 1.0
                {
                    members.push((idx, line.clone()));
                }
            }
            if members.is_empty() {
                continue;
            }
            for (idx, _) in &members {
                table_line_ids.insert(*idx);
            }
            let ordered: Vec<Line> = row_major(members).into_iter().map(|(_, l)| l).collect();
            let mut cell_rows: Vec<Vec<Option<String>>> = Vec::new();
            if let Some(raw_rows) = rt.get("rows").and_then(Value::as_array) {
                for rrow in raw_rows {
                    let mut cells: Vec<Option<String>> = Vec::new();
                    if let Some(rcells) = rrow.as_array() {
                        for cell in rcells {
                            if cell.is_null() {
                                cells.push(None);
                                continue;
                            }
                            let Some([x0, y0, x1, y1]) = parse_bbox(cell) else {
                                cells.push(None);
                                continue;
                            };
                            let mut c_members = Vec::new();
                            for (idx, line) in lines.iter().enumerate() {
                                let cx = (line.bbox[0] + line.bbox[2]) / 2.0;
                                let cy = (line.bbox[1] + line.bbox[3]) / 2.0;
                                if x0 <= cx && cx < x1 && y0 <= cy && cy < y1 {
                                    c_members.push((idx, line.clone()));
                                }
                            }
                            let c_ord: Vec<Line> =
                                row_major(c_members).into_iter().map(|(_, l)| l).collect();
                            let c_text = c_ord
                                .iter()
                                .map(|l| l.text.as_str())
                                .collect::<Vec<_>>()
                                .join("\n");
                            cells.push(Some(c_text));
                        }
                    }
                    cell_rows.push(cells);
                }
            }
            let text = ordered
                .iter()
                .map(|l| l.text.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            table_blocks.push(Block {
                bbox,
                kind: "table".to_owned(),
                column: None,
                text,
                lines: ordered,
                rows: Some(cell_rows),
            });
        }
    }

    let body_sizes: Vec<f64> = lines
        .iter()
        .enumerate()
        .filter(|(i, l)| !table_line_ids.contains(i) && l.size > 0.0)
        .map(|(_, l)| l.size)
        .collect();
    let body_median = median_f64(body_sizes, 12.0);

    // Running heads/folios
    let mut header_ids: HashSet<usize> = HashSet::new();
    let mut footer_ids: HashSet<usize> = HashSet::new();
    for (idx, line) in lines.iter().enumerate() {
        if line.size > body_median * 1.1 {
            continue;
        }
        if line.bbox[3] <= height * HEADER_BAND {
            header_ids.insert(idx);
        } else if line.bbox[1] >= height * FOOTER_BAND {
            footer_ids.insert(idx);
        }
    }

    // Images
    let page_area = (width * height).max(1.0);
    let raw_image_bboxes: Vec<[f64; 4]> = raw_page
        .get("images")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(parse_bbox).collect())
        .unwrap_or_default();
    let mut seen_imgs: HashSet<[i64; 4]> = HashSet::new();
    let mut image_blocks: Vec<Block> = Vec::new();
    for bbox in &raw_image_bboxes {
        if bbox[2] <= bbox[0] || bbox[3] <= bbox[1] {
            continue;
        }
        if !seen_imgs.insert(round1_key(*bbox)) {
            continue;
        }
        let area = (bbox[2] - bbox[0]) * (bbox[3] - bbox[1]);
        if area < page_area * 0.01 {
            continue;
        }
        if table_blocks.iter().any(|t| intersects(*bbox, t.bbox)) {
            continue;
        }
        image_blocks.push(Block {
            bbox: *bbox,
            kind: "figure".to_owned(),
            column: None,
            text: String::new(),
            lines: Vec::new(),
            rows: None,
        });
    }

    // Scanned reason
    if lines.is_empty() {
        let image_area: f64 = raw_image_bboxes
            .iter()
            .map(|b| (b[2] - b[0]).max(0.0) * (b[3] - b[1]).max(0.0))
            .sum();
        let reason = if !raw_image_bboxes.is_empty() && image_area >= page_area * 0.25 {
            "scanned_page_unsupported"
        } else {
            "no_text_layer_unsupported"
        };
        let blocks_json: Vec<Value> = image_blocks
            .iter()
            .map(|b| block_to_json(b, None))
            .collect();
        return json!({
            "page_number": page_number,
            "width": width,
            "height": height,
            "supported": false,
            "unsupported_reason": reason,
            "column_count": 0,
            "columns": [],
            "blocks": blocks_json,
            "text": "",
        });
    }

    let body_line_indexes: Vec<usize> = (0..lines.len())
        .filter(|i| {
            !header_ids.contains(i) && !footer_ids.contains(i) && !table_line_ids.contains(i)
        })
        .collect();
    let column_line_indexes: Vec<usize> = body_line_indexes
        .iter()
        .copied()
        .filter(|&i| lines[i].size <= body_median * 1.4)
        .collect();
    let col_line_refs: Vec<&Line> = column_line_indexes.iter().map(|&i| &lines[i]).collect();
    let initial_bands = detect_column_bands(&col_line_refs, width);
    let bands: Vec<(f64, f64)> = initial_bands
        .iter()
        .enumerate()
        .filter(|&(bi, _)| {
            column_line_indexes
                .iter()
                .any(|&li| band_index(lines[li].bbox, &initial_bands) == Some(bi))
        })
        .map(|(_, b)| *b)
        .collect();

    let content_left = column_line_indexes
        .iter()
        .map(|&i| lines[i].bbox[0])
        .fold(f64::INFINITY, f64::min);
    let content_left = if content_left.is_finite() {
        content_left
    } else {
        0.0
    };
    let content_right = column_line_indexes
        .iter()
        .map(|&i| lines[i].bbox[2])
        .fold(f64::NEG_INFINITY, f64::max);
    let content_right = if content_right.is_finite() {
        content_right
    } else {
        width
    };
    let content_width = if bands.is_empty() {
        width.max(1.0)
    } else {
        (content_right - content_left).max(1.0)
    };

    let mut hdr_sorted: Vec<usize> = header_ids.into_iter().collect();
    hdr_sorted.sort_by(|&a, &b| lines[a].bbox[1].total_cmp(&lines[b].bbox[1]));
    let header_blocks = group_running_lines(
        hdr_sorted.into_iter().map(|i| lines[i].clone()).collect(),
        "header",
    );

    let mut ftr_sorted: Vec<usize> = footer_ids.into_iter().collect();
    ftr_sorted.sort_by(|&a, &b| lines[a].bbox[1].total_cmp(&lines[b].bbox[1]));
    let footer_blocks = group_running_lines(
        ftr_sorted.into_iter().map(|i| lines[i].clone()).collect(),
        "footer",
    );

    let mut text_blocks: Vec<Block> = Vec::new();
    for bi in 0..bands.len() {
        let mut blines: Vec<Line> = body_line_indexes
            .iter()
            .copied()
            .filter(|&li| band_index(lines[li].bbox, &bands) == Some(bi))
            .map(|li| lines[li].clone())
            .collect();
        blines.sort_by(|a, b| {
            a.bbox[1]
                .total_cmp(&b.bbox[1])
                .then_with(|| a.bbox[0].total_cmp(&b.bbox[0]))
        });
        text_blocks.extend(group_text_lines(blines, bi));
    }

    let col_count = bands.len();
    for b in &mut text_blocks {
        b.column = column_for(b.bbox, &bands, content_width, col_count);
    }
    for b in &mut table_blocks {
        b.column = column_for(b.bbox, &bands, content_width, col_count);
    }
    for b in &mut image_blocks {
        b.column = column_for(b.bbox, &bands, content_width, col_count);
    }

    let mut all_blocks: Vec<Block> = Vec::new();
    all_blocks.extend(header_blocks);
    all_blocks.extend(text_blocks);
    all_blocks.extend(table_blocks);
    all_blocks.extend(image_blocks);
    all_blocks.extend(footer_blocks);

    // Classify kinds
    let mut title_idx: Option<usize> = None;
    if page_number == 0 {
        let min_title = 14.0_f64.max(body_median * 1.4);
        let mut best_key: Option<(f64, f64)> = None;
        for (idx, b) in all_blocks.iter().enumerate() {
            if b.lines.is_empty() || b.kind == "header" || b.kind == "footer" {
                continue;
            }
            let ms = max_size(b);
            if ms >= min_title && b.bbox[1] < height * 0.4 {
                let key = (ms, -b.bbox[1]);
                if best_key.is_none_or(|bk| key.0 > bk.0 || (key.0 == bk.0 && key.1 > bk.1)) {
                    best_key = Some(key);
                    title_idx = Some(idx);
                }
            }
        }
    }
    for (idx, b) in all_blocks.iter_mut().enumerate() {
        if b.lines.is_empty() || matches!(b.kind.as_str(), "header" | "footer" | "table" | "figure")
        {
            continue;
        }
        let text = b.text.trim();
        let first_line = b.lines[0].text.trim();
        if caption_re().is_match(text) {
            b.kind = "caption".to_owned();
        } else if title_idx == Some(idx) {
            b.kind = "title".to_owned();
        } else if max_size(b) >= body_median * 1.12 && text.chars().count() <= 200 {
            b.kind = "heading".to_owned();
        } else if list_re().is_match(first_line) {
            b.kind = "list".to_owned();
        } else {
            b.kind = "paragraph".to_owned();
        }
    }

    // Reading order
    let mut headers: Vec<Block> = Vec::new();
    let mut footers: Vec<Block> = Vec::new();
    let mut body: Vec<Block> = Vec::new();
    for b in all_blocks {
        match b.kind.as_str() {
            "header" => headers.push(b),
            "footer" => footers.push(b),
            _ => body.push(b),
        }
    }
    headers.sort_by(|a, b| {
        a.bbox[1]
            .total_cmp(&b.bbox[1])
            .then_with(|| a.bbox[0].total_cmp(&b.bbox[0]))
    });
    footers.sort_by(|a, b| {
        a.bbox[1]
            .total_cmp(&b.bbox[1])
            .then_with(|| a.bbox[0].total_cmp(&b.bbox[0]))
    });

    let ordered_body: Vec<Block> = if col_count <= 1 {
        body.sort_by(|a, b| {
            a.bbox[1]
                .total_cmp(&b.bbox[1])
                .then_with(|| a.bbox[0].total_cmp(&b.bbox[0]))
        });
        body
    } else {
        let mut full_width: Vec<usize> = (0..body.len())
            .filter(|&i| body[i].column.is_none())
            .collect();
        full_width.sort_by(|&a, &b| {
            body[a].bbox[1]
                .total_cmp(&body[b].bbox[1])
                .then_with(|| body[a].bbox[0].total_cmp(&body[b].bbox[0]))
        });
        let mut col_map: HashMap<usize, Vec<usize>> = HashMap::new();
        for c in 0..col_count {
            col_map.insert(c, Vec::new());
        }
        for (i, b) in body.iter().enumerate() {
            if let Some(c) = b.column {
                col_map.entry(c).or_default().push(i);
            }
        }
        for members in col_map.values_mut() {
            members.sort_by(|&a, &b| {
                body[a].bbox[1]
                    .total_cmp(&body[b].bbox[1])
                    .then_with(|| body[a].bbox[0].total_cmp(&body[b].bbox[0]))
            });
        }
        let mut emitted = vec![false; body.len()];
        let mut order: Vec<usize> = Vec::with_capacity(body.len());
        for sep_idx in full_width {
            let sep_y = body[sep_idx].bbox[1] - 1.0;
            for c in 0..col_count {
                if let Some(members) = col_map.get(&c) {
                    for &bi in members {
                        if !emitted[bi] && body[bi].bbox[1] < sep_y {
                            emitted[bi] = true;
                            order.push(bi);
                        }
                    }
                }
            }
            if !emitted[sep_idx] {
                emitted[sep_idx] = true;
                order.push(sep_idx);
            }
        }
        for c in 0..col_count {
            if let Some(members) = col_map.get(&c) {
                for &bi in members {
                    if !emitted[bi] {
                        emitted[bi] = true;
                        order.push(bi);
                    }
                }
            }
        }
        let mut slots: Vec<Option<Block>> = body.into_iter().map(Some).collect();
        order.into_iter().filter_map(|i| slots[i].take()).collect()
    };

    let mut ordered: Vec<Block> =
        Vec::with_capacity(headers.len() + ordered_body.len() + footers.len());
    ordered.extend(headers);
    ordered.extend(ordered_body);
    ordered.extend(footers);

    let mut columns_json: Vec<Value> = Vec::new();
    for c in 0..bands.len() {
        let members: Vec<&Block> = ordered.iter().filter(|b| b.column == Some(c)).collect();
        if members.is_empty() {
            continue;
        }
        let boxes: Vec<[f64; 4]> = members.iter().map(|b| b.bbox).collect();
        columns_json.push(json!({
            "index": c,
            "bbox": union_bbox(&boxes),
        }));
    }

    let mut page_text = String::new();
    for b in &ordered {
        for l in &b.lines {
            for s in &l.spans {
                page_text.push_str(&s.text);
            }
        }
    }
    let blocks_json: Vec<Value> = ordered
        .iter()
        .enumerate()
        .map(|(i, b)| block_to_json(b, Some(i)))
        .collect();

    json!({
        "page_number": page_number,
        "width": width,
        "height": height,
        "supported": true,
        "unsupported_reason": Value::Null,
        "column_count": columns_json.len(),
        "columns": columns_json,
        "blocks": blocks_json,
        "text": page_text,
    })
}

pub fn extract_structure(payload: &Value) -> RpcResult<Value> {
    let raw_pages = payload
        .get("pages")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let pages: Vec<Value> = raw_pages.iter().map(extract_page).collect();
    let unsupported: Vec<Value> = pages
        .iter()
        .filter(|p| p.get("supported").and_then(Value::as_bool) != Some(true))
        .map(|p| {
            json!({
                "page_number": p["page_number"],
                "reason": p["unsupported_reason"],
            })
        })
        .collect();
    Ok(json!({
        "supported": !pages.is_empty() && unsupported.is_empty(),
        "page_count": pages.len(),
        "unsupported_pages": unsupported,
        "pages": pages,
    }))
}
