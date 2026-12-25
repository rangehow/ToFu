//! Physical PDF geometry & float-physics verifier.
//!
//! Operates directly on `pdftotext -bbox-layout` XML coordinates (zero Python,
//! pure Rust) to catch rendered typesetting defects invisible to `.tex` regexes:
//!   1. Main-body floats (`Figure`, `Table`, `Algorithm`) drifting into
//!      `References` (between References start and Appendix start).
//!   2. Cross-page float numbering inversions (e.g. `Table 8` rendered on an
//!      earlier page than `Table 7`).
//!   3. ACL/ARR exempt `Limitations` heading sneaking onto the final main-body
//!      page (`page <= page_limit`) instead of starting cleanly on page `N+1`.
//!   4. Final main-body page visual two-column ink imbalance (left column full
//!      while right column is empty or occupied by References/exempt sections).
//!   5. Crushed microscopic table typography (`median_word_height_pt < 4.5pt`,
//!      matching the TeX `\tiny` legibility floor `MIN_EFFECTIVE_FONT_PT`).

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// Typographic legibility floor (TeX `\tiny`, shared with `figure_render::MIN_EFFECTIVE_FONT_PT`).
pub const MIN_TABLE_FONT_HEIGHT_PT: f64 = 4.5;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FloatPlacement {
    pub kind: String,
    pub number: u32,
    pub page: u32,
    pub y_min: f64,
    pub caption_preview: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TableFontSample {
    pub page: u32,
    pub label: String,
    pub median_height_pt: f64,
    pub sampled_lines: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PdfLayoutPhysicsAudit {
    pub active: bool,
    pub passed: bool,
    pub total_pages: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub references_start_page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limitations_page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub appendix_start_page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_body_page: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_body_left_fill: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub final_body_right_fill: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_table_font_pt: Option<f64>,
    #[serde(default)]
    pub float_placements: Vec<FloatPlacement>,
    #[serde(default)]
    pub table_font_samples: Vec<TableFontSample>,
    #[serde(default)]
    pub blocking_errors: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone)]
struct BboxWord {
    x_min: f64,
    y_min: f64,
    x_max: f64,
    y_max: f64,
    text: String,
}

#[derive(Debug, Clone)]
struct BboxLine {
    x_min: f64,
    y_min: f64,
    y_max: f64,
    words: Vec<BboxWord>,
}

impl BboxLine {
    fn text_without_margin_linenos(&self, page_w: f64) -> String {
        self.words
            .iter()
            .filter(|w| !is_acl_margin_lineno(w, page_w))
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

#[derive(Debug, Clone)]
struct BboxPage {
    page_num: u32,
    width: f64,
    height: f64,
    lines: Vec<BboxLine>,
}

fn is_acl_margin_lineno(w: &BboxWord, page_w: f64) -> bool {
    let near_edge = w.x_max < page_w * 0.11 || w.x_min > page_w * 0.89;
    near_edge
        && !w.text.is_empty()
        && w.text.len() <= 4
        && w.text.chars().all(|c| c.is_ascii_digit())
}

fn decode_xml_entities(raw: &str) -> String {
    raw.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
}

fn parse_attr_f64(tag: &str, name: &str) -> Option<f64> {
    let needle = format!("{name}=\"");
    let start = tag.find(&needle)? + needle.len();
    let rest = &tag[start..];
    let end = rest.find('"')?;
    rest[..end].parse::<f64>().ok()
}

fn parse_bbox_layout_xml(xml: &str) -> Vec<BboxPage> {
    static RE_TOKEN: OnceLock<Regex> = OnceLock::new();
    let re_token = RE_TOKEN.get_or_init(|| {
        Regex::new(
            r#"(?s)<page\s+([^>]+)>|</page>|<line\s+([^>]+)>|</line>|<word\s+([^>]+)>([^<]*)</word>"#,
        )
        .expect("valid static regex: bbox_token")
    });

    let mut pages = Vec::new();
    let mut page_num: u32 = 0;
    let mut cur_page: Option<BboxPage> = None;
    let mut cur_line: Option<BboxLine> = None;

    for cap in re_token.captures_iter(xml) {
        let full = cap.get(0).map(|m| m.as_str()).unwrap_or("");
        if let Some(page_attrs) = cap.get(1) {
            if let Some(line) = cur_line.take() {
                if let Some(p) = cur_page.as_mut() {
                    if !line.words.is_empty() {
                        p.lines.push(line);
                    }
                }
            }
            if let Some(p) = cur_page.take() {
                pages.push(p);
            }
            page_num += 1;
            let attrs = page_attrs.as_str();
            let width = parse_attr_f64(attrs, "width").unwrap_or(612.0);
            let height = parse_attr_f64(attrs, "height").unwrap_or(792.0);
            cur_page = Some(BboxPage {
                page_num,
                width,
                height,
                lines: Vec::new(),
            });
        } else if full == "</page>" {
            if let Some(line) = cur_line.take() {
                if let Some(p) = cur_page.as_mut() {
                    if !line.words.is_empty() {
                        p.lines.push(line);
                    }
                }
            }
            if let Some(p) = cur_page.take() {
                pages.push(p);
            }
        } else if let Some(line_attrs) = cap.get(2) {
            if let Some(line) = cur_line.take() {
                if let Some(p) = cur_page.as_mut() {
                    if !line.words.is_empty() {
                        p.lines.push(line);
                    }
                }
            }
            let attrs = line_attrs.as_str();
            cur_line = Some(BboxLine {
                x_min: parse_attr_f64(attrs, "xMin").unwrap_or(0.0),
                y_min: parse_attr_f64(attrs, "yMin").unwrap_or(0.0),
                y_max: parse_attr_f64(attrs, "yMax").unwrap_or(0.0),
                words: Vec::new(),
            });
        } else if full == "</line>" {
            if let Some(line) = cur_line.take() {
                if let Some(p) = cur_page.as_mut() {
                    if !line.words.is_empty() {
                        p.lines.push(line);
                    }
                }
            }
        } else if let Some(word_attrs) = cap.get(3) {
            let text = decode_xml_entities(cap.get(4).map(|m| m.as_str()).unwrap_or("").trim());
            if text.is_empty() {
                continue;
            }
            let attrs = word_attrs.as_str();
            let word = BboxWord {
                x_min: parse_attr_f64(attrs, "xMin").unwrap_or(0.0),
                y_min: parse_attr_f64(attrs, "yMin").unwrap_or(0.0),
                x_max: parse_attr_f64(attrs, "xMax").unwrap_or(0.0),
                y_max: parse_attr_f64(attrs, "yMax").unwrap_or(0.0),
                text,
            };
            if let Some(line) = cur_line.as_mut() {
                line.words.push(word);
            }
        }
    }
    if let Some(line) = cur_line.take() {
        if let Some(p) = cur_page.as_mut() {
            if !line.words.is_empty() {
                p.lines.push(line);
            }
        }
    }
    if let Some(p) = cur_page.take() {
        pages.push(p);
    }
    pages
}

fn is_venue_acl_family(venue: &str) -> bool {
    let v = venue.to_ascii_lowercase();
    v.contains("acl")
        || v.contains("emnlp")
        || v.contains("naacl")
        || v.contains("eacl")
        || v.contains("coling")
        || v.contains("arr")
}

fn is_standalone_heading(line_clean: &str, expected: &[&str]) -> bool {
    let normalized = line_clean
        .trim()
        .trim_end_matches('.')
        .trim()
        .to_ascii_lowercase();
    expected.iter().any(|e| normalized == *e)
}

fn is_appendix_heading(line_clean: &str) -> bool {
    static RE_APP_SEC: OnceLock<Regex> = OnceLock::new();
    let re = RE_APP_SEC.get_or_init(|| {
        Regex::new(r"^(?:Appendix(?:\s+[A-Z])?\b|A\.?\s+[A-Z][A-Za-z])")
            .expect("valid static regex: app_heading")
    });
    let trimmed = line_clean.trim();
    trimmed.eq_ignore_ascii_case("appendix") || re.is_match(trimmed)
}

fn parse_float_caption(line_clean: &str) -> Option<(&'static str, u32)> {
    static RE_CAP: OnceLock<Regex> = OnceLock::new();
    let re = RE_CAP.get_or_init(|| {
        Regex::new(r"^(Figure|Table|Algorithm)\s+(\d+)(?:[:.]|\s+\S)")
            .expect("valid static regex: float_caption")
    });
    let caps = re.captures(line_clean.trim())?;
    let kind = match &caps[1] {
        "Figure" => "Figure",
        "Table" => "Table",
        "Algorithm" => "Algorithm",
        _ => return None,
    };
    let num = caps[2].parse::<u32>().ok()?;
    // Guard against in-sentence references like "Table 2 shows..." or "Figure 1 illustrates..."
    let rest = line_clean.trim()[caps[1].len()..].trim_start();
    let after_num = rest.strip_prefix(&caps[2]).unwrap_or("");
    let is_colon_or_dot = after_num.starts_with(':') || after_num.starts_with('.');
    if kind == "Algorithm" {
        // Algorithms often render as "Algorithm 1 Foata-CascAlloc: ..." (bold title without colon right after number)
        let first_word = after_num.split_whitespace().next().unwrap_or("");
        let lower_first = first_word.to_ascii_lowercase();
        if matches!(
            lower_first.as_str(),
            "is" | "was"
                | "shows"
                | "summarizes"
                | "details"
                | "lists"
                | "presents"
                | "uses"
                | "runs"
                | "takes"
                | "returns"
                | "in"
                | "and"
                | "or"
                | "to"
                | "at"
                | "by"
                | "for"
                | "with"
        ) {
            return None;
        }
        return Some((kind, num));
    }
    if is_colon_or_dot {
        Some((kind, num))
    } else {
        None
    }
}

fn median(values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    values.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = values.len() / 2;
    if values.len() % 2 == 1 {
        Some(values[mid])
    } else {
        Some((values[mid - 1] + values[mid]) / 2.0)
    }
}

fn audit_pdf_file_layout_physics_with(
    program: &str,
    pdf_path: &Path,
    venue: &str,
    page_limit: u32,
    body_end_page: Option<u32>,
    appendix_start_page: Option<u32>,
    timeout: std::time::Duration,
    max_bytes: usize,
) -> Option<PdfLayoutPhysicsAudit> {
    // Reject symlinks, FIFOs, and non-regular files before spawning `pdftotext`.
    let _regular = crate::build_runner::open_regular_nofollow(pdf_path).ok()?;
    let mut cmd = Command::new(program);
    cmd.args(["-bbox-layout", "--"])
        .arg(pdf_path)
        .arg("-")
        .stdin(std::process::Stdio::null());
    let out = crate::build_runner::toolchain::run_command_bounded(
        &mut cmd,
        timeout,
        max_bytes,
        "pdf_layout_physics_pdftotext",
    )
    .ok()?;
    if !out.status.success() || out.stdout_truncated {
        return None;
    }
    let xml = String::from_utf8_lossy(&out.stdout);
    Some(audit_bbox_xml_layout_physics(
        &xml,
        venue,
        page_limit,
        body_end_page,
        appendix_start_page,
    ))
}

/// Run `pdftotext -bbox-layout` on a compiled PDF and audit its physical layout physics.
pub fn audit_pdf_file_layout_physics(
    pdf_path: &Path,
    venue: &str,
    page_limit: u32,
    body_end_page: Option<u32>,
    appendix_start_page: Option<u32>,
) -> Option<PdfLayoutPhysicsAudit> {
    audit_pdf_file_layout_physics_with(
        "pdftotext",
        pdf_path,
        venue,
        page_limit,
        body_end_page,
        appendix_start_page,
        crate::build_runner::toolchain::helper_subprocess_timeout(),
        crate::build_runner::toolchain::bbox_xml_max_bytes(),
    )
}

fn is_wrapped_heading_continuation(page: &BboxPage, line_idx: usize, mid_x: f64) -> bool {
    let cur = &page.lines[line_idx];
    let cur_left = cur.x_min < mid_x;
    for prev in page.lines[..line_idx].iter().rev() {
        let prev_left = prev.x_min < mid_x;
        if prev_left != cur_left {
            continue;
        }
        let gap = cur.y_min - prev.y_max;
        if gap < -2.0 {
            continue;
        }
        if gap > 22.0 {
            break;
        }
        let prev_clean = prev.text_without_margin_linenos(page.width);
        let prev_lower = prev_clean.trim().to_ascii_lowercase();
        if prev_lower.ends_with(" and")
            || prev_lower.ends_with(" &")
            || prev_lower.ends_with(',')
            || prev_lower.ends_with(':')
        {
            return true;
        }
        break;
    }
    false
}

fn is_post_body_exempt_heading(clean: &str, is_acl: bool) -> bool {
    if is_acl {
        is_standalone_heading(
            clean,
            &[
                "references",
                "limitations",
                "impact statement",
                "ai disclosure statement",
                "ai use statement",
                "llm usage statement",
                "neurips paper checklist",
                "reproducibility statement",
                "ethics statement",
                "ethical considerations",
                "ethical statement",
                "broader impact",
                "acknowledgments",
                "acknowledgements",
            ],
        )
    } else {
        // For ICML/NeurIPS/ICLR/CVPR/COLM/IJCAI, Limitations belongs inside the main body;
        // only References and official venue-exempt statements/checklists are post-body.
        is_standalone_heading(
            clean,
            &[
                "references",
                "impact statement",
                "ai disclosure statement",
                "ai use statement",
                "llm usage statement",
                "neurips paper checklist",
                "reproducibility statement",
                "ethics statement",
                "ethical considerations",
                "ethical statement",
                "broader impact",
                "acknowledgments",
                "acknowledgements",
            ],
        )
    }
}

fn is_single_column_venue(venue: &str) -> bool {
    let v = venue.to_ascii_lowercase();
    v.contains("neurips") || v.contains("nips") || v.contains("iclr") || v.contains("colm")
}

/// Pure, deterministic physical layout & float-ordering audit over `pdftotext -bbox-layout` XML.
pub fn audit_bbox_xml_layout_physics(
    bbox_xml: &str,
    venue: &str,
    page_limit: u32,
    body_end_page: Option<u32>,
    explicit_appendix_start: Option<u32>,
) -> PdfLayoutPhysicsAudit {
    let pages = parse_bbox_layout_xml(bbox_xml);
    if pages.is_empty() {
        return PdfLayoutPhysicsAudit::default();
    }
    let total_pages = pages.len() as u32;
    let is_acl = is_venue_acl_family(venue);

    let mut references_start: Option<(u32, f64)> = None;
    let mut limitations_loc: Option<(u32, f64)> = None;
    let mut exempt_locs: Vec<(u32, f64, String)> = Vec::new();
    let mut detected_appendix_page: Option<u32> = explicit_appendix_start;
    let mut floats: Vec<FloatPlacement> = Vec::new();

    for page in &pages {
        let mid_x = page.width * 0.50;
        for (line_idx, line) in page.lines.iter().enumerate() {
            // Skip running header/footer bands (top 5% / bottom 5%)
            if line.y_max < page.height * 0.05 || line.y_min > page.height * 0.95 {
                continue;
            }
            let clean = line.text_without_margin_linenos(page.width);
            if clean.is_empty() {
                continue;
            }
            if references_start.is_none() && is_standalone_heading(&clean, &["references"]) {
                references_start = Some((page.page_num, line.y_min));
                exempt_locs.push((page.page_num, line.y_min, "References".to_string()));
            }
            if limitations_loc.is_none()
                && is_standalone_heading(&clean, &["limitations"])
                && !is_wrapped_heading_continuation(page, line_idx, mid_x)
                && page.page_num >= page_limit.saturating_sub(2)
            {
                limitations_loc = Some((page.page_num, line.y_min));
                if is_acl {
                    exempt_locs.push((page.page_num, line.y_min, "Limitations".to_string()));
                }
            }
            if is_standalone_heading(
                &clean,
                &[
                    "impact statement",
                    "ai disclosure statement",
                    "ai use statement",
                    "llm usage statement",
                    "neurips paper checklist",
                    "reproducibility statement",
                    "ethics statement",
                    "ethical considerations",
                    "ethical statement",
                    "broader impact",
                    "acknowledgments",
                    "acknowledgements",
                ],
            ) {
                exempt_locs.push((page.page_num, line.y_min, clean.clone()));
            }
            if detected_appendix_page.is_none() {
                if let Some((ref_p, _)) = references_start {
                    if page.page_num > ref_p && is_appendix_heading(&clean) {
                        detected_appendix_page = Some(page.page_num);
                    }
                }
            }
            if let Some((kind, num)) = parse_float_caption(&clean) {
                // Skip if we already recorded this exact (kind, number) on an earlier line of a multi-line caption
                if !floats
                    .iter()
                    .any(|f| f.kind == kind && f.number == num && f.page == page.page_num)
                {
                    let preview: String = clean.chars().take(80).collect();
                    floats.push(FloatPlacement {
                        kind: kind.to_string(),
                        number: num,
                        page: page.page_num,
                        y_min: line.y_min,
                        caption_preview: preview,
                    });
                }
            }
        }
    }

    let mut blocking_errors = Vec::new();
    let mut warnings = Vec::new();

    // Invariant 1: No main-body float drifting into References (between References and Appendix).
    if let Some((ref_page, ref_y)) = references_start {
        for f in &floats {
            let in_appendix = detected_appendix_page.is_some_and(|ap| f.page >= ap);
            if in_appendix {
                continue;
            }
            let after_ref_start = f.page > ref_page || (f.page == ref_page && f.y_min > ref_y);
            if after_ref_start {
                blocking_errors.push(format!(
                    "layout.float_in_references: {} {} drifted onto p.{} inside References (References starts p.{}); adjust float placement ([t]/[htbp] or \\FloatBarrier) so it stays in the main body",
                    f.kind, f.number, f.page, ref_page
                ));
            }
        }
    }

    // Invariant 1b: No main-body float drifting past `body_end_page` into exempt post-body
    // sections (e.g. ACL Page-9 Limitations before References). Without `\FloatBarrier` before
    // `\label{tofu-pipeline-body-end}`, LaTeX can defer a body table/figure onto p.9 above
    // Limitations even while `body_end_page == 8`.
    let effective_body_end = body_end_page.or_else(|| {
        if is_acl {
            limitations_loc
                .map(|(lp, _)| lp.saturating_sub(1))
                .filter(|&p| p >= 1)
        } else {
            None
        }
    });
    if let Some(end_p) = effective_body_end {
        for f in &floats {
            let in_appendix = detected_appendix_page.is_some_and(|ap| f.page >= ap);
            if in_appendix {
                continue;
            }
            let already_in_refs = references_start.is_some_and(|(ref_page, ref_y)| {
                f.page > ref_page || (f.page == ref_page && f.y_min > ref_y)
            });
            if already_in_refs {
                continue;
            }
            if f.page > end_p {
                blocking_errors.push(format!(
                    "layout.float_past_body_end: {} {} drifted onto p.{} past main-body end p.{} (e.g. deferred above Limitations before References); add \\FloatBarrier before \\label{{tofu-pipeline-body-end}} or move secondary floats to the Appendix",
                    f.kind, f.number, f.page, end_p
                ));
            }
        }
    }

    // Invariant 2: Cross-page float numbering must be monotonically non-decreasing per kind.
    let mut by_kind: BTreeMap<&str, Vec<&FloatPlacement>> = BTreeMap::new();
    for f in &floats {
        by_kind.entry(f.kind.as_str()).or_default().push(f);
    }
    for (kind, mut list) in by_kind {
        list.sort_by_key(|f| f.number);
        let mut prev: Option<&FloatPlacement> = None;
        for f in list {
            if let Some(p) = prev {
                if f.number > p.number && f.page < p.page {
                    blocking_errors.push(format!(
                        "layout.float_out_of_order: {kind} {} rendered on p.{} BEFORE {kind} {} on p.{}; add \\FloatBarrier or refine placement specifiers",
                        f.number, f.page, p.number, p.page
                    ));
                }
            }
            prev = Some(f);
        }
    }

    // Invariant 3: ACL/ARR exempt `Limitations` heading must not appear on body pages (p.1..=page_limit).
    if is_acl && page_limit >= 8 {
        if let Some((lim_p, _)) = limitations_loc {
            if lim_p <= page_limit {
                blocking_errors.push(format!(
                    "layout.acl_limitations_on_body_page: ACL exempt 'Limitations' heading rendered on p.{lim_p} (inside the {page_limit}-page main body); fill p.{page_limit} completely with substantive Results/Analysis/Conclusion so Limitations starts cleanly on p.{}",
                    page_limit + 1
                ));
            }
        }
    }

    // Invariant 4: Final main-body page two-column visual ink coverage.
    let target_body_end = body_end_page
        .or_else(|| references_start.map(|(rp, ry)| if ry < 220.0 && rp > 1 { rp - 1 } else { rp }))
        .map(|p| p.min(total_pages));

    let mut left_fill_opt = None;
    let mut right_fill_opt = None;
    if let Some(end_p) = target_body_end {
        if let Some(page) = pages.iter().find(|p| p.page_num == end_p) {
            let margin_top = page.height * 0.07;
            let margin_bot = page.height * 0.93;
            let usable_h = (margin_bot - margin_top).max(1.0);
            let mid_x = page.width * 0.50;

            // Cutoff y on the right/left column where exempt post-body sections begin on this page.
            let mut left_cutoff_y = margin_bot;
            let mut right_cutoff_y = margin_bot;
            for (line_idx, line) in page.lines.iter().enumerate() {
                if line.y_max < page.height * 0.05 || line.y_min > page.height * 0.95 {
                    continue;
                }
                let clean = line.text_without_margin_linenos(page.width);
                if is_post_body_exempt_heading(&clean, is_acl)
                    && !is_wrapped_heading_continuation(page, line_idx, mid_x)
                {
                    if line.x_min < mid_x {
                        left_cutoff_y = left_cutoff_y.min(line.y_min);
                        // In 2-column LaTeX, once References/exempt starts in the left column, the right column is also exempt.
                        right_cutoff_y = margin_top;
                    } else {
                        right_cutoff_y = right_cutoff_y.min(line.y_min);
                    }
                }
            }

            let is_one_col = is_single_column_venue(venue);
            let mut left_max_y = margin_top;
            let mut right_max_y = margin_top;
            for line in &page.lines {
                if line.y_max < margin_top || line.y_min > margin_bot {
                    continue;
                }
                let words: Vec<&BboxWord> = line
                    .words
                    .iter()
                    .filter(|w| !is_acl_margin_lineno(w, page.width))
                    .collect();
                if words.is_empty() {
                    continue;
                }
                let lx0 = words.iter().map(|w| w.x_min).fold(f64::INFINITY, f64::min);
                let lx1 = words
                    .iter()
                    .map(|w| w.x_max)
                    .fold(f64::NEG_INFINITY, f64::max);
                let ly1 = words
                    .iter()
                    .map(|w| w.y_max)
                    .fold(f64::NEG_INFINITY, f64::max);
                let spans_both = is_one_col || (lx0 < page.width * 0.35 && lx1 > page.width * 0.65);
                if spans_both {
                    let cutoff = if is_one_col {
                        left_cutoff_y.min(right_cutoff_y)
                    } else {
                        left_cutoff_y
                    };
                    if line.y_min < cutoff {
                        left_max_y = left_max_y.max(ly1.min(cutoff));
                    }
                    let r_cutoff = if is_one_col { cutoff } else { right_cutoff_y };
                    if line.y_min < r_cutoff {
                        right_max_y = right_max_y.max(ly1.min(r_cutoff));
                    }
                } else if (lx0 + lx1) * 0.5 < mid_x {
                    if line.y_min < left_cutoff_y {
                        left_max_y = left_max_y.max(ly1.min(left_cutoff_y));
                    }
                } else if line.y_min < right_cutoff_y {
                    right_max_y = right_max_y.max(ly1.min(right_cutoff_y));
                }
            }

            let lf = ((left_max_y - margin_top) / usable_h).clamp(0.0, 1.0);
            let rf = ((right_max_y - margin_top) / usable_h).clamp(0.0, 1.0);
            left_fill_opt = Some((lf * 1000.0).round() / 1000.0);
            right_fill_opt = Some((rf * 1000.0).round() / 1000.0);

            // Flag severe visual underfill on the final main-body page (e.g. >35% empty or right column empty before References).
            if end_p == page_limit && (lf < 0.50 || (lf + rf) * 0.5 < 0.45) {
                blocking_errors.push(format!(
                    "layout.final_body_page_underfilled: final body page p.{end_p} visual ink coverage is sparse (left={:.0}%, right={:.0}% before References/exempt sections); deepen analysis/ablations to fill p.{end_p} cleanly",
                    lf * 100.0,
                    rf * 100.0
                ));
            } else if !is_one_col && end_p == page_limit && rf < 0.35 {
                warnings.push(format!(
                    "layout.final_body_page_right_col_light: final body page p.{end_p} right column reaches only {:.0}% before References/exempt sections",
                    rf * 100.0
                ));
            }
        }
    }

    // Invariant 5: Microscopic rendered table typography (< 4.5pt TeX \tiny floor).
    let mut table_font_samples: Vec<TableFontSample> = Vec::new();
    let mut min_table_pt: Option<f64> = None;
    for f in floats.iter().filter(|f| f.kind == "Table") {
        let Some(page) = pages.iter().find(|p| p.page_num == f.page) else {
            continue;
        };
        // Inspect tabular rows within [f.y_min + 12pt .. f.y_min + 220pt] that contain >= 3 numeric tokens
        // (characteristic of a rendered data table body, avoiding caption prose and normal paragraphs).
        let mut row_heights: Vec<f64> = Vec::new();
        for line in &page.lines {
            if line.y_min <= f.y_min + 10.0 || line.y_min > f.y_min + 240.0 {
                continue;
            }
            let body_words: Vec<&BboxWord> = line
                .words
                .iter()
                .filter(|w| !is_acl_margin_lineno(w, page.width))
                .collect();
            let numeric_tokens = body_words
                .iter()
                .filter(|w| w.text.chars().any(|c| c.is_ascii_digit()))
                .count();
            if numeric_tokens >= 3 && body_words.len() >= 4 {
                let mut hs: Vec<f64> = body_words
                    .iter()
                    .filter(|w| w.text.len() >= 2)
                    .map(|w| (w.y_max - w.y_min).max(0.0))
                    .filter(|h| *h > 0.5)
                    .collect();
                if let Some(m) = median(&mut hs) {
                    row_heights.push(m);
                }
            }
        }
        if row_heights.len() >= 3 {
            if let Some(med_h) = median(&mut row_heights) {
                let rounded = (med_h * 100.0).round() / 100.0;
                min_table_pt = Some(min_table_pt.map_or(rounded, |cur| cur.min(rounded)));
                table_font_samples.push(TableFontSample {
                    page: f.page,
                    label: format!("Table {}", f.number),
                    median_height_pt: rounded,
                    sampled_lines: row_heights.len(),
                });
                if med_h < MIN_TABLE_FONT_HEIGHT_PT {
                    blocking_errors.push(format!(
                        "layout.microscopic_table_font: Table {} on p.{} renders at {:.2}pt median text height (< {:.1}pt TeX \\tiny legibility floor, likely over-shrunk by \\resizebox); split columns or move detailed sub-columns to the Appendix",
                        f.number, f.page, med_h, MIN_TABLE_FONT_HEIGHT_PT
                    ));
                }
            }
        }
    }

    let passed = blocking_errors.is_empty();
    PdfLayoutPhysicsAudit {
        active: true,
        passed,
        total_pages,
        references_start_page: references_start.map(|(p, _)| p),
        limitations_page: limitations_loc.map(|(p, _)| p),
        appendix_start_page: detected_appendix_page,
        final_body_page: target_body_end,
        final_body_left_fill: left_fill_opt,
        final_body_right_fill: right_fill_opt,
        min_table_font_pt: min_table_pt,
        float_placements: floats,
        table_font_samples,
        blocking_errors,
        warnings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_word(x0: f64, y0: f64, x1: f64, y1: f64, t: &str) -> String {
        format!(r#"<word xMin="{x0:.2}" yMin="{y0:.2}" xMax="{x1:.2}" yMax="{y1:.2}">{t}</word>"#)
    }

    fn mk_line(x0: f64, y0: f64, x1: f64, y1: f64, words: &[(&str, f64, f64)]) -> String {
        let ws: Vec<String> = words
            .iter()
            .map(|(t, wx0, wx1)| mk_word(*wx0, y0, *wx1, y1, t))
            .collect();
        format!(
            "<line xMin=\"{x0:.2}\" yMin=\"{y0:.2}\" xMax=\"{x1:.2}\" yMax=\"{y1:.2}\">\n{}\n</line>",
            ws.join("\n")
        )
    }

    #[test]
    fn catches_algorithm_drifting_into_references_and_acl_limitations_on_page8() {
        let mut pages_xml = String::new();
        for _p in 1..=7 {
            pages_xml.push_str(&format!(
                "<page width=\"600.0\" height=\"800.0\">\n{}\n</page>\n",
                mk_line(
                    70.0,
                    100.0,
                    260.0,
                    110.0,
                    &[("Body", 70.0, 110.0), ("text", 115.0, 150.0)]
                )
            ));
        }
        // Page 8: Limitations sneaks onto bottom of page 8
        pages_xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n{}\n</page>\n",
            mk_line(
                70.0,
                680.0,
                260.0,
                690.0,
                &[("Conclusion", 70.0, 130.0), ("ends", 135.0, 170.0)]
            ),
            mk_line(
                320.0,
                600.0,
                520.0,
                610.0,
                &[("More", 320.0, 355.0), ("text", 360.0, 400.0)]
            ),
            mk_line(320.0, 640.0, 400.0, 652.0, &[("Limitations", 320.0, 400.0)]),
        ));
        // Page 9: References + Algorithm 1 drifting inside References
        pages_xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n</page>\n",
            mk_line(70.0, 80.0, 150.0, 92.0, &[("References", 70.0, 150.0)]),
            mk_line(
                70.0,
                120.0,
                260.0,
                130.0,
                &[
                    ("Algorithm", 70.0, 125.0),
                    ("1", 130.0, 138.0),
                    ("Foata:", 142.0, 180.0)
                ]
            ),
        ));
        let xml = format!("<doc>{pages_xml}</doc>");
        let audit = audit_bbox_xml_layout_physics(&xml, "ACL 2027", 8, Some(8), None);
        assert!(!audit.passed);
        assert!(
            audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("layout.float_in_references")),
            "expected float_in_references: {:?}",
            audit.blocking_errors
        );
        assert!(
            audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("layout.acl_limitations_on_body_page")),
            "expected acl_limitations_on_body_page: {:?}",
            audit.blocking_errors
        );
    }

    #[test]
    fn catches_out_of_order_tables_and_microscopic_resizebox_table_font() {
        let mut xml = String::from("<doc>");
        // Page 1: Table 2 with normal 8pt rows
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n</page>\n",
            mk_line(
                70.0,
                100.0,
                220.0,
                109.0,
                &[
                    ("Table", 70.0, 100.0),
                    ("2:", 104.0, 114.0),
                    ("Main", 118.0, 150.0)
                ]
            ),
        ));
        // Page 2: Table 1 (inverted!) with microscopic 3.6pt rows
        let mut p2 = String::new();
        p2.push_str(&mk_line(
            70.0,
            100.0,
            220.0,
            109.0,
            &[
                ("Table", 70.0, 100.0),
                ("1:", 104.0, 114.0),
                ("Tiny", 118.0, 150.0),
            ],
        ));
        for r in 0..4 {
            let y0 = 120.0 + (r as f64) * 6.0;
            let y1 = y0 + 3.6;
            p2.push_str(&mk_line(
                70.0,
                y0,
                500.0,
                y1,
                &[
                    ("Arm", 70.0, 95.0),
                    ("0.91", 110.0, 130.0),
                    ("0.88", 140.0, 160.0),
                    ("0.77", 170.0, 190.0),
                ],
            ));
        }
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">{p2}</page></doc>"
        ));
        let audit = audit_bbox_xml_layout_physics(&xml, "ICML 2027", 8, Some(2), None);
        assert!(!audit.passed);
        assert!(
            audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("layout.float_out_of_order")),
            "expected float_out_of_order: {:?}",
            audit.blocking_errors
        );
        assert!(
            audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("layout.microscopic_table_font")),
            "expected microscopic_table_font: {:?}",
            audit.blocking_errors
        );
    }

    #[test]
    fn clean_balanced_eight_page_acl_paper_passes_all_physics_gates() {
        let mut xml = String::from("<doc>");
        for _p in 1..=7 {
            xml.push_str(&format!(
                "<page width=\"600.0\" height=\"800.0\">\n{}\n</page>\n",
                mk_line(
                    70.0,
                    100.0,
                    260.0,
                    109.0,
                    &[("Section", 70.0, 110.0), ("body", 115.0, 145.0)]
                )
            ));
        }
        // Page 8: full left & right columns down to y=720 (~94% of usable height)
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n</page>\n",
            mk_line(
                70.0,
                710.0,
                260.0,
                720.0,
                &[("Left", 70.0, 100.0), ("bottom", 105.0, 150.0)]
            ),
            mk_line(
                320.0,
                700.0,
                520.0,
                710.0,
                &[("Conclusion", 320.0, 380.0), ("end.", 385.0, 410.0)]
            ),
        ));
        // Page 9: Limitations cleanly starts on p.9 + References
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n</page></doc>",
            mk_line(70.0, 80.0, 150.0, 92.0, &[("Limitations", 70.0, 150.0)]),
            mk_line(70.0, 220.0, 150.0, 232.0, &[("References", 70.0, 150.0)]),
        ));
        let audit = audit_bbox_xml_layout_physics(&xml, "ACL 2027", 8, Some(8), None);
        assert!(
            audit.passed,
            "unexpected errors: {:?}",
            audit.blocking_errors
        );
        assert_eq!(audit.limitations_page, Some(9));
        assert!(audit.final_body_left_fill.unwrap_or(0.0) > 0.90);
        assert!(audit.final_body_right_fill.unwrap_or(0.0) > 0.90);
    }

    #[test]
    fn icml_wrapped_discussion_and_limitations_heading_does_not_clip_body_fill() {
        let mut xml = String::from("<doc>");
        for _p in 1..=7 {
            xml.push_str(&format!(
                "<page width=\"600.0\" height=\"800.0\">\n{}\n</page>\n",
                mk_line(
                    70.0,
                    100.0,
                    260.0,
                    109.0,
                    &[("Section", 70.0, 110.0), ("body", 115.0, 145.0)]
                )
            ));
        }
        // Page 8 (ICML): wrapped "6. Discussion, Practical Prescription, and\nLimitations" at y=580 in left col,
        // body continues to bottom of left col (y=720) and right col (y=580) before Impact Statement (y=600).
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n{}\n{}\n{}\n</page>\n",
            mk_line(
                70.0,
                565.0,
                260.0,
                577.0,
                &[
                    ("6.", 70.0, 80.0),
                    ("Discussion,", 85.0, 150.0),
                    ("and", 155.0, 180.0)
                ]
            ),
            mk_line(70.0, 581.0, 150.0, 593.0, &[("Limitations", 70.0, 150.0)]),
            mk_line(
                70.0,
                710.0,
                260.0,
                720.0,
                &[("Left", 70.0, 100.0), ("bottom", 105.0, 150.0)]
            ),
            mk_line(
                320.0,
                565.0,
                520.0,
                575.0,
                &[("Right", 320.0, 360.0), ("body.", 365.0, 410.0)]
            ),
            mk_line(
                320.0,
                600.0,
                440.0,
                612.0,
                &[("Impact", 320.0, 365.0), ("Statement", 370.0, 440.0)]
            ),
        ));
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n</page></doc>",
            mk_line(70.0, 80.0, 150.0, 92.0, &[("References", 70.0, 150.0)]),
        ));
        let audit = audit_bbox_xml_layout_physics(&xml, "ICML 2027", 8, Some(8), None);
        assert!(
            audit.passed,
            "ICML wrapped Limitations heading must not clip body fill: {:?}",
            audit.blocking_errors
        );
        assert_eq!(audit.limitations_page, None);
        assert!(audit.final_body_left_fill.unwrap_or(0.0) > 0.90);
        assert!(audit.final_body_right_fill.unwrap_or(0.0) > 0.70);
    }

    #[test]
    fn acl_deferred_body_float_above_limitations_blocks_with_float_past_body_end() {
        let mut xml = String::from("<doc>");
        for _p in 1..=7 {
            xml.push_str(&format!(
                "<page width=\"600.0\" height=\"800.0\">\n{}\n</page>\n",
                mk_line(
                    70.0,
                    100.0,
                    260.0,
                    109.0,
                    &[("Section", 70.0, 110.0), ("body", 115.0, 145.0)]
                )
            ));
        }
        // Page 8: full main body ending cleanly on p.8
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n</page>\n",
            mk_line(
                70.0,
                710.0,
                260.0,
                720.0,
                &[("Left", 70.0, 100.0), ("bottom", 105.0, 150.0)]
            ),
            mk_line(
                320.0,
                700.0,
                520.0,
                710.0,
                &[("Conclusion", 320.0, 380.0), ("end.", 385.0, 410.0)]
            ),
        ));
        // Page 9: Table 3 deferred by LaTeX above Limitations (before References on p.10)
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n</page>\n",
            mk_line(
                70.0,
                90.0,
                260.0,
                100.0,
                &[
                    ("Table", 70.0, 100.0),
                    ("3:", 105.0, 118.0),
                    ("Deferred", 122.0, 175.0)
                ]
            ),
            mk_line(70.0, 220.0, 150.0, 232.0, &[("Limitations", 70.0, 150.0)]),
        ));
        // Page 10: References; Page 11: Appendix with Table 4 (must NOT fail)
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n</page>\n",
            mk_line(70.0, 80.0, 150.0, 92.0, &[("References", 70.0, 150.0)]),
        ));
        xml.push_str(&format!(
            "<page width=\"600.0\" height=\"800.0\">\n{}\n{}\n</page></doc>",
            mk_line(70.0, 80.0, 150.0, 92.0, &[("Appendix", 70.0, 150.0)]),
            mk_line(
                70.0,
                130.0,
                260.0,
                140.0,
                &[
                    ("Table", 70.0, 100.0),
                    ("4:", 105.0, 118.0),
                    ("Appendix", 122.0, 175.0)
                ]
            ),
        ));
        let audit = audit_bbox_xml_layout_physics(&xml, "ACL 2027", 8, Some(8), Some(11));
        assert!(!audit.passed);
        assert!(
            audit
                .blocking_errors
                .iter()
                .any(|e| e.contains("layout.float_past_body_end") && e.contains("Table 3")),
            "expected layout.float_past_body_end for Table 3, got {:?}",
            audit.blocking_errors
        );
        assert!(
            !audit.blocking_errors.iter().any(|e| e.contains("Table 4")),
            "appendix Table 4 must not trigger float_past_body_end"
        );
    }

    #[cfg(unix)]
    #[test]
    fn audit_pdf_file_layout_physics_rejects_symlinks_passes_double_dash_and_bounds_process() {
        use std::os::unix::fs::{symlink, PermissionsExt};
        use std::time::{Duration, Instant};

        let dir = tempfile::tempdir().expect("tempdir");
        let real_pdf = dir.path().join("-weird.pdf");
        std::fs::write(&real_pdf, b"%PDF-1.4\n%%EOF\n").expect("write pdf");
        let sym_pdf = dir.path().join("link.pdf");
        symlink(&real_pdf, &sym_pdf).expect("symlink");

        // Fake pdftotext that verifies `-bbox-layout -- <path> -` and emits minimal valid XML.
        let fake_ok = dir.path().join("fake-pdftotext-ok");
        std::fs::write(
            &fake_ok,
            "#!/bin/sh\n\
             if [ \"$1\" != \"-bbox-layout\" ] || [ \"$2\" != \"--\" ] || [ \"$4\" != \"-\" ]; then exit 2; fi\n\
             printf '<doc><page width=\"600\" height=\"800\"><line><word xMin=\"70\" yMin=\"80\" xMax=\"120\" yMax=\"90\">Hello</word></line></page></doc>'\n",
        )
        .expect("write fake ok");
        std::fs::set_permissions(&fake_ok, std::fs::Permissions::from_mode(0o755)).unwrap();

        // 1. Symlink PDF is rejected without even spawning pdftotext.
        assert!(
            audit_pdf_file_layout_physics_with(
                fake_ok.to_str().unwrap(),
                &sym_pdf,
                "ICML 2026",
                8,
                None,
                None,
                Duration::from_secs(2),
                64 * 1024,
            )
            .is_none(),
            "symlink PDF must be rejected"
        );

        // 2. Leading-dash filename succeeds safely via `--` terminator.
        let ok = audit_pdf_file_layout_physics_with(
            fake_ok.to_str().unwrap(),
            &real_pdf,
            "ICML 2026",
            8,
            None,
            None,
            Duration::from_secs(2),
            64 * 1024,
        );
        assert!(ok.is_some(), "leading-dash PDF must pass via `--`");

        // 3. Oversized stdout fails closed on truncation.
        let truncated = audit_pdf_file_layout_physics_with(
            fake_ok.to_str().unwrap(),
            &real_pdf,
            "ICML 2026",
            8,
            None,
            None,
            Duration::from_secs(2),
            16,
        );
        assert!(truncated.is_none(), "truncated stdout must fail closed");

        // 4. Hung pdftotext times out promptly and kills process group.
        let fake_slow = dir.path().join("fake-pdftotext-slow");
        std::fs::write(&fake_slow, "#!/bin/sh\n/bin/sleep 5\n").expect("write slow");
        std::fs::set_permissions(&fake_slow, std::fs::Permissions::from_mode(0o755)).unwrap();
        let start = Instant::now();
        let slow_res = audit_pdf_file_layout_physics_with(
            fake_slow.to_str().unwrap(),
            &real_pdf,
            "ICML 2026",
            8,
            None,
            None,
            Duration::from_millis(80),
            64 * 1024,
        );
        assert!(slow_res.is_none());
        assert!(
            start.elapsed() < Duration::from_millis(1200),
            "hung pdftotext must time out promptly: {:?}",
            start.elapsed()
        );
    }
}
