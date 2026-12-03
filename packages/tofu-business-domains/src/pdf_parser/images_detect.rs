//! Pure-Rust figure/table clip detection, Union-Find rectangle merging,
//! page block classification, and multi-page table continuation planning (`images/_detect.py`).

use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Value};

use crate::error::{RpcError, RpcResult};

fn figure_cap_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:Figure|Fig\.?|图)\s*\.?\s*\d").unwrap())
}

fn table_cap_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^\s*(?:Table|Tab\.?|表)\s*\.?\s*\d").unwrap())
}

fn section_head_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\s*\d+(?:\.\d+){0,3}\s+[A-Z\u{4e00}-\u{9fff}]").unwrap())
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
    fn union(self, other: Rect) -> Rect {
        Rect {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }
    fn to_arr(self) -> [f64; 4] {
        [self.x0, self.y0, self.x1, self.y1]
    }
}

fn parse_rect(v: &Value) -> Option<Rect> {
    let a = v.as_array()?;
    if a.len() != 4 {
        return None;
    }
    let x0 = a[0].as_f64()?;
    let y0 = a[1].as_f64()?;
    let x1 = a[2].as_f64()?;
    let y1 = a[3].as_f64()?;
    if !x0.is_finite() || !y0.is_finite() || !x1.is_finite() || !y1.is_finite() {
        return None;
    }
    Some(Rect { x0, y0, x1, y1 })
}

fn merge_nearby_rects(rects: &[Rect], gap: f64) -> Vec<Rect> {
    let n = rects.len();
    if n == 0 {
        return Vec::new();
    }
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(parent: &mut [usize], mut x: usize) -> usize {
        while parent[x] != x {
            parent[x] = parent[parent[x]];
            x = parent[x];
        }
        x
    }
    for i in 0..n {
        for j in (i + 1)..n {
            let ri = rects[i];
            let rj = rects[j];
            let dx = (ri.x0.max(rj.x0) - ri.x1.min(rj.x1)).max(0.0);
            let dy = (ri.y0.max(rj.y0) - ri.y1.min(rj.y1)).max(0.0);
            if dx <= gap && dy <= gap {
                let a = find(&mut parent, i);
                let b = find(&mut parent, j);
                if a != b {
                    parent[a] = b;
                }
            }
        }
    }
    let mut order: Vec<usize> = Vec::new();
    let mut groups: HashMap<usize, Rect> = HashMap::new();
    for (i, &rect) in rects.iter().enumerate() {
        let r = find(&mut parent, i);
        if let Some(existing) = groups.get_mut(&r) {
            *existing = existing.union(rect);
        } else {
            order.push(r);
            groups.insert(r, rect);
        }
    }
    order.into_iter().map(|r| groups[&r]).collect()
}

fn is_body_text(rect: Rect, text: &str, page_width: f64) -> bool {
    text.chars().count() >= 40 && rect.width() >= page_width * 0.45
}

#[derive(Clone)]
struct Entry {
    rect: Rect,
    text: String,
    kind: String,
}

fn parse_entries_from_value(arr: &[Value]) -> Vec<Entry> {
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(a) = item.as_array() else {
            continue;
        };
        if a.len() < 3 {
            continue;
        }
        let Some(rect) = parse_rect(&a[0]) else {
            continue;
        };
        let text = a[1].as_str().unwrap_or("").to_owned();
        let kind = a[2].as_str().unwrap_or("").to_owned();
        out.push(Entry { rect, text, kind });
    }
    out
}

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

pub fn dispatch(op: &str, payload: &Value) -> RpcResult<Value> {
    match op {
        "pdf_images_merge_rects" => {
            let rects: Vec<Rect> = payload
                .get("rects")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(parse_rect).collect())
                .unwrap_or_default();
            let gap = payload.get("gap").and_then(Value::as_f64).unwrap_or(25.0);
            let merged = merge_nearby_rects(&rects, gap);
            Ok(Value::Array(
                merged.into_iter().map(|r| json!(r.to_arr())).collect(),
            ))
        }
        "pdf_images_is_body_text" => {
            let rect = payload.get("rect").and_then(parse_rect).unwrap_or(Rect {
                x0: 0.0,
                y0: 0.0,
                x1: 0.0,
                y1: 0.0,
            });
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let pw = payload
                .get("page_width")
                .and_then(Value::as_f64)
                .unwrap_or(0.0);
            Ok(Value::Bool(is_body_text(rect, text, pw)))
        }
        "pdf_images_parse_page_blocks" => {
            let blocks = payload
                .get("blocks")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut entries: Vec<Entry> = Vec::new();
            for b in blocks {
                let Some(rect) = b.get("bbox").and_then(parse_rect) else {
                    continue;
                };
                if rect.x1 <= rect.x0 || rect.y1 <= rect.y0 {
                    continue;
                }
                let btype = b.get("type").and_then(Value::as_i64).unwrap_or(-1);
                if btype == 1 {
                    entries.push(Entry {
                        rect,
                        text: String::new(),
                        kind: "image".to_owned(),
                    });
                } else if btype == 0 {
                    let text = b.get("text").and_then(Value::as_str).unwrap_or("").trim();
                    if text.is_empty() {
                        continue;
                    }
                    let kind = if figure_cap_re().is_match(text) {
                        "figure_cap"
                    } else if table_cap_re().is_match(text) {
                        "table_cap"
                    } else {
                        "text"
                    };
                    entries.push(Entry {
                        rect,
                        text: text.to_owned(),
                        kind: kind.to_owned(),
                    });
                }
            }
            entries.sort_by(|a, b| a.rect.y0.total_cmp(&b.rect.y0));
            let has_any_cap = entries
                .iter()
                .any(|e| e.kind == "figure_cap" || e.kind == "table_cap");
            let has_table_cap = entries.iter().any(|e| e.kind == "table_cap");
            let json_entries: Vec<Value> = entries
                .into_iter()
                .map(|e| json!([e.rect.to_arr(), e.text, e.kind]))
                .collect();
            Ok(json!({
                "entries": json_entries,
                "has_any_cap": has_any_cap,
                "has_table_cap": has_table_cap,
            }))
        }
        "pdf_images_plan_clips" => {
            let pw = payload.get("pw").and_then(Value::as_f64).unwrap_or(0.0);
            let ph = payload.get("ph").and_then(Value::as_f64).unwrap_or(0.0);
            let page_idx = payload.get("page_idx").and_then(Value::as_u64).unwrap_or(0) as usize;
            let total_pages = payload
                .get("total_pages")
                .and_then(Value::as_u64)
                .unwrap_or(0) as usize;
            let max_image_width = payload
                .get("max_image_width")
                .and_then(Value::as_f64)
                .unwrap_or(1800.0);
            let min_dim = payload
                .get("min_dim")
                .and_then(Value::as_f64)
                .unwrap_or(80.0);
            let entries = parse_entries_from_value(
                payload
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let table_bboxes: Vec<Rect> = payload
                .get("table_bboxes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(parse_rect).collect())
                .unwrap_or_default();

            let img_rects: Vec<Rect> = entries
                .iter()
                .filter(|e| e.kind == "image")
                .map(|e| e.rect)
                .collect();
            let merged_imgs = merge_nearby_rects(&img_rects, 25.0);

            let mut plans = Vec::new();
            for (ei, entry) in entries.iter().enumerate() {
                if entry.kind != "figure_cap" && entry.kind != "table_cap" {
                    continue;
                }
                let cap_rect = entry.rect;
                let caption: String = entry
                    .text
                    .split('\n')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .chars()
                    .take(300)
                    .collect();

                let (clip, source) = if entry.kind == "figure_cap" {
                    let clip_bottom = cap_rect.y1 + 5.0;
                    let mut clip_top: Option<f64> = None;
                    let mut clip_x0 = 10.0_f64;
                    let mut clip_x1 = pw - 10.0;
                    let above_imgs: Vec<Rect> = merged_imgs
                        .iter()
                        .copied()
                        .filter(|r| {
                            r.y1 <= cap_rect.y0 + 20.0
                                && r.y0 > cap_rect.y0 - ph * 0.8
                                && ((r.x0 + r.x1) / 2.0 - pw / 2.0).abs() < pw * 0.45
                        })
                        .collect();
                    if !above_imgs.is_empty() {
                        let nearest = above_imgs
                            .iter()
                            .copied()
                            .max_by(|a, b| a.y1.total_cmp(&b.y1))
                            .unwrap();
                        clip_top = Some(nearest.y0 - 5.0);
                        let union_x0 = above_imgs
                            .iter()
                            .map(|r| r.x0)
                            .fold(f64::INFINITY, f64::min)
                            .min(cap_rect.x0);
                        let union_x1 = above_imgs
                            .iter()
                            .map(|r| r.x1)
                            .fold(f64::NEG_INFINITY, f64::max)
                            .max(cap_rect.x1);
                        clip_x0 = 5.0_f64.max(union_x0 - 10.0);
                        clip_x1 = (pw - 5.0).min(union_x1 + 10.0);
                    }
                    let top = match clip_top {
                        Some(t) => t,
                        None => {
                            let mut t = 0.0;
                            for j in (0..ei).rev() {
                                let ej = &entries[j];
                                if ej.kind == "figure_cap"
                                    || ej.kind == "table_cap"
                                    || (ej.kind == "text"
                                        && (section_head_re().is_match(&ej.text)
                                            || is_body_text(ej.rect, &ej.text, pw)))
                                {
                                    t = ej.rect.y1 + 3.0;
                                    break;
                                }
                            }
                            t
                        }
                    };
                    (
                        Rect {
                            x0: clip_x0,
                            y0: 0.0_f64.max(top),
                            x1: clip_x1,
                            y1: ph.min(clip_bottom),
                        },
                        "figure_clip",
                    )
                } else {
                    let mut clip_top = cap_rect.y0 - 5.0;
                    let mut clip_bottom: Option<f64> = None;
                    let mut matching_table: Option<Rect> = None;
                    for &tb in &table_bboxes {
                        if tb.y0 >= cap_rect.y0 - 15.0 && tb.y0 <= cap_rect.y1 + 60.0 {
                            clip_bottom = Some(tb.y1 + 5.0);
                            matching_table = Some(tb);
                            break;
                        }
                    }
                    if matching_table.is_none() {
                        for &tb in &table_bboxes {
                            if tb.y1 <= cap_rect.y0 + 10.0 && tb.y1 >= cap_rect.y0 - 60.0 {
                                clip_top = tb.y0 - 5.0;
                                clip_bottom = Some(cap_rect.y1 + 5.0);
                                matching_table = Some(tb);
                                break;
                            }
                        }
                    }
                    let mut bottom = match clip_bottom {
                        Some(b) => b,
                        None => {
                            let mut b = ph.min(cap_rect.y1 + ph * 0.45);
                            let mut hit_image_below = false;
                            for ej in entries.iter().skip(ei + 1) {
                                if ej.kind == "figure_cap"
                                    || ej.kind == "table_cap"
                                    || (ej.kind == "text"
                                        && (section_head_re().is_match(&ej.text)
                                            || is_body_text(ej.rect, &ej.text, pw)))
                                {
                                    b = ej.rect.y0 - 3.0;
                                    break;
                                }
                                if ej.kind == "image"
                                    && ej.rect.height() > 50.0
                                    && ej.rect.width() > pw * 0.3
                                {
                                    b = ej.rect.y0 - 3.0;
                                    hit_image_below = true;
                                    break;
                                }
                            }
                            let downward_height = b - clip_top;
                            if downward_height < 100.0 || hit_image_below {
                                let mut up_top: Option<f64> = None;
                                for j in (0..ei).rev() {
                                    let ej = &entries[j];
                                    if ej.kind == "figure_cap"
                                        || ej.kind == "table_cap"
                                        || (ej.kind == "text"
                                            && section_head_re().is_match(&ej.text))
                                    {
                                        up_top = Some(ej.rect.y1 + 3.0);
                                        break;
                                    }
                                    if ej.kind == "image"
                                        && ej.rect.height() > 50.0
                                        && ej.rect.width() > pw * 0.3
                                    {
                                        up_top = Some(ej.rect.y0 - 5.0);
                                        break;
                                    }
                                }
                                let ut =
                                    up_top.unwrap_or_else(|| 0.0_f64.max(cap_rect.y0 - ph * 0.5));
                                let upward_height = cap_rect.y1 + 5.0 - ut;
                                if hit_image_below || upward_height > downward_height {
                                    clip_top = ut;
                                    b = cap_rect.y1 + 5.0;
                                }
                            }
                            b
                        }
                    };
                    let mut clip_x0 = 10.0_f64;
                    let mut clip_x1 = pw - 10.0;
                    if let Some(mt) = matching_table {
                        let union_x0 = mt.x0.min(cap_rect.x0);
                        let union_x1 = mt.x1.max(cap_rect.x1);
                        clip_x0 = 5.0_f64.max(union_x0 - 10.0);
                        clip_x1 = (pw - 5.0).min(union_x1 + 10.0);
                    }
                    bottom = ph.min(bottom);
                    (
                        Rect {
                            x0: clip_x0,
                            y0: 0.0_f64.max(clip_top),
                            x1: clip_x1,
                            y1: bottom,
                        },
                        "table_clip",
                    )
                };

                if clip.height() < min_dim || clip.width() < 100.0 || clip.height() > ph * 0.92 {
                    continue;
                }
                let pad = 8.0;
                let padded = Rect {
                    x0: 0.0_f64.max(clip.x0 - pad),
                    y0: 0.0_f64.max(clip.y0 - pad),
                    x1: pw.min(clip.x1 + pad),
                    y1: ph.min(clip.y1 + pad),
                };
                let zoom = 1.0_f64.max(max_image_width / padded.width());
                let check_continuation = entry.kind == "table_cap"
                    && page_idx + 1 < total_pages
                    && padded.y1 >= ph - 30.0;
                plans.push(json!({
                    "clip": padded.to_arr(),
                    "rounded_bbox": [
                        round2(padded.x0),
                        round2(padded.y0),
                        round2(padded.x1),
                        round2(padded.y1),
                    ],
                    "zoom": zoom,
                    "source": source,
                    "caption": caption,
                    "check_continuation": check_continuation,
                }));
            }
            Ok(Value::Array(plans))
        }
        "pdf_images_check_continuation_top" => {
            let entries = parse_entries_from_value(
                payload
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let top_text = entries
                .iter()
                .find(|e| matches!(e.kind.as_str(), "text" | "figure_cap" | "table_cap"));
            let ok = match top_text {
                None => false,
                Some(e) => {
                    e.kind == "text" && !section_head_re().is_match(&e.text) && e.rect.y0 <= 100.0
                }
            };
            Ok(Value::Bool(ok))
        }
        "pdf_images_plan_continuation" => {
            let npw = payload.get("npw").and_then(Value::as_f64).unwrap_or(0.0);
            let nph = payload.get("nph").and_then(Value::as_f64).unwrap_or(0.0);
            let Some(base_clip) = payload.get("base_clip").and_then(parse_rect) else {
                return Ok(Value::Null);
            };
            let base_w = payload.get("base_w").and_then(Value::as_f64).unwrap_or(0.0);
            let min_h = payload
                .get("min_continuation_height")
                .and_then(Value::as_f64)
                .unwrap_or(40.0);
            let entries = parse_entries_from_value(
                payload
                    .get("entries")
                    .and_then(Value::as_array)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]),
            );
            let table_bboxes: Vec<Rect> = payload
                .get("table_bboxes")
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(parse_rect).collect())
                .unwrap_or_default();

            let mut end_y: Option<f64> = None;
            for tb in table_bboxes {
                if tb.y0 < 80.0 && tb.y1 > 40.0 {
                    end_y = Some(tb.y1 + 5.0);
                    break;
                }
            }
            if end_y.is_none() {
                for e in &entries {
                    if e.rect.y0 < 40.0 {
                        continue;
                    }
                    if e.kind == "text"
                        && (section_head_re().is_match(&e.text)
                            || is_body_text(e.rect, &e.text, npw))
                    {
                        end_y = Some(e.rect.y0 - 3.0);
                        break;
                    }
                    if e.kind == "figure_cap" || e.kind == "table_cap" {
                        end_y = Some(e.rect.y0 - 3.0);
                        break;
                    }
                }
            }
            let ey = end_y.unwrap_or(nph - 5.0);
            if ey < min_h {
                return Ok(Value::Null);
            }
            let cont_clip = Rect {
                x0: 0.0_f64.max(base_clip.x0),
                y0: 5.0,
                x1: npw.min(base_clip.x1),
                y1: nph.min(ey),
            };
            if cont_clip.height() < min_h || cont_clip.width() < 100.0 {
                return Ok(Value::Null);
            }
            let zoom = 1.0_f64.max(base_w / cont_clip.width());
            Ok(json!({
                "clip": cont_clip.to_arr(),
                "zoom": zoom,
            }))
        }
        _ => Err(RpcError::value_error(format!(
            "unknown pdf_images op: {op}"
        ))),
    }
}
