//! Born-digital PDF fidelity gate (reproduction & translation modes) and PDF translation
//! block classification / manifest evidence / summary helpers.
//!
//! Replaces pure-domain logic from:
//! - `lib/paper/builds/pdf_fidelity.py` (all geometry, column detection, matching, checks,
//!   manifest verification, failure reporting, and gate orchestration)
//! - `lib/paper/builds/pdf_translation.py` (block outcome classification, manifest status,
//!   outcome summaries, prompt source extraction, per-page evidence building)

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde_json::{json, Map, Value};

use crate::error::{PaperError, PaperResult};

pub const REPORT_SCHEMA: &str = "tofu.pdf-fidelity/v1";

pub const MODES: &[&str] = &["reproduction", "translation"];

pub const CHECK_NAMES: &[&str] = &[
    "page_count",
    "page_size",
    "columns",
    "reading_order",
    "block_bbox_iou",
    "figure_table_bbox_exact",
    "text_presence",
    "font_family",
    "reserved_regions",
];

pub const TRANSLATION_CHECK_NAMES: &[&str] = &[
    "page_count",
    "page_size",
    "columns",
    "reading_order",
    "figure_table_bbox_exact",
    "non_translated_bbox",
    "translated_block_placement",
    "target_presence",
    "refused_text_present",
    "translation_manifest",
    "font_family",
];

const TRANSLATION_STATUSES: &[&str] = &["translated", "preserved", "refused", "fixed"];

pub fn default_tolerances() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("block_iou".into(), json!(0.85));
    m.insert("figure_table_iou".into(), json!(0.999));
    m.insert("page_size_pt".into(), json!(0.01));
    m.insert("overlap_ratio".into(), json!(0.02));
    m.insert("reserved_overlap_pt2".into(), json!(1.0));
    m.insert("column_gutter_min_pt".into(), json!(8.0));
    m.insert("column_gutter_page_fraction".into(), json!(0.012));
    m
}

pub fn default_translation_tolerances() -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("column_band_pt".into(), json!(1.0));
    m
}

pub fn fidelity_constants() -> Value {
    json!({
        "report_schema": REPORT_SCHEMA,
        "modes": MODES,
        "tolerances": Value::Object(default_tolerances()),
        "translation_tolerances": Value::Object(default_translation_tolerances()),
        "check_names": CHECK_NAMES,
        "translation_check_names": TRANSLATION_CHECK_NAMES,
        "translation_statuses": TRANSLATION_STATUSES,
        "gate_mode": "translation",
        "default_declared_fonts": {
            "latin": ["DejaVu Sans", "DejaVu Serif", "DejaVu Sans Mono", "Lato"],
            "cjk": ["Noto Sans SC", "DejaVu Sans"],
        },
    })
}

pub fn pdf_fidelity_constants() -> Value {
    fidelity_constants()
}

fn cjk_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"[\u{3040}-\u{30ff}\u{3400}-\u{4dbf}\u{4e00}-\u{9fff}\u{f900}-\u{faff}\u{ac00}-\u{d7af}]")
            .unwrap()
    })
}

fn subset_prefix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Z]{6}\+").unwrap())
}

fn style_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[-_, ](bold|italic|oblique|light|medium|semibold|demibold|black|regular|roman|book|thin|extrabold|extralight)$")
            .unwrap()
    })
}

fn family_key_strip_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[\s_-]+").unwrap())
}

fn round_digits(val: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    let scaled = val * factor;
    let floor = scaled.floor();
    let diff = scaled - floor;
    let rounded = if (diff - 0.5).abs() < 1e-12 {
        if (floor as i64) % 2 == 0 {
            floor
        } else {
            floor + 1.0
        }
    } else {
        scaled.round()
    };
    rounded / factor
}

pub fn norm_text(text: &str) -> String {
    text.replace('\u{00ad}', "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn font_family(font: &str) -> String {
    let without_subset = subset_prefix_re().replace(font, "");
    let mut fam = without_subset
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_string();
    while style_suffix_re().is_match(&fam) {
        fam = style_suffix_re().replace(&fam, "").trim().to_string();
    }
    fam
}

pub fn font_family_key(font: &str) -> String {
    let fam = font_family(font);
    family_key_strip_re().replace_all(&fam, "").to_lowercase()
}

pub type BBox = [f64; 4];

pub fn area(bbox: BBox) -> f64 {
    (bbox[2] - bbox[0]).max(0.0) * (bbox[3] - bbox[1]).max(0.0)
}

pub fn intersection_area(a: BBox, b: BBox) -> f64 {
    let iw = (a[2].min(b[2]) - a[0].max(b[0])).max(0.0);
    let ih = (a[3].min(b[3]) - a[1].max(b[1])).max(0.0);
    iw * ih
}

pub fn iou(a: BBox, b: BBox) -> f64 {
    let inter = intersection_area(a, b);
    if inter <= 0.0 {
        return 0.0;
    }
    let union = area(a) + area(b) - inter;
    if union > 0.0 {
        inter / union
    } else {
        0.0
    }
}

#[derive(Debug, Clone)]
pub struct PageLine {
    pub bbox: BBox,
    pub size: f64,
}

#[derive(Debug, Clone)]
pub struct PageBlock {
    pub role: String,
    pub bbox: BBox,
    pub text: String,
    pub latin_fonts: BTreeSet<String>,
    pub cjk_fonts: BTreeSet<String>,
    pub lines: Vec<PageLine>,
}

fn parse_bbox(val: &Value) -> Option<BBox> {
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

fn parse_page_blocks_from_value(page_val: &Value) -> Vec<PageBlock> {
    let Some(obj) = page_val.as_object() else {
        return Vec::new();
    };

    // If caller supplied pre-normalized `blocks`, parse directly.
    if let Some(arr) = obj.get("blocks").and_then(Value::as_array) {
        let mut blocks = Vec::with_capacity(arr.len());
        for b in arr {
            let Some(bo) = b.as_object() else {
                continue;
            };
            let role = bo
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_string();
            let bbox = bo.get("bbox").and_then(parse_bbox).unwrap_or([0.0; 4]);
            let text = bo
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let mut latin_fonts = BTreeSet::new();
            let mut cjk_fonts = BTreeSet::new();
            if let Some(fo) = bo.get("fonts").and_then(Value::as_object) {
                if let Some(la) = fo.get("latin").and_then(Value::as_array) {
                    for f in la {
                        if let Some(s) = f.as_str() {
                            latin_fonts.insert(s.to_string());
                        }
                    }
                }
                if let Some(ca) = fo.get("cjk").and_then(Value::as_array) {
                    for f in ca {
                        if let Some(s) = f.as_str() {
                            cjk_fonts.insert(s.to_string());
                        }
                    }
                }
            }
            let mut lines = Vec::new();
            if let Some(la) = bo.get("lines").and_then(Value::as_array) {
                for l in la {
                    if let Some(lo) = l.as_object() {
                        if let Some(lb) = lo.get("bbox").and_then(parse_bbox) {
                            let sz = lo.get("size").and_then(Value::as_f64).unwrap_or(0.0);
                            lines.push(PageLine { bbox: lb, size: sz });
                        }
                    }
                }
            }
            blocks.push(PageBlock {
                role,
                bbox,
                text,
                latin_fonts,
                cjk_fonts,
                lines,
            });
        }
        return blocks;
    }

    // Raw PyMuPDF extraction shape: `{raw_blocks, raw_tables}`
    let mut tables: Vec<(BBox, String)> = Vec::new();
    if let Some(raw_tables) = obj.get("raw_tables").and_then(Value::as_array) {
        for t in raw_tables {
            if let Some(to) = t.as_object() {
                if let Some(tb) = to.get("bbox").and_then(parse_bbox) {
                    let raw_text = to.get("text").and_then(Value::as_str).unwrap_or("");
                    tables.push((tb, norm_text(raw_text)));
                }
            }
        }
    }

    let mut blocks: Vec<PageBlock> = Vec::new();
    if let Some(raw_blocks) = obj.get("raw_blocks").and_then(Value::as_array) {
        for raw in raw_blocks {
            let Some(ro) = raw.as_object() else {
                continue;
            };
            let Some(bbox) = ro.get("bbox").and_then(parse_bbox) else {
                continue;
            };
            if ro.get("type").and_then(Value::as_i64) == Some(1) {
                blocks.push(PageBlock {
                    role: "figure".to_string(),
                    bbox,
                    text: String::new(),
                    latin_fonts: BTreeSet::new(),
                    cjk_fonts: BTreeSet::new(),
                    lines: Vec::new(),
                });
                continue;
            }
            let mut text = String::new();
            let mut latin_fonts = BTreeSet::new();
            let mut cjk_fonts = BTreeSet::new();
            let mut lines = Vec::new();
            if let Some(raw_lines) = ro.get("lines").and_then(Value::as_array) {
                for line in raw_lines {
                    let Some(lo) = line.as_object() else {
                        continue;
                    };
                    let spans = lo
                        .get("spans")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or(&[]);
                    let mut max_size: f64 = 0.0;
                    for span in spans {
                        let Some(so) = span.as_object() else {
                            continue;
                        };
                        let span_text = so.get("text").and_then(Value::as_str).unwrap_or("");
                        text.push_str(span_text);
                        if !span_text.trim().is_empty() {
                            let fam =
                                font_family(so.get("font").and_then(Value::as_str).unwrap_or(""));
                            if cjk_re().is_match(span_text) {
                                cjk_fonts.insert(fam);
                            } else {
                                latin_fonts.insert(fam);
                            }
                        }
                        let sz = so.get("size").and_then(Value::as_f64).unwrap_or(0.0);
                        if sz > max_size {
                            max_size = sz;
                        }
                    }
                    if !spans.is_empty() {
                        if let Some(lb) = lo.get("bbox").and_then(parse_bbox) {
                            lines.push(PageLine {
                                bbox: lb,
                                size: max_size,
                            });
                        }
                    }
                }
            }
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            let b_area = area(bbox);
            let inside_table = b_area > 0.0
                && tables
                    .iter()
                    .any(|(rect, _)| intersection_area(bbox, *rect) >= 0.5 * b_area);
            if inside_table {
                continue;
            }
            blocks.push(PageBlock {
                role: "text".to_string(),
                bbox,
                text: trimmed,
                latin_fonts,
                cjk_fonts,
                lines,
            });
        }
    }
    for (rect, text) in tables {
        blocks.push(PageBlock {
            role: "table".to_string(),
            bbox: rect,
            text,
            latin_fonts: BTreeSet::new(),
            cjk_fonts: BTreeSet::new(),
            lines: Vec::new(),
        });
    }
    blocks.sort_by(|a, b| {
        a.bbox[1]
            .total_cmp(&b.bbox[1])
            .then_with(|| a.bbox[0].total_cmp(&b.bbox[0]))
    });
    blocks
}

fn tol_f64(tolerances: &Map<String, Value>, key: &str, fallback: f64) -> f64 {
    tolerances
        .get(key)
        .and_then(Value::as_f64)
        .unwrap_or(fallback)
}

fn gutter(page_width: f64, tolerances: &Map<String, Value>) -> f64 {
    let min_pt = tol_f64(tolerances, "column_gutter_min_pt", 8.0);
    let frac = tol_f64(tolerances, "column_gutter_page_fraction", 0.012);
    min_pt.max(page_width * frac)
}

pub fn column_bands(
    blocks: &[PageBlock],
    page_width: f64,
    tolerances: &Map<String, Value>,
) -> Vec<(f64, f64)> {
    let lines: Vec<&PageLine> = blocks
        .iter()
        .filter(|b| b.role == "text")
        .flat_map(|b| b.lines.iter())
        .collect();
    if lines.is_empty() {
        return vec![(0.0, page_width)];
    }
    let mut sizes: Vec<f64> = lines.iter().map(|l| l.size).filter(|&s| s > 0.0).collect();
    sizes.sort_by(f64::total_cmp);
    let median = if sizes.is_empty() {
        0.0
    } else {
        sizes[sizes.len() / 2]
    };

    let mut intervals: Vec<(f64, f64)> = Vec::new();
    for line in &lines {
        let x0 = line.bbox[0];
        let x1 = line.bbox[2];
        let width = x1 - x0;
        if width < 2.0 || width > page_width * 0.60 {
            continue;
        }
        if median > 0.0 && line.size > median * 1.15 {
            continue;
        }
        intervals.push((x0, x1));
    }
    if intervals.is_empty() {
        return vec![(0.0, page_width)];
    }
    intervals.sort_by(|a, b| a.0.total_cmp(&b.0).then_with(|| a.1.total_cmp(&b.1)));
    let gap = gutter(page_width, tolerances);
    let mut bands: Vec<(f64, f64)> = vec![intervals[0]];
    for (x0, x1) in intervals.into_iter().skip(1) {
        let last = bands.last_mut().unwrap();
        if x0 - last.1 <= gap {
            if x1 > last.1 {
                last.1 = x1;
            }
        } else {
            bands.push((x0, x1));
        }
    }
    bands
}

pub fn band_index(x0: f64, bands: &[(f64, f64)]) -> usize {
    let mut best = 0usize;
    let mut best_distance = f64::INFINITY;
    for (idx, &(start, end)) in bands.iter().enumerate() {
        let dist = if start <= x0 && x0 <= end {
            0.0
        } else {
            (x0 - start).abs().min((x0 - end).abs())
        };
        if dist < best_distance {
            best = idx;
            best_distance = dist;
        }
    }
    best
}

fn block_signature(block: &PageBlock) -> String {
    let text = norm_text(&block.text);
    if text.is_empty() {
        "figure".to_string()
    } else {
        format!("{}:{text}", block.role)
    }
}

fn ordered_signatures(blocks: &[PageBlock], bands: &[(f64, f64)]) -> Vec<String> {
    let mut indices: Vec<usize> = (0..blocks.len()).collect();
    indices.sort_by(|&a, &b| {
        band_index(blocks[a].bbox[0], bands)
            .cmp(&band_index(blocks[b].bbox[0], bands))
            .then_with(|| blocks[a].bbox[1].total_cmp(&blocks[b].bbox[1]))
            .then_with(|| blocks[a].bbox[0].total_cmp(&blocks[b].bbox[0]))
    });
    indices
        .into_iter()
        .map(|i| block_signature(&blocks[i]))
        .collect()
}

#[derive(Debug, Clone)]
struct MatchedPair {
    source: usize,
    rendered: usize,
    iou: f64,
}

fn match_blocks(source: &[PageBlock], rendered: &[PageBlock]) -> Vec<MatchedPair> {
    let mut unused: BTreeSet<usize> = (0..rendered.len()).collect();
    let mut pairs = Vec::new();
    for (s_idx, s_block) in source.iter().enumerate() {
        let mut best: Option<(usize, f64)> = None;
        for &r_idx in &unused {
            if rendered[r_idx].role != s_block.role {
                continue;
            }
            let sc = iou(s_block.bbox, rendered[r_idx].bbox);
            if best.is_none_or(|(_, bsc)| sc > bsc) {
                best = Some((r_idx, sc));
            }
        }
        if let Some((r_idx, score)) = best {
            if score <= 0.05 {
                continue;
            }
            unused.remove(&r_idx);
            pairs.push(MatchedPair {
                source: s_idx,
                rendered: r_idx,
                iou: round_digits(score, 6),
            });
        }
    }
    pairs
}

fn counter_filter(sequence: &[String], limit: &HashMap<String, usize>) -> Vec<String> {
    let mut remaining = limit.clone();
    let mut kept = Vec::new();
    for key in sequence {
        if let Some(count) = remaining.get_mut(key) {
            if *count > 0 {
                kept.push(key.clone());
                *count -= 1;
            }
        }
    }
    kept
}

fn check_page_size(sw: f64, sh: f64, rw: f64, rh: f64, tolerances: &Map<String, Value>) -> Value {
    let tol = tol_f64(tolerances, "page_size_pt", 0.01);
    let ok = (sw - rw).abs() <= tol && (sh - rh).abs() <= tol;
    json!({
        "ok": ok,
        "source": {"width": round_digits(sw, 3), "height": round_digits(sh, 3)},
        "rendered": {"width": round_digits(rw, 3), "height": round_digits(rh, 3)},
    })
}

fn check_columns(
    source: &[PageBlock],
    rendered: &[PageBlock],
    page_width: f64,
    tolerances: &Map<String, Value>,
) -> Value {
    let sb = column_bands(source, page_width, tolerances);
    let rb = column_bands(rendered, page_width, tolerances);
    let fmt_bands = |bs: &[(f64, f64)]| -> Vec<Value> {
        bs.iter()
            .map(|&(a, b)| json!([round_digits(a, 2), round_digits(b, 2)]))
            .collect()
    };
    json!({
        "ok": sb.len() == rb.len(),
        "source": sb.len(),
        "rendered": rb.len(),
        "source_bands": fmt_bands(&sb),
        "rendered_bands": fmt_bands(&rb),
    })
}

fn check_reading_order(
    source: &[PageBlock],
    rendered: &[PageBlock],
    page_width: f64,
    tolerances: &Map<String, Value>,
) -> Value {
    let bands = column_bands(source, page_width, tolerances);
    let source_order = ordered_signatures(source, &bands);
    let rendered_order = ordered_signatures(rendered, &bands);
    let mut sc: HashMap<String, usize> = HashMap::new();
    let mut rc: HashMap<String, usize> = HashMap::new();
    for k in &source_order {
        *sc.entry(k.clone()).or_insert(0) += 1;
    }
    for k in &rendered_order {
        *rc.entry(k.clone()).or_insert(0) += 1;
    }
    let mut common: HashMap<String, usize> = HashMap::new();
    for k in sc.keys().chain(rc.keys()) {
        let a = sc.get(k).copied().unwrap_or(0);
        let b = rc.get(k).copied().unwrap_or(0);
        common.insert(k.clone(), a.min(b));
    }
    let expected = counter_filter(&source_order, &common);
    let actual = counter_filter(&rendered_order, &common);
    json!({
        "ok": expected == actual,
        "source": expected,
        "rendered": actual,
    })
}

fn check_bbox_iou(
    source: &[PageBlock],
    pairs: &[MatchedPair],
    tolerances: &Map<String, Value>,
) -> Value {
    let tol = tol_f64(tolerances, "block_iou", 0.85);
    let mut rows = Vec::with_capacity(pairs.len());
    let mut matched = HashSet::new();
    let mut all_ok = true;
    for p in pairs {
        let ok = p.iou >= tol;
        if !ok {
            all_ok = false;
        }
        matched.insert(p.source);
        rows.push(json!({
            "source": p.source,
            "rendered": p.rendered,
            "role": source[p.source].role,
            "iou": p.iou,
            "ok": ok,
        }));
    }
    let missing: Vec<usize> = (0..source.len()).filter(|i| !matched.contains(i)).collect();
    json!({
        "ok": all_ok,
        "blocks": rows,
        "unmatched_source_blocks": missing,
        "note": "unmatched blocks are owned by text_presence, not IoU",
    })
}

fn check_figure_table_exact(
    source: &[PageBlock],
    pairs: &[MatchedPair],
    tolerances: &Map<String, Value>,
) -> Value {
    let tol = tol_f64(tolerances, "figure_table_iou", 0.999);
    let by_source: HashMap<usize, &MatchedPair> = pairs.iter().map(|p| (p.source, p)).collect();
    let mut rows = Vec::new();
    let mut all_ok = true;
    for (idx, block) in source.iter().enumerate() {
        if block.role != "figure" && block.role != "table" {
            continue;
        }
        let pair = by_source.get(&idx).copied();
        let score = pair.map(|p| p.iou).unwrap_or(0.0);
        let ok = pair.is_some() && score >= tol;
        if !ok {
            all_ok = false;
        }
        rows.push(json!({
            "source": idx,
            "role": block.role,
            "iou": score,
            "ok": ok,
        }));
    }
    json!({"ok": all_ok, "blocks": rows})
}

fn check_text_presence(source: &[PageBlock], rendered: &[PageBlock]) -> Value {
    let mut available: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, block) in rendered.iter().enumerate() {
        let text = norm_text(&block.text);
        if !text.is_empty() {
            available.entry(text).or_default().push(idx);
        }
    }
    let mut used: HashSet<usize> = HashSet::new();
    let mut missing = Vec::new();
    for (idx, block) in source.iter().enumerate() {
        let text = norm_text(&block.text);
        if text.is_empty() {
            continue;
        }
        let found = available
            .get(&text)
            .and_then(|cands| cands.iter().copied().find(|c| !used.contains(c)));
        match found {
            None => {
                let snippet: String = text.chars().take(120).collect();
                missing.push(json!({
                    "source": idx,
                    "role": block.role,
                    "text": snippet,
                }));
            }
            Some(c) => {
                used.insert(c);
            }
        }
    }
    json!({"ok": missing.is_empty(), "missing": missing})
}

fn check_font_family(
    source: &[PageBlock],
    rendered: &[PageBlock],
    pairs: &[MatchedPair],
    declared: Option<&Value>,
) -> Value {
    let mut used_latin: BTreeSet<String> = BTreeSet::new();
    let mut used_cjk: BTreeSet<String> = BTreeSet::new();
    for block in rendered {
        if block.role != "text" {
            continue;
        }
        used_latin.extend(block.latin_fonts.iter().cloned());
        used_cjk.extend(block.cjk_fonts.iter().cloned());
    }

    let mut undeclared: Vec<Value> = Vec::new();
    let declared_obj = declared.and_then(Value::as_object);
    if let Some(dec) = declared_obj {
        for (script, used_set) in [("latin", &used_latin), ("cjk", &used_cjk)] {
            let mut allowed: BTreeSet<String> = BTreeSet::new();
            if let Some(arr) = dec.get(script).and_then(Value::as_array) {
                for v in arr {
                    if let Some(s) = v.as_str() {
                        allowed.insert(s.to_string());
                    }
                }
            }
            let allowed_keys: HashSet<String> =
                allowed.iter().map(|f| font_family_key(f)).collect();
            let allowed_vec: Vec<String> = allowed.into_iter().collect();
            for fam in used_set {
                if !allowed_keys.contains(&font_family_key(fam)) {
                    undeclared.push(json!({
                        "script": script,
                        "family": fam,
                        "allowed": allowed_vec,
                    }));
                }
            }
        }
    }

    let mut map_latin: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut map_cjk: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let by_source: HashMap<usize, &MatchedPair> = pairs.iter().map(|p| (p.source, p)).collect();
    for (idx, block) in source.iter().enumerate() {
        let Some(pair) = by_source.get(&idx) else {
            continue;
        };
        if block.role != "text" {
            continue;
        }
        let rblock = &rendered[pair.rendered];
        for fam in &block.latin_fonts {
            let bucket = map_latin.entry(fam.clone()).or_default();
            for target in &rblock.latin_fonts {
                if !bucket.contains(target) {
                    bucket.push(target.clone());
                }
            }
        }
        for fam in &block.cjk_fonts {
            let bucket = map_cjk.entry(fam.clone()).or_default();
            for target in &rblock.cjk_fonts {
                if !bucket.contains(target) {
                    bucket.push(target.clone());
                }
            }
        }
    }

    let declared_val = declared.cloned().unwrap_or(Value::Null);
    let mut inconsistent: Vec<Value> = Vec::new();
    for (script, mapping) in [("latin", &map_latin), ("cjk", &map_cjk)] {
        for (fam, targets) in mapping {
            if targets.len() > 1 {
                inconsistent.push(json!({
                    "script": script,
                    "source_family": fam,
                    "rendered_families": targets,
                    "declared": declared_val,
                }));
            }
        }
    }

    let sort_map = |m: BTreeMap<String, Vec<String>>| -> Map<String, Value> {
        let mut out = Map::new();
        for (k, mut v) in m {
            v.sort();
            out.insert(k, json!(v));
        }
        out
    };

    json!({
        "ok": undeclared.is_empty() && inconsistent.is_empty(),
        "declared": declared_val,
        "used": {
            "latin": used_latin.into_iter().collect::<Vec<_>>(),
            "cjk": used_cjk.into_iter().collect::<Vec<_>>(),
        },
        "undeclared": undeclared,
        "mapping": {
            "latin": Value::Object(sort_map(map_latin)),
            "cjk": Value::Object(sort_map(map_cjk)),
        },
        "inconsistent": inconsistent,
    })
}

fn check_reserved_regions(rendered: &[PageBlock], tolerances: &Map<String, Value>) -> Value {
    let res_tol = tol_f64(tolerances, "reserved_overlap_pt2", 1.0);
    let ov_ratio = tol_f64(tolerances, "overlap_ratio", 0.02);
    let mut overlaps = Vec::new();
    for first in 0..rendered.len() {
        for second in (first + 1)..rendered.len() {
            let a = &rendered[first];
            let b = &rendered[second];
            let inter = intersection_area(a.bbox, b.bbox);
            if inter <= 0.0 {
                continue;
            }
            let reserved = matches!(a.role.as_str(), "figure" | "table")
                || matches!(b.role.as_str(), "figure" | "table");
            let bad = if reserved {
                inter > res_tol
            } else {
                let smaller = area(a.bbox).min(area(b.bbox));
                smaller > 0.0 && inter > ov_ratio * smaller
            };
            if bad {
                overlaps.push(json!({
                    "first": first,
                    "second": second,
                    "roles": [a.role, b.role],
                    "area": round_digits(inter, 3),
                }));
            }
        }
    }
    json!({"ok": overlaps.is_empty(), "overlaps": overlaps})
}

// ── Translation mode checks ───────────────────────────────────────────────

fn manifest_pages(translation: Option<&Value>) -> PaperResult<Option<HashMap<i64, Vec<Value>>>> {
    let Some(tr) = translation else {
        return Ok(None);
    };
    if tr.is_null() {
        return Ok(None);
    }
    let raw_pages = if let Some(obj) = tr.as_object() {
        obj.get("pages")
    } else {
        Some(tr)
    };
    let Some(arr) = raw_pages.and_then(Value::as_array) else {
        return Err(PaperError::value_error(
            "translation manifest must be a list of pages",
        ));
    };
    let mut pages: HashMap<i64, Vec<Value>> = HashMap::new();
    for (index, page) in arr.iter().enumerate() {
        let Some(po) = page.as_object() else {
            return Err(PaperError::value_error(format!(
                "translation manifest page {index} is not an object"
            )));
        };
        let number = po
            .get("page")
            .and_then(Value::as_i64)
            .unwrap_or((index + 1) as i64);
        let blocks = match po.get("blocks") {
            None | Some(Value::Null) => Vec::new(),
            Some(Value::Array(bs)) => bs.clone(),
            Some(_) => {
                return Err(PaperError::value_error(format!(
                    "translation manifest page {number} blocks must be a list"
                )));
            }
        };
        pages.insert(number, blocks);
    }
    Ok(Some(pages))
}

fn entry_bbox(entry: &Value) -> PaperResult<BBox> {
    let obj = entry.as_object().ok_or_else(|| {
        PaperError::value_error(format!(
            "translation manifest block has no source bbox: {entry}"
        ))
    })?;
    let raw = obj
        .get("source_bbox")
        .filter(|v| !v.is_null())
        .or_else(|| obj.get("bbox").filter(|v| !v.is_null()));
    raw.and_then(parse_bbox).ok_or_else(|| {
        PaperError::value_error(format!(
            "translation manifest block has no source bbox: {entry}"
        ))
    })
}

fn entry_status(entry: &Value) -> PaperResult<String> {
    let status = entry
        .as_object()
        .and_then(|o| o.get("status"))
        .and_then(Value::as_str);
    match status {
        Some(s) if TRANSLATION_STATUSES.contains(&s) => Ok(s.to_string()),
        _ => Err(PaperError::value_error(format!(
            "translation manifest status is invalid: {entry}"
        ))),
    }
}

fn match_manifest(
    source: &[PageBlock],
    entries: &[Value],
    tolerances: &Map<String, Value>,
) -> PaperResult<(HashMap<usize, usize>, Vec<usize>)> {
    let block_iou_tol = tol_f64(tolerances, "block_iou", 0.85);
    let mut unused: BTreeSet<usize> = (0..entries.len()).collect();
    let mut mapping: HashMap<usize, usize> = HashMap::new();

    for (idx, block) in source.iter().enumerate() {
        let mut best: Option<(f64, usize)> = None;
        for &cand in &unused {
            let entry = &entries[cand];
            let status = entry_status(entry)?;
            let is_fixed_role = matches!(block.role.as_str(), "figure" | "table");
            if is_fixed_role {
                if status != "fixed" {
                    continue;
                }
            } else if status == "fixed" {
                continue;
            }
            let eb = entry_bbox(entry)?;
            let score_iou = iou(block.bbox, eb);
            let declared_text = entry
                .as_object()
                .and_then(|o| o.get("source_text"))
                .and_then(Value::as_str);
            let text_match = block.role == "text"
                && declared_text
                    .map(|dt| norm_text(dt) == norm_text(&block.text))
                    .unwrap_or(false);
            if !text_match && score_iou < block_iou_tol {
                continue;
            }
            let score = (if text_match { 2.0 } else { 0.0 }) + score_iou;
            if best.is_none_or(|(bscore, _)| score > bscore) {
                best = Some((score, cand));
            }
        }
        if let Some((_, cand)) = best {
            mapping.insert(idx, cand);
            unused.remove(&cand);
        }
    }

    Ok((mapping, unused.into_iter().collect()))
}

type TranslationStatusesResult<'a> = (Vec<String>, Value, Vec<Option<&'a Value>>);

fn translation_statuses<'a>(
    source: &[PageBlock],
    rendered: &[PageBlock],
    entries: Option<&'a [Value]>,
    tolerances: &Map<String, Value>,
) -> PaperResult<TranslationStatusesResult<'a>> {
    let rendered_text: HashSet<String> = rendered
        .iter()
        .filter(|b| b.role == "text")
        .map(|b| norm_text(&b.text))
        .collect();

    let Some(entries) = entries else {
        let mut statuses = Vec::with_capacity(source.len());
        for block in source {
            if matches!(block.role.as_str(), "figure" | "table") {
                statuses.push("fixed".to_string());
            } else if rendered_text.contains(&norm_text(&block.text)) {
                statuses.push("preserved".to_string());
            } else {
                statuses.push("translated".to_string());
            }
        }
        let detail = json!({
            "ok": true,
            "declared": false,
            "source_blocks": source.len(),
            "note": "no manifest; status inferred from source text presence in the rendered page",
        });
        return Ok((statuses, detail, vec![None; source.len()]));
    };

    let (mapping, unused_indices) = match_manifest(source, entries, tolerances)?;
    let mut statuses = Vec::with_capacity(source.len());
    let mut inferred = Vec::new();
    let mut aligned: Vec<Option<&'a Value>> = Vec::with_capacity(source.len());

    for (idx, block) in source.iter().enumerate() {
        if let Some(&cand) = mapping.get(&idx) {
            aligned.push(Some(&entries[cand]));
            statuses.push(entry_status(&entries[cand])?);
            continue;
        }
        aligned.push(None);
        inferred.push(idx);
        if matches!(block.role.as_str(), "figure" | "table") {
            statuses.push("fixed".to_string());
        } else if rendered_text.contains(&norm_text(&block.text)) {
            statuses.push("preserved".to_string());
        } else {
            statuses.push("translated".to_string());
        }
    }

    let unmatched: Vec<Value> = inferred
        .iter()
        .map(|&idx| {
            let snippet: String = norm_text(&source[idx].text).chars().take(120).collect();
            json!({
                "source": idx,
                "role": source[idx].role,
                "text": snippet,
            })
        })
        .collect();
    let mut unused: Vec<Value> = Vec::with_capacity(unused_indices.len());
    for &u_idx in &unused_indices {
        unused.push(json!({
            "entry": u_idx,
            "status": entry_status(&entries[u_idx])?,
        }));
    }

    let detail = json!({
        "ok": unmatched.is_empty() && unused.is_empty(),
        "declared": true,
        "source_blocks": source.len(),
        "manifest_blocks": entries.len(),
        "unmatched_source_blocks": unmatched,
        "unused_manifest_blocks": unused,
    });
    Ok((statuses, detail, aligned))
}

fn match_translation_targets(
    source: &[PageBlock],
    rendered: &[PageBlock],
    statuses: &[String],
    source_bands: &[(f64, f64)],
    rendered_bands: &[(f64, f64)],
) -> HashMap<usize, usize> {
    let mut used: HashSet<usize> = HashSet::new();
    let mut pairs: HashMap<usize, usize> = HashMap::new();

    // 1. preserved / refused by exact normalized text (break ties by IoU)
    for (idx, block) in source.iter().enumerate() {
        if statuses[idx] != "preserved" && statuses[idx] != "refused" {
            continue;
        }
        let text = norm_text(&block.text);
        let mut best: Option<(usize, f64)> = None;
        for (cand, item) in rendered.iter().enumerate() {
            if used.contains(&cand) || item.role != "text" || norm_text(&item.text) != text {
                continue;
            }
            let sc = iou(block.bbox, item.bbox);
            if best.is_none_or(|(_, bsc)| sc > bsc) {
                best = Some((cand, sc));
            }
        }
        if let Some((chosen, _)) = best {
            used.insert(chosen);
            pairs.insert(idx, chosen);
        }
    }

    // 2. fixed by same role + highest IoU
    for (idx, block) in source.iter().enumerate() {
        if statuses[idx] != "fixed" {
            continue;
        }
        let mut best: Option<(usize, f64)> = None;
        for (cand, item) in rendered.iter().enumerate() {
            if used.contains(&cand) || item.role != block.role {
                continue;
            }
            let sc = iou(block.bbox, item.bbox);
            if best.is_none_or(|(_, bsc)| sc > bsc) {
                best = Some((cand, sc));
            }
        }
        if let Some((chosen, _)) = best {
            used.insert(chosen);
            pairs.insert(idx, chosen);
        }
    }

    // 3. translated blocks in column-major order
    let mut rem_source: Vec<usize> = statuses
        .iter()
        .enumerate()
        .filter(|(idx, st)| st.as_str() == "translated" && !pairs.contains_key(idx))
        .map(|(idx, _)| idx)
        .collect();
    let mut rem_rendered: Vec<usize> = rendered
        .iter()
        .enumerate()
        .filter(|(idx, item)| !used.contains(idx) && item.role == "text")
        .map(|(idx, _)| idx)
        .collect();

    rem_source.sort_by(|&a, &b| {
        band_index(source[a].bbox[0], source_bands)
            .cmp(&band_index(source[b].bbox[0], source_bands))
            .then_with(|| source[a].bbox[1].total_cmp(&source[b].bbox[1]))
            .then_with(|| source[a].bbox[0].total_cmp(&source[b].bbox[0]))
    });
    rem_rendered.sort_by(|&a, &b| {
        band_index(rendered[a].bbox[0], rendered_bands)
            .cmp(&band_index(rendered[b].bbox[0], rendered_bands))
            .then_with(|| rendered[a].bbox[1].total_cmp(&rendered[b].bbox[1]))
            .then_with(|| rendered[a].bbox[0].total_cmp(&rendered[b].bbox[0]))
    });

    for (s_idx, r_idx) in rem_source.into_iter().zip(rem_rendered) {
        pairs.insert(s_idx, r_idx);
    }
    pairs
}

fn allowed_bands(bands: &[(f64, f64)], tolerance: f64) -> Vec<(f64, f64)> {
    let mut allowed = Vec::with_capacity(bands.len());
    for (idx, &(start, end)) in bands.iter().enumerate() {
        let left = if idx > 0 {
            (bands[idx - 1].1 + start) / 2.0
        } else {
            start - tolerance
        };
        let right = if idx + 1 < bands.len() {
            (end + bands[idx + 1].0) / 2.0
        } else {
            end + tolerance
        };
        allowed.push((left, right));
    }
    allowed
}

fn translation_bands(
    source: &[PageBlock],
    aligned_entries: &[Option<&Value>],
    source_bands: &[(f64, f64)],
    tolerance: f64,
) -> Vec<(f64, f64)> {
    let allowed = allowed_bands(source_bands, tolerance);
    let mut bands = Vec::with_capacity(source.len());
    for (idx, block) in source.iter().enumerate() {
        let declared = aligned_entries
            .get(idx)
            .and_then(|opt| *opt)
            .and_then(Value::as_object)
            .and_then(|o| o.get("column_band"))
            .and_then(Value::as_array)
            .filter(|a| a.len() == 2)
            .and_then(|a| Some((a[0].as_f64()?, a[1].as_f64()?)));
        if let Some(band) = declared {
            bands.push(band);
        } else {
            bands.push(allowed[band_index(block.bbox[0], source_bands)]);
        }
    }
    bands
}

fn check_target_presence(
    source: &[PageBlock],
    rendered: &[PageBlock],
    pairs: &HashMap<usize, usize>,
) -> Value {
    let mut missing = Vec::new();
    for (idx, block) in source.iter().enumerate() {
        let snippet: String = norm_text(&block.text).chars().take(120).collect();
        match pairs.get(&idx) {
            None => {
                missing.push(json!({
                    "source": idx,
                    "role": block.role,
                    "text": snippet,
                }));
            }
            Some(&cand) => {
                if block.role == "text" && norm_text(&rendered[cand].text).is_empty() {
                    missing.push(json!({
                        "source": idx,
                        "role": block.role,
                        "text": snippet,
                        "reason": "empty target text",
                    }));
                }
            }
        }
    }
    json!({"ok": missing.is_empty(), "missing": missing})
}

fn check_non_translated_bbox(
    source: &[PageBlock],
    rendered: &[PageBlock],
    pairs: &HashMap<usize, usize>,
    statuses: &[String],
    tolerances: &Map<String, Value>,
) -> Value {
    let tol = tol_f64(tolerances, "block_iou", 0.85);
    let mut rows = Vec::new();
    let mut all_ok = true;
    for (idx, block) in source.iter().enumerate() {
        if statuses[idx] != "preserved" {
            continue;
        }
        let cand = pairs.get(&idx).copied();
        let score = cand
            .map(|c| iou(block.bbox, rendered[c].bbox))
            .unwrap_or(0.0);
        let ok = cand.is_some() && score >= tol;
        if !ok {
            all_ok = false;
        }
        rows.push(json!({
            "source": idx,
            "rendered": cand,
            "role": block.role,
            "iou": round_digits(score, 6),
            "ok": ok,
        }));
    }
    json!({"ok": all_ok, "blocks": rows})
}

#[allow(clippy::too_many_arguments)]
fn check_translated_placement(
    source: &[PageBlock],
    rendered: &[PageBlock],
    pairs: &HashMap<usize, usize>,
    statuses: &[String],
    bands: &[(f64, f64)],
    tolerances: &Map<String, Value>,
    page_height: f64,
) -> Value {
    let tol = tol_f64(tolerances, "column_band_pt", 1.0);
    let res_tol = tol_f64(tolerances, "reserved_overlap_pt2", 1.0);
    let ov_ratio = tol_f64(tolerances, "overlap_ratio", 0.02);
    let mut rows = Vec::new();
    let mut all_ok = true;
    for (idx, _block) in source.iter().enumerate() {
        if statuses[idx] != "translated" {
            continue;
        }
        let Some(&cand) = pairs.get(&idx) else {
            rows.push(json!({
                "source": idx,
                "rendered": Value::Null,
                "ok": true,
                "note": "missing target reported by target_presence",
            }));
            continue;
        };
        let target = rendered[cand].bbox;
        let band = bands[idx];
        let inside = target[0] >= band.0 - tol
            && target[2] <= band.1 + tol
            && target[1] >= -tol
            && target[3] <= page_height + tol;
        let mut overlaps = Vec::new();
        for (other_idx, other) in rendered.iter().enumerate() {
            if other_idx == cand {
                continue;
            }
            let inter = intersection_area(target, other.bbox);
            if inter <= 0.0 {
                continue;
            }
            let bad = if matches!(other.role.as_str(), "figure" | "table") {
                inter > res_tol
            } else {
                let smaller = area(target).min(area(other.bbox));
                smaller > 0.0 && inter > ov_ratio * smaller
            };
            if bad {
                overlaps.push(json!({
                    "rendered": other_idx,
                    "role": other.role,
                    "area": round_digits(inter, 3),
                }));
            }
        }
        let ok = inside && overlaps.is_empty();
        if !ok {
            all_ok = false;
        }
        rows.push(json!({
            "source": idx,
            "rendered": cand,
            "column_band": [round_digits(band.0, 2), round_digits(band.1, 2)],
            "target_bbox": [
                round_digits(target[0], 2),
                round_digits(target[1], 2),
                round_digits(target[2], 2),
                round_digits(target[3], 2),
            ],
            "inside_column": inside,
            "overlaps": overlaps,
            "ok": ok,
        }));
    }
    json!({"ok": all_ok, "blocks": rows})
}

fn check_refused_text(
    source: &[PageBlock],
    rendered: &[PageBlock],
    pairs: &HashMap<usize, usize>,
    statuses: &[String],
) -> Value {
    let mut rows = Vec::new();
    let mut all_ok = true;
    for (idx, block) in source.iter().enumerate() {
        if statuses[idx] != "refused" {
            continue;
        }
        let cand = pairs.get(&idx).copied();
        let expected = norm_text(&block.text);
        let actual = cand
            .map(|c| norm_text(&rendered[c].text))
            .unwrap_or_default();
        let ok = actual == expected;
        if !ok {
            all_ok = false;
        }
        let snippet: String = expected.chars().take(120).collect();
        rows.push(json!({
            "source": idx,
            "rendered": cand,
            "text": snippet,
            "ok": ok,
        }));
    }
    json!({"ok": all_ok, "blocks": rows})
}

#[allow(clippy::too_many_arguments)]
fn check_translation_reading_order(
    source: &[PageBlock],
    rendered: &[PageBlock],
    pairs: &HashMap<usize, usize>,
    statuses: &[String],
    bands: &[(f64, f64)],
    source_bands: &[(f64, f64)],
    rendered_bands: &[(f64, f64)],
    tolerances: &Map<String, Value>,
) -> Value {
    let tol = tol_f64(tolerances, "column_band_pt", 1.0);
    let mut included = Vec::new();
    let mut excluded = Vec::new();
    for (idx, block) in source.iter().enumerate() {
        let Some(&cand) = pairs.get(&idx) else {
            excluded.push(idx);
            continue;
        };
        let target = rendered[cand].bbox;
        let sb = band_index(block.bbox[0], source_bands);
        let tb = band_index(target[0], rendered_bands);
        let mut moved = sb != tb;
        if block.role == "text" && statuses[idx] == "translated" {
            moved = moved || !(target[0] >= bands[idx].0 - tol && target[2] <= bands[idx].1 + tol);
        }
        if moved {
            excluded.push(idx);
        } else {
            included.push(idx);
        }
    }
    let mut expected = included.clone();
    expected.sort_by(|&a, &b| {
        band_index(source[a].bbox[0], source_bands)
            .cmp(&band_index(source[b].bbox[0], source_bands))
            .then_with(|| source[a].bbox[1].total_cmp(&source[b].bbox[1]))
            .then_with(|| source[a].bbox[0].total_cmp(&source[b].bbox[0]))
    });
    let mut actual = included;
    actual.sort_by(|&a, &b| {
        let ra = &rendered[pairs[&a]];
        let rb = &rendered[pairs[&b]];
        band_index(ra.bbox[0], rendered_bands)
            .cmp(&band_index(rb.bbox[0], rendered_bands))
            .then_with(|| ra.bbox[1].total_cmp(&rb.bbox[1]))
            .then_with(|| ra.bbox[0].total_cmp(&rb.bbox[0]))
    });
    json!({
        "ok": expected == actual,
        "source": expected,
        "rendered": actual,
        "excluded": excluded,
    })
}

pub fn failure_detail(name: &str, detail: &Value) -> String {
    let get = |k: &str| detail.get(k).cloned().unwrap_or(Value::Null);
    let bad_blocks = || -> Vec<Value> {
        detail
            .get("blocks")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter(|r| !r.get("ok").and_then(Value::as_bool).unwrap_or(false))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    };
    match name {
        "page_size" => format!("source {} != rendered {}", get("source"), get("rendered")),
        "columns" => format!(
            "source {} column(s) != rendered {}",
            get("source"),
            get("rendered")
        ),
        "reading_order" => format!(
            "source order {} != rendered order {}",
            get("source"),
            get("rendered")
        ),
        "block_bbox_iou" => {
            let bad = bad_blocks();
            format!(
                "{} block(s) below IoU tolerance: {}",
                bad.len(),
                Value::Array(bad)
            )
        }
        "figure_table_bbox_exact" => {
            let bad = bad_blocks();
            format!(
                "{} figure/table block(s) moved: {}",
                bad.len(),
                Value::Array(bad)
            )
        }
        "text_presence" => format!("missing source text: {}", get("missing")),
        "font_family" => format!(
            "undeclared={} inconsistent={}",
            get("undeclared"),
            get("inconsistent")
        ),
        "reserved_regions" => format!("overlaps: {}", get("overlaps")),
        "non_translated_bbox" => {
            let bad = bad_blocks();
            format!(
                "{} non-translated block(s) moved: {}",
                bad.len(),
                Value::Array(bad)
            )
        }
        "translated_block_placement" => {
            let bad = bad_blocks();
            format!(
                "{} translated block(s) outside their column or overlapping: {}",
                bad.len(),
                Value::Array(bad)
            )
        }
        "target_presence" => format!(
            "source block(s) without a non-empty target: {}",
            get("missing")
        ),
        "refused_text_present" => {
            let bad = bad_blocks();
            format!(
                "refused block(s) lost their source text: {}",
                Value::Array(bad)
            )
        }
        "translation_manifest" => format!(
            "unmatched source={} unused manifest={}",
            get("unmatched_source_blocks"),
            get("unused_manifest_blocks")
        ),
        _ => serde_json::to_string(detail).unwrap_or_default(),
    }
}

fn page_dimensions(page_val: &Value) -> (f64, f64) {
    let w = page_val.get("width").and_then(Value::as_f64).unwrap_or(0.0);
    let h = page_val
        .get("height")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    (w, h)
}

pub fn evaluate_reproduction_page(
    page_no: i64,
    source_page: &Value,
    rendered_page: &Value,
    tolerances: &Map<String, Value>,
    declared_fonts: Option<&Value>,
) -> (Value, Vec<Value>) {
    let (sw, sh) = page_dimensions(source_page);
    let (rw, rh) = page_dimensions(rendered_page);
    let source = parse_page_blocks_from_value(source_page);
    let rendered = parse_page_blocks_from_value(rendered_page);
    let pairs = match_blocks(&source, &rendered);

    let mut checks = Map::new();
    checks.insert(
        "page_size".into(),
        check_page_size(sw, sh, rw, rh, tolerances),
    );
    checks.insert(
        "columns".into(),
        check_columns(&source, &rendered, sw, tolerances),
    );
    checks.insert(
        "reading_order".into(),
        check_reading_order(&source, &rendered, sw, tolerances),
    );
    checks.insert(
        "block_bbox_iou".into(),
        check_bbox_iou(&source, &pairs, tolerances),
    );
    checks.insert(
        "figure_table_bbox_exact".into(),
        check_figure_table_exact(&source, &pairs, tolerances),
    );
    checks.insert(
        "text_presence".into(),
        check_text_presence(&source, &rendered),
    );
    checks.insert(
        "font_family".into(),
        check_font_family(&source, &rendered, &pairs, declared_fonts),
    );
    checks.insert(
        "reserved_regions".into(),
        check_reserved_regions(&rendered, tolerances),
    );

    let mut failures = Vec::new();
    for (name, detail) in &checks {
        if !detail.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            failures.push(json!({
                "page": page_no,
                "check": name,
                "detail": failure_detail(name, detail),
            }));
        }
    }
    let report = json!({
        "page": page_no,
        "ok": failures.is_empty(),
        "checks": Value::Object(checks),
        "failures": failures,
    });
    (report, failures)
}

pub fn evaluate_translation_page(
    page_no: i64,
    source_page: &Value,
    rendered_page: &Value,
    tolerances: &Map<String, Value>,
    declared_fonts: Option<&Value>,
    entries: Option<&[Value]>,
) -> PaperResult<(Value, Vec<Value>)> {
    let (sw, sh) = page_dimensions(source_page);
    let (rw, rh) = page_dimensions(rendered_page);
    let source = parse_page_blocks_from_value(source_page);
    let rendered = parse_page_blocks_from_value(rendered_page);
    let source_bands = column_bands(&source, sw, tolerances);
    let rendered_bands = column_bands(&rendered, sw, tolerances);
    let (statuses, manifest, aligned_entries) =
        translation_statuses(&source, &rendered, entries, tolerances)?;
    let pairs_map = match_translation_targets(
        &source,
        &rendered,
        &statuses,
        &source_bands,
        &rendered_bands,
    );
    let col_tol = tol_f64(tolerances, "column_band_pt", 1.0);
    let bands = translation_bands(&source, &aligned_entries, &source_bands, col_tol);

    let mut pairs_vec: Vec<MatchedPair> = pairs_map
        .iter()
        .map(|(&s, &r)| MatchedPair {
            source: s,
            rendered: r,
            iou: iou(source[s].bbox, rendered[r].bbox),
        })
        .collect();
    pairs_vec.sort_by_key(|p| p.source);

    let mut checks = Map::new();
    checks.insert(
        "page_size".into(),
        check_page_size(sw, sh, rw, rh, tolerances),
    );
    checks.insert(
        "columns".into(),
        check_columns(&source, &rendered, sw, tolerances),
    );
    checks.insert(
        "reading_order".into(),
        check_translation_reading_order(
            &source,
            &rendered,
            &pairs_map,
            &statuses,
            &bands,
            &source_bands,
            &rendered_bands,
            tolerances,
        ),
    );
    checks.insert(
        "figure_table_bbox_exact".into(),
        check_figure_table_exact(&source, &pairs_vec, tolerances),
    );
    checks.insert(
        "non_translated_bbox".into(),
        check_non_translated_bbox(&source, &rendered, &pairs_map, &statuses, tolerances),
    );
    checks.insert(
        "translated_block_placement".into(),
        check_translated_placement(
            &source, &rendered, &pairs_map, &statuses, &bands, tolerances, sh,
        ),
    );
    checks.insert(
        "target_presence".into(),
        check_target_presence(&source, &rendered, &pairs_map),
    );
    checks.insert(
        "refused_text_present".into(),
        check_refused_text(&source, &rendered, &pairs_map, &statuses),
    );
    checks.insert("translation_manifest".into(), manifest);
    checks.insert(
        "font_family".into(),
        check_font_family(&source, &rendered, &pairs_vec, declared_fonts),
    );

    let mut failures = Vec::new();
    for (name, detail) in &checks {
        if !detail.get("ok").and_then(Value::as_bool).unwrap_or(false) {
            failures.push(json!({
                "page": page_no,
                "check": name,
                "detail": failure_detail(name, detail),
            }));
        }
    }
    let report = json!({
        "page": page_no,
        "ok": failures.is_empty(),
        "checks": Value::Object(checks),
        "failures": failures,
    });
    Ok((report, failures))
}

#[allow(clippy::too_many_arguments)]
pub fn evaluate_pdf_fidelity_gate(
    mode: &str,
    source_pages: &[Value],
    rendered_pages: &[Value],
    source_sha256: &str,
    rendered_sha256: &str,
    declared_fonts: Option<&Value>,
    tolerances_override: Option<&Map<String, Value>>,
    translation: Option<&Value>,
) -> PaperResult<Value> {
    if !MODES.contains(&mode) {
        return Err(PaperError::value_error(format!(
            "unknown fidelity mode '{mode}'; expected one of ('reproduction', 'translation')"
        )));
    }
    let mut effective = default_tolerances();
    if mode == "translation" {
        for (k, v) in default_translation_tolerances() {
            effective.insert(k, v);
        }
    }
    if let Some(ov) = tolerances_override {
        for (k, v) in ov {
            effective.insert(k.clone(), v.clone());
        }
    }
    let manifest = manifest_pages(translation)?;
    let page_count_ok = source_pages.len() == rendered_pages.len();
    let mut failures: Vec<Value> = Vec::new();
    if !page_count_ok {
        failures.push(json!({
            "page": Value::Null,
            "check": "page_count",
            "detail": format!("source {} != rendered {}", source_pages.len(), rendered_pages.len()),
        }));
    }
    let mut pages: Vec<Value> = Vec::new();
    let count = source_pages.len().min(rendered_pages.len());
    for idx in 0..count {
        let page_no = (idx + 1) as i64;
        let (report, page_failures) = if mode == "translation" {
            let empty_vec: Vec<Value> = Vec::new();
            let page_entries = manifest
                .as_ref()
                .map(|m| m.get(&page_no).map(Vec::as_slice).unwrap_or(&empty_vec));
            evaluate_translation_page(
                page_no,
                &source_pages[idx],
                &rendered_pages[idx],
                &effective,
                declared_fonts,
                page_entries,
            )?
        } else {
            evaluate_reproduction_page(
                page_no,
                &source_pages[idx],
                &rendered_pages[idx],
                &effective,
                declared_fonts,
            )
        };
        pages.push(report);
        failures.extend(page_failures);
    }

    Ok(json!({
        "schema": REPORT_SCHEMA,
        "mode": mode,
        "ok": failures.is_empty(),
        "tolerances": Value::Object(effective),
        "source": {"pages": source_pages.len(), "sha256": source_sha256},
        "rendered": {"pages": rendered_pages.len(), "sha256": rendered_sha256},
        "checks": {
            "page_count": {
                "ok": page_count_ok,
                "source": source_pages.len(),
                "rendered": rendered_pages.len(),
            }
        },
        "pages": pages,
        "failures": failures,
    }))
}

// ── PDF translation evidence & summary helpers (lib/paper/builds/pdf_translation.py) ──

pub fn classify_translation_block(
    kind: &str,
    preserved: bool,
    result_status: Option<&str>,
    result_refusal_message: Option<&str>,
    result_error: Option<&str>,
    has_placement: bool,
    plan_refusal_message: Option<&str>,
) -> (&'static str, Option<String>) {
    if kind == "figure" || kind == "table" {
        return ("skipped", Some("fixed geometry".to_string()));
    }
    if preserved {
        return (
            "preserved",
            Some("kept verbatim by the layout bridge".to_string()),
        );
    }
    let Some(rstatus) = result_status else {
        return ("skipped", Some("no translation result".to_string()));
    };
    if rstatus == "skipped_no_text" {
        return ("skipped", Some("no translatable text".to_string()));
    }
    if rstatus == "failed" {
        if let Some(msg) = result_refusal_message {
            return ("refused", Some(msg.to_string()));
        }
        return (
            "failed",
            Some(
                result_error
                    .filter(|s| !s.is_empty())
                    .unwrap_or("translation call failed")
                    .to_string(),
            ),
        );
    }
    if has_placement {
        return ("translated", None);
    }
    (
        "refused",
        Some(plan_refusal_message.unwrap_or("not placed").to_string()),
    )
}

pub fn translation_manifest_status(kind: &str, outcome: &str) -> Option<&'static str> {
    if kind == "figure" || kind == "table" {
        return Some("fixed");
    }
    match outcome {
        "translated" => Some("translated"),
        "preserved" => Some("preserved"),
        "refused" | "failed" => Some("refused"),
        _ => None,
    }
}

pub fn summarize_translation_outcomes(outcomes: &[Value], page_count: i64) -> Value {
    let count_map = |iter: Box<dyn Iterator<Item = &str> + '_>| -> Map<String, Value> {
        let mut translated = 0i64;
        let mut refused = 0i64;
        let mut skipped = 0i64;
        let mut failed = 0i64;
        let mut preserved = 0i64;
        for st in iter {
            match st {
                "translated" => translated += 1,
                "refused" => refused += 1,
                "skipped" => skipped += 1,
                "failed" => failed += 1,
                "preserved" => preserved += 1,
                _ => {}
            }
        }
        let mut m = Map::new();
        m.insert("translated".into(), json!(translated));
        m.insert("refused".into(), json!(refused));
        m.insert("skipped".into(), json!(skipped));
        m.insert("failed".into(), json!(failed));
        m.insert("preserved".into(), json!(preserved));
        m
    };

    let mut pages = Vec::new();
    for p in 1..=page_count {
        let mut pm = Map::new();
        pm.insert("page".into(), json!(p));
        let counts = count_map(Box::new(outcomes.iter().filter_map(|o| {
            let obj = o.as_object()?;
            if obj.get("page").and_then(Value::as_i64) == Some(p) {
                obj.get("status").and_then(Value::as_str)
            } else {
                None
            }
        })));
        for (k, v) in counts {
            pm.insert(k, v);
        }
        pages.push(Value::Object(pm));
    }

    let mut out = Map::new();
    out.insert("pages".into(), Value::Array(pages));
    let totals = count_map(Box::new(outcomes.iter().filter_map(|o| {
        o.as_object()
            .and_then(|obj| obj.get("status"))
            .and_then(Value::as_str)
    })));
    for (k, v) in totals {
        out.insert(k, v);
    }
    Value::Object(out)
}

fn source_text_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?s)<source_text>\n(.*)\n</source_text>").unwrap())
}

pub fn extract_prompt_source(prompt: &str) -> PaperResult<String> {
    let Some(caps) = source_text_re().captures(prompt) else {
        return Err(PaperError::value_error(
            "prompt does not carry a <source_text> block",
        ));
    };
    Ok(caps[1].replace("&lt;/source_text&gt;", "</source_text>"))
}

pub fn build_translation_page_evidence(
    page_number: i64,
    blocks: &[Value],
    preserved_ids: &HashSet<String>,
    results_by_id: &Map<String, Value>,
    placed_ids: &HashSet<String>,
    plan_refusals_by_id: &Map<String, Value>,
) -> Value {
    let mut manifest_blocks: Vec<Value> = Vec::new();
    let mut outcomes: Vec<Value> = Vec::new();

    for block in blocks {
        let Some(bo) = block.as_object() else {
            continue;
        };
        let Some(index) = bo.get("index").filter(|v| !v.is_null()) else {
            continue;
        };
        let index_str = match index {
            Value::Number(n) => n.to_string(),
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let block_id = format!("p{page_number}-b{index_str}");
        let kind = bo.get("kind").and_then(Value::as_str).unwrap_or("");
        let text = bo.get("text").and_then(Value::as_str).unwrap_or("");
        if kind != "figure" && kind != "table" && text.trim().is_empty() {
            continue;
        }
        let res = results_by_id.get(&block_id).and_then(Value::as_object);
        let res_status = res.and_then(|r| r.get("status")).and_then(Value::as_str);
        let res_refusal = res
            .and_then(|r| r.get("refusal_message"))
            .and_then(Value::as_str);
        let res_error = res.and_then(|r| r.get("error")).and_then(Value::as_str);
        let plan_refusal = plan_refusals_by_id.get(&block_id).and_then(Value::as_str);

        let (outcome_status, detail) = classify_translation_block(
            kind,
            preserved_ids.contains(&block_id),
            res_status,
            res_refusal,
            res_error,
            placed_ids.contains(&block_id),
            plan_refusal,
        );
        outcomes.push(json!({
            "page": page_number + 1,
            "block_id": block_id,
            "kind": kind,
            "status": outcome_status,
            "detail": detail,
        }));
        if let Some(mstatus) = translation_manifest_status(kind, outcome_status) {
            let bbox = bo
                .get("bbox")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .map(|v| v.as_f64().unwrap_or(0.0))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            manifest_blocks.push(json!({
                "source_bbox": bbox,
                "status": mstatus,
                "source_text": text,
            }));
        }
    }

    json!({
        "manifest_blocks": manifest_blocks,
        "outcomes": outcomes,
    })
}

/// Format unsupported-page diagnostics for `TranslationPipelineError`
/// (`lib/paper/builds/pdf_translation.py:139-145`).
pub fn format_unsupported_pages_error(unsupported_pages: &[Value]) -> String {
    let pages: Vec<String> = unsupported_pages
        .iter()
        .filter_map(|item| {
            let obj = item.as_object()?;
            let page_no = obj.get("page_number").and_then(Value::as_i64)? + 1;
            let reason = obj.get("reason").and_then(Value::as_str).unwrap_or("");
            Some(format!("{page_no} ({reason})"))
        })
        .collect();
    format!(
        "source has pages without a usable text layer: {}",
        pages.join(", ")
    )
}

/// Deterministic fake translator transforms used by the CLI acceptance runner
/// (`lib/paper/builds/pdf_translation.py:_fake_translator`).
pub fn pdf_translation_fake_transform(
    name: &str,
    prompt: &str,
    call_index: usize,
) -> PaperResult<String> {
    match name {
        "identity" => extract_prompt_source(prompt),
        "upper" => Ok(extract_prompt_source(prompt)?.to_uppercase()),
        "overlong" => {
            let src = extract_prompt_source(prompt)?;
            Ok(format!("{src} ").repeat(6))
        }
        "raise-first" => {
            if call_index == 0 {
                return Err(PaperError::runtime_error("injected translator failure"));
            }
            Ok(extract_prompt_source(prompt)?.to_uppercase())
        }
        other => Err(PaperError::value_error(format!(
            "unknown fake translator '{other}'"
        ))),
    }
}

/// Normalize a raw PyMuPDF `page.get_text('dict')` + extracted table payloads
/// into `{width, height, raw_blocks, raw_tables}` (`pdf_fidelity.py:_extract_page_payload`).
pub fn normalize_raw_pdf_page_dict(
    width: f64,
    height: f64,
    raw_text_dict: &Value,
    raw_tables_in: &[Value],
) -> Value {
    let mut raw_tables: Vec<Value> = Vec::with_capacity(raw_tables_in.len());
    for tbl in raw_tables_in {
        let Some(to) = tbl.as_object() else {
            continue;
        };
        let bbox: Vec<f64> = to
            .get("bbox")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
            .unwrap_or_default();
        let text = if let Some(t) = to.get("text").and_then(Value::as_str) {
            t.to_string()
        } else if let Some(rows) = to.get("rows").and_then(Value::as_array) {
            rows.iter()
                .filter_map(Value::as_array)
                .map(|row| {
                    row.iter()
                        .map(|cell| cell.as_str().unwrap_or(""))
                        .collect::<Vec<_>>()
                        .join(" ")
                })
                .collect::<Vec<_>>()
                .join(" ")
        } else {
            String::new()
        };
        raw_tables.push(json!({"bbox": bbox, "text": text}));
    }

    let mut raw_blocks: Vec<Value> = Vec::new();
    let blocks_arr = raw_text_dict
        .get("blocks")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    for raw in blocks_arr {
        let Some(ro) = raw.as_object() else {
            continue;
        };
        let bbox: Vec<f64> = ro
            .get("bbox")
            .and_then(Value::as_array)
            .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
            .unwrap_or_default();
        let block_type = ro.get("type").and_then(Value::as_i64).unwrap_or(0);
        if block_type == 1 {
            raw_blocks.push(json!({"type": 1, "bbox": bbox}));
            continue;
        }
        let mut lines: Vec<Value> = Vec::new();
        if let Some(raw_lines) = ro.get("lines").and_then(Value::as_array) {
            for line in raw_lines {
                let Some(lo) = line.as_object() else {
                    continue;
                };
                let lbbox: Vec<f64> = lo
                    .get("bbox")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect())
                    .unwrap_or_default();
                let spans: Vec<Value> = lo
                    .get("spans")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_object)
                            .map(|so| {
                                json!({
                                    "text": so.get("text").and_then(Value::as_str).unwrap_or(""),
                                    "font": so.get("font").and_then(Value::as_str).unwrap_or(""),
                                    "size": so.get("size").and_then(Value::as_f64).unwrap_or(0.0),
                                })
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                lines.push(json!({"bbox": lbbox, "spans": spans}));
            }
        }
        raw_blocks.push(json!({"type": block_type, "bbox": bbox, "lines": lines}));
    }

    json!({
        "width": width,
        "height": height,
        "raw_blocks": raw_blocks,
        "raw_tables": raw_tables,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn font_family_strips_subset_and_style() {
        assert_eq!(font_family("ABCDEF+DejaVuSans-Bold-Oblique"), "DejaVuSans");
        assert_eq!(font_family("ABCDEF+DejaVuSans-Bold"), "DejaVuSans");
        assert_eq!(
            font_family_key("DejaVu Sans"),
            font_family_key("DejaVuSans-Bold")
        );
    }

    #[test]
    fn reproduction_gate_passes_identical_pages() {
        let page = json!({
            "width": 612.0,
            "height": 792.0,
            "blocks": [{
                "role": "text",
                "bbox": [72.0, 72.0, 300.0, 100.0],
                "text": "Hello world",
                "fonts": {"latin": ["Helvetica"], "cjk": []},
                "lines": [{"bbox": [72.0, 72.0, 300.0, 86.0], "size": 10.0}],
            }]
        });
        let report = evaluate_pdf_fidelity_gate(
            "reproduction",
            std::slice::from_ref(&page),
            std::slice::from_ref(&page),
            "aaa",
            "bbb",
            Some(&json!({"latin": ["Helvetica"], "cjk": []})),
            None,
            None,
        )
        .unwrap();
        assert_eq!(report["ok"], Value::Bool(true));
    }

    #[test]
    fn pdf_translation_and_raw_page_helpers_work() {
        let msg = format_unsupported_pages_error(&[
            json!({"page_number": 0, "reason": "scanned"}),
            json!({"page_number": 2, "reason": "empty"}),
        ]);
        assert_eq!(
            msg,
            "source has pages without a usable text layer: 1 (scanned), 3 (empty)"
        );
        let prompt = "Translate:\n<source_text>\nHello world\n</source_text>";
        assert_eq!(
            pdf_translation_fake_transform("upper", prompt, 0).unwrap(),
            "HELLO WORLD"
        );
        assert!(pdf_translation_fake_transform("raise-first", prompt, 0).is_err());
        assert_eq!(
            pdf_translation_fake_transform("raise-first", prompt, 1).unwrap(),
            "HELLO WORLD"
        );
        let norm = normalize_raw_pdf_page_dict(
            612.0,
            792.0,
            &json!({"blocks": [{"type": 1, "bbox": [0, 0, 10, 10]}]}),
            &[json!({"bbox": [1, 2, 3, 4], "rows": [["a", null], ["b", "c"]]})],
        );
        assert_eq!(norm["raw_blocks"][0]["type"], 1);
        assert_eq!(norm["raw_tables"][0]["text"], "a  b c");
    }
}
