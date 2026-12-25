//! Region-scoped HTML/SVG patching (`data-region="..."`) and deterministic
//! zero-LLM CSS layout micro-repairs.
//!
//! Enables paper figure workshops and freeform vector slides to surgically patch
//! ONLY failing `data-region` panels while preserving passing regions byte-for-byte,
//! and repairs minor deterministic DOM findings (clipping, overflow, font floor)
//! before escalating to a full model rewrite.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};

use crate::dom_qa::UnifiedDomAudit;

/// Byte range of one `data-region="<id>"` element in an HTML/SVG document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionSlice {
    pub region_id: String,
    pub tag_name: String,
    pub start: usize,
    pub end: usize,
}

/// One surgical patch targeting a named `data-region` or CSS override block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionPatch {
    pub region_id: String,
    /// Complete replacement outer HTML/SVG markup for that region element.
    pub replacement_html: String,
}

/// Outcome of applying targeted region patches to an HTML/SVG source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegionPatchReceipt {
    pub html: String,
    pub applied_regions: Vec<String>,
    pub missing_regions: Vec<String>,
}

const VOID_HTML_TAGS: &[&str] = &[
    "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source",
    "track", "wbr",
];

fn find_tag_close(bytes: &[u8], open_lt: usize) -> Option<usize> {
    let mut i = open_lt + 1;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == q {
                quote = None;
            }
        } else if b == b'"' || b == b'\'' {
            quote = Some(b);
        } else if b == b'>' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// If `html[lt..]` begins an HTML comment, CDATA section, processing instruction,
/// or `<!...>` declaration, return the byte index immediately after its closing
/// delimiter so quotes/tags inside it are skipped without entering attribute scanning.
fn skip_non_element_markup(html: &str, lt: usize) -> Option<usize> {
    let rest = &html[lt..];
    if let Some(after) = rest.strip_prefix("<!--") {
        return Some(match after.find("-->") {
            Some(rel) => lt + 4 + rel + 3,
            None => html.len(),
        });
    }
    if let Some(after) = rest.strip_prefix("<![CDATA[") {
        return Some(match after.find("]]>") {
            Some(rel) => lt + 9 + rel + 3,
            None => html.len(),
        });
    }
    if let Some(after) = rest.strip_prefix("<?") {
        return Some(match after.find("?>") {
            Some(rel) => lt + 2 + rel + 2,
            None => html.len(),
        });
    }
    if rest.starts_with("<!") {
        return Some(match find_tag_close(html.as_bytes(), lt) {
            Some(gt) => gt + 1,
            None => html.len(),
        });
    }
    None
}

fn is_raw_text_tag(tag_name: &str) -> bool {
    tag_name.eq_ignore_ascii_case("script") || tag_name.eq_ignore_ascii_case("style")
}

/// Find the matching `</script>` or `</style>` closing tag for a raw-text element
/// without interpreting quotes or `<...>` sequences inside its body.
fn find_raw_text_close(html: &str, from: usize, tag_name: &str) -> Option<(usize, usize)> {
    let bytes = html.as_bytes();
    let tag_len = tag_name.len();
    let mut scan = from;
    while let Some(rel) = html[scan..].find("</") {
        let close_lt = scan + rel;
        let name_start = close_lt + 2;
        let name_end = name_start + tag_len;
        if name_end <= bytes.len() && html[name_start..name_end].eq_ignore_ascii_case(tag_name) {
            let next_ok = bytes
                .get(name_end)
                .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/');
            if next_ok {
                if let Some(gt_rel) = html[name_end..].find('>') {
                    return Some((close_lt, name_end + gt_rel + 1));
                }
                return None;
            }
        }
        scan = close_lt + 2;
    }
    None
}

fn extract_tag_name(open_tag: &str) -> Option<String> {
    let rest = open_tag.strip_prefix('<')?.trim_start();
    if rest.starts_with('/') || rest.starts_with('!') || rest.starts_with('?') {
        return None;
    }
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
        .collect();
    if name.is_empty() {
        None
    } else {
        Some(name.to_ascii_lowercase())
    }
}

fn extract_attr_value(open_tag: &str, attr_name: &str) -> Option<String> {
    let inner = open_tag
        .strip_prefix('<')?
        .strip_suffix('>')?
        .trim_end_matches('/')
        .trim();
    let bytes = inner.as_bytes();
    let mut i = 0usize;
    // Skip tag name.
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let name_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let name = &inner[name_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            let val = if bytes[i] == b'"' || bytes[i] == b'\'' {
                let quote = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                let slice = &inner[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                slice
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                &inner[val_start..i]
            };
            if name.eq_ignore_ascii_case(attr_name) {
                let trimmed = val.trim();
                return (!trimmed.is_empty()).then(|| trimmed.to_string());
            }
        }
    }
    None
}

/// Locate all balanced elements carrying `data-region="..."` in `html`,
/// skipping HTML comments, CDATA sections, processing instructions, and
/// raw-text `<script>`/`<style>` element bodies.
pub fn extract_regions(html: &str) -> Vec<RegionSlice> {
    let bytes = html.as_bytes();
    let mut regions = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = html[cursor..].find('<') {
        let lt = cursor + rel;
        if let Some(after) = skip_non_element_markup(html, lt) {
            cursor = after;
            continue;
        }
        let Some(gt) = find_tag_close(bytes, lt) else {
            break;
        };
        let open_tag = &html[lt..=gt];
        cursor = gt + 1;

        let Some(tag_name) = extract_tag_name(open_tag) else {
            continue;
        };
        let self_closing =
            open_tag.trim_end().ends_with("/>") || VOID_HTML_TAGS.contains(&tag_name.as_str());

        let Some(region_id) = extract_attr_value(open_tag, "data-region") else {
            if !self_closing && is_raw_text_tag(&tag_name) {
                cursor = match find_raw_text_close(html, gt + 1, &tag_name) {
                    Some((_, end_idx)) => end_idx,
                    None => html.len(),
                };
            }
            continue;
        };

        if self_closing {
            regions.push(RegionSlice {
                region_id,
                tag_name,
                start: lt,
                end: gt + 1,
            });
            continue;
        }

        if is_raw_text_tag(&tag_name) {
            if let Some((_, end_idx)) = find_raw_text_close(html, gt + 1, &tag_name) {
                regions.push(RegionSlice {
                    region_id,
                    tag_name,
                    start: lt,
                    end: end_idx,
                });
                cursor = end_idx;
            } else {
                cursor = html.len();
            }
            continue;
        }

        // Balance nested tags of the same tag name to find the exact closing tag.
        let mut depth = 1usize;
        let mut scan = gt + 1;
        let mut found_end = None;
        while let Some(r2) = html[scan..].find('<') {
            let t_lt = scan + r2;
            if let Some(after) = skip_non_element_markup(html, t_lt) {
                scan = after;
                continue;
            }
            let Some(t_gt) = find_tag_close(bytes, t_lt) else {
                break;
            };
            let snippet = &html[t_lt..=t_gt];
            scan = t_gt + 1;
            let inner = snippet[1..snippet.len() - 1].trim();
            if let Some(close_rest) = inner.strip_prefix('/') {
                let close_name: String = close_rest
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
                    .collect();
                if close_name.eq_ignore_ascii_case(&tag_name) {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        found_end = Some(t_gt + 1);
                        break;
                    }
                }
            } else if !inner.starts_with('!') && !inner.starts_with('?') {
                let open_name: String = inner
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
                    .collect();
                let is_self = inner.ends_with('/')
                    || VOID_HTML_TAGS.contains(&open_name.to_ascii_lowercase().as_str());
                if !is_self && is_raw_text_tag(&open_name) {
                    scan = match find_raw_text_close(html, t_gt + 1, &open_name) {
                        Some((_, end_idx)) => end_idx,
                        None => html.len(),
                    };
                } else if open_name.eq_ignore_ascii_case(&tag_name) && !is_self {
                    depth += 1;
                }
            }
        }
        if let Some(end_idx) = found_end {
            regions.push(RegionSlice {
                region_id,
                tag_name,
                start: lt,
                end: end_idx,
            });
        }
    }
    regions
}

/// Apply one or more targeted `data-region` replacements (plus optional CSS rules)
/// without disturbing untouched regions.
///
/// Returns `Err(...)` if two or more requested patches target overlapping or duplicate
/// byte spans rather than silently dropping any patch.
pub fn apply_region_patches(
    html: &str,
    patches: &[RegionPatch],
    extra_css: Option<&str>,
) -> Result<RegionPatchReceipt, String> {
    let slices = extract_regions(html);
    let mut replacements: Vec<(usize, usize, String, String)> = Vec::new();
    let mut missing = Vec::new();

    for patch in patches {
        let rid = patch.region_id.trim();
        if rid.is_empty() || patch.replacement_html.trim().is_empty() {
            continue;
        }
        if let Some(sl) = slices.iter().find(|s| s.region_id == rid) {
            if sl.start >= sl.end || sl.end > html.len() {
                return Err(format!(
                    "invalid byte span {}..{} for region '{}'",
                    sl.start, sl.end, rid
                ));
            }
            replacements.push((
                sl.start,
                sl.end,
                rid.to_string(),
                patch.replacement_html.clone(),
            ));
        } else {
            missing.push(rid.to_string());
        }
    }

    // Explicitly detect overlapping (including nested parent/child or duplicate) patches
    // before mutating so no patch is ever silently dropped.
    replacements.sort_by_key(|a| (a.0, a.1));
    let mut overlaps = Vec::new();
    let mut active_end = 0usize;
    let mut active_span = (0usize, 0usize);
    let mut active_rid = String::new();
    for (start, end, rid, _) in &replacements {
        if *start < active_end {
            overlaps.push(format!(
                "'{}' ({start}..{end}) overlaps '{}' ({}..{})",
                rid, active_rid, active_span.0, active_span.1
            ));
        }
        if *end > active_end {
            active_end = *end;
            active_span = (*start, *end);
            active_rid = rid.clone();
        }
    }
    if !overlaps.is_empty() {
        return Err(format!(
            "overlapping region patches cannot be applied simultaneously: {}",
            overlaps.join("; ")
        ));
    }

    // All spans are pairwise disjoint; apply from highest offset downward.
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = html.to_string();
    let mut applied = Vec::new();
    for (start, end, rid, rep) in replacements {
        out.replace_range(start..end, &rep);
        applied.push(rid);
    }
    applied.reverse();

    if let Some(css) = extra_css.map(str::trim).filter(|s| !s.is_empty()) {
        out = inject_css_override(&out, "tofu-region-patch-css", css);
    }

    Ok(RegionPatchReceipt {
        html: out,
        applied_regions: applied,
        missing_regions: missing,
    })
}

/// Locate the root opening `<svg ...>` tag `(lt, gt, self_closing)` when `doc` is a
/// raw SVG document (optionally preceded by UTF-8 BOM, XML declaration, comments, or DOCTYPE).
fn find_raw_svg_root_open_tag(doc: &str) -> Option<(usize, usize, bool)> {
    let bytes = doc.as_bytes();
    let mut cursor = if doc.starts_with('\u{feff}') { 3 } else { 0 };
    while cursor < bytes.len() {
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if cursor >= bytes.len() || bytes[cursor] != b'<' {
            return None;
        }
        if let Some(after) = skip_non_element_markup(doc, cursor) {
            cursor = after;
            continue;
        }
        let gt = find_tag_close(bytes, cursor)?;
        let open_tag = &doc[cursor..=gt];
        let tag_name = extract_tag_name(open_tag)?;
        if tag_name.eq_ignore_ascii_case("svg") {
            let self_closing = open_tag.trim_end().ends_with("/>");
            return Some((cursor, gt, self_closing));
        }
        return None;
    }
    None
}

fn neutralize_html_style_close(css: &str) -> String {
    let lower = css.to_ascii_lowercase();
    if !lower.contains("</style") {
        return css.to_string();
    }
    let mut out = String::with_capacity(css.len() + 8);
    let mut cursor = 0usize;
    while let Some(rel) = lower[cursor..].find("</style") {
        let hit = cursor + rel;
        out.push_str(&css[cursor..hit]);
        out.push_str("<\\/");
        out.push_str(&css[hit + 2..hit + 7]);
        cursor = hit + 7;
    }
    out.push_str(&css[cursor..]);
    out
}

/// Inject a scoped `<style id="...">` block into HTML (before `</head>`, or prepended)
/// or into raw SVG (immediately inside the root `<svg ...>` element, never before
/// `<?xml` or `<svg>`).
pub fn inject_css_override(html: &str, style_id: &str, css: &str) -> String {
    let safe_id = tofu_bytes_util::html_escape(style_id);
    if let Some((_lt, gt, self_closing)) = find_raw_svg_root_open_tag(html) {
        let safe_css = css.replace("]]>", "]]]]><![CDATA[>");
        let block = format!("<style id=\"{safe_id}\"><![CDATA[\n{safe_css}\n]]></style>\n");
        if self_closing {
            // Replace trailing `/>` with `>{block}</svg>`.
            let slash_pos = html[..gt].rfind('/').unwrap_or(gt);
            let mut out = String::with_capacity(html.len() + block.len() + 8);
            out.push_str(&html[..slash_pos]);
            out.push('>');
            out.push_str(&block);
            out.push_str("</svg>");
            out.push_str(&html[gt + 1..]);
            return out;
        }
        let mut out = String::with_capacity(html.len() + block.len());
        out.push_str(&html[..=gt]);
        out.push_str(&block);
        out.push_str(&html[gt + 1..]);
        return out;
    }

    let safe_css = neutralize_html_style_close(css);
    let block = format!("<style id=\"{safe_id}\">\n{safe_css}\n</style>\n");
    let lower = html.to_ascii_lowercase();
    if let Some(pos) = lower.rfind("</head>") {
        let mut out = String::with_capacity(html.len() + block.len());
        out.push_str(&html[..pos]);
        out.push_str(&block);
        out.push_str(&html[pos..]);
        out
    } else {
        format!("{block}{html}")
    }
}

/// Zero-LLM deterministic CSS micro-repair pass for minor DOM layout findings
/// (`dom.text_clipped`, `dom.canvas_overflow`, `dom.font_below_floor`).
/// Returns `Some((repaired_html, applied_fixes))` when deterministic CSS rules can
/// directly relieve the finding without regenerating the HTML through a model.
pub fn apply_deterministic_css_repairs(
    html: &str,
    audit: &UnifiedDomAudit,
    min_font_pt: f64,
) -> Option<(String, Vec<String>)> {
    if audit.passed {
        return None;
    }
    let mut rules = Vec::new();
    let mut applied = Vec::new();

    if audit.clipped_count > 0 || audit.overflow_count > 0 {
        rules.push(
            "html, body { box-sizing: border-box; } \
             body * { overflow-wrap: anywhere; word-break: break-word; min-width: 0; } \
             [data-region] { box-sizing: border-box; max-width: 100%; }"
                .to_string(),
        );
        applied.push("enabled safe text wrapping and region max-width containment".to_string());
    }
    if let Some(mn) = audit.telemetry.min_font_pt {
        if mn + 0.05 < min_font_pt {
            rules.push(format!(
                "body, body div, body span, body p, body td, body th, body li {{ font-size: max(1em, {min_font_pt:.1}pt); }}"
            ));
            applied.push(format!(
                "raised computed font floor to >= {min_font_pt:.1}pt"
            ));
        }
    }

    if rules.is_empty() {
        return None;
    }
    let css = rules.join("\n");
    Some((
        inject_css_override(html, "tofu-deterministic-layout-repair", &css),
        applied,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patches_only_targeted_data_region_preserving_siblings() {
        let html = r#"<html><head></head><body>
          <div data-region="panel_a"><div>Keep A</div></div>
          <div data-region="panel_b"><div>Old B</div></div>
        </body></html>"#;
        let regions = extract_regions(html);
        assert_eq!(regions.len(), 2);
        assert_eq!(regions[0].region_id, "panel_a");
        assert_eq!(regions[1].region_id, "panel_b");

        let receipt = apply_region_patches(
            html,
            &[RegionPatch {
                region_id: "panel_b".into(),
                replacement_html: r#"<div data-region="panel_b"><div>Fixed B</div></div>"#.into(),
            }],
            Some(".fixed { color: #1D4E6E; }"),
        )
        .expect("patch ok");
        assert_eq!(receipt.applied_regions, vec!["panel_b"]);
        assert!(receipt.missing_regions.is_empty());
        assert!(receipt.html.contains("Keep A"));
        assert!(receipt.html.contains("Fixed B"));
        assert!(!receipt.html.contains("Old B"));
        assert!(receipt.html.contains("tofu-region-patch-css"));
    }

    #[test]
    fn skips_comments_with_apostrophes_and_script_bodies_when_scanning() {
        let html = r#"<html><head></head><body>
          <!-- don't let this apostrophe or </div> break scanning -->
          <script>
            const fake = '<div data-region="inside_script"></div>';
            if (a < b && c > d) { const s = "don't close </div>"; }
          </script>
          <div data-region="real_panel">
            <!-- don't end early </div> -->
            <script>const x = "</div>";</script>
            <span>Old Content</span>
          </div>
        </body></html>"#;

        let regions = extract_regions(html);
        assert_eq!(regions.len(), 1);
        assert_eq!(regions[0].region_id, "real_panel");

        let receipt = apply_region_patches(
            html,
            &[RegionPatch {
                region_id: "real_panel".into(),
                replacement_html: r#"<div data-region="real_panel"><span>New Content</span></div>"#
                    .into(),
            }],
            None,
        )
        .expect("patch ok");
        assert_eq!(receipt.applied_regions, vec!["real_panel"]);
        assert!(receipt.html.contains("New Content"));
        assert!(!receipt.html.contains("Old Content"));
    }

    #[test]
    fn rejects_overlapping_and_duplicate_region_patches_explicitly() {
        let html = r#"<html><body>
          <div data-region="outer">
            <div data-region="inner">Child</div>
          </div>
        </body></html>"#;

        let err = apply_region_patches(
            html,
            &[
                RegionPatch {
                    region_id: "outer".into(),
                    replacement_html: r#"<div data-region="outer">New Outer</div>"#.into(),
                },
                RegionPatch {
                    region_id: "inner".into(),
                    replacement_html: r#"<div data-region="inner">New Inner</div>"#.into(),
                },
            ],
            None,
        )
        .expect_err("overlapping parent/child patches must error");
        assert!(err.contains("overlapping"), "{err}");
        assert!(err.contains("outer") && err.contains("inner"), "{err}");

        let dup_err = apply_region_patches(
            html,
            &[
                RegionPatch {
                    region_id: "inner".into(),
                    replacement_html: r#"<div data-region="inner">A</div>"#.into(),
                },
                RegionPatch {
                    region_id: "inner".into(),
                    replacement_html: r#"<div data-region="inner">B</div>"#.into(),
                },
            ],
            None,
        )
        .expect_err("duplicate patches targeting same region must error");
        assert!(dup_err.contains("overlapping"), "{dup_err}");
    }

    #[test]
    fn injects_style_inside_svg_root_for_raw_svg_documents() {
        let xml_svg = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- diagram header -->
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 200 100">
  <g data-region="node_a"><rect width="20" height="20"/></g>
</svg>"#;
        let receipt = apply_region_patches(
            xml_svg,
            &[RegionPatch {
                region_id: "node_a".into(),
                replacement_html: r#"<g data-region="node_a"><circle r="10"/></g>"#.into(),
            }],
            Some("g > circle { fill: #1D4E6E; }"),
        )
        .expect("svg patch ok");

        assert!(
            receipt.html.starts_with(r#"<?xml version="1.0""#),
            "XML declaration must stay at byte 0: {}",
            receipt.html
        );
        let svg_pos = receipt.html.find("<svg ").expect("svg open tag");
        let svg_gt = receipt.html[svg_pos..].find('>').expect("svg close gt") + svg_pos;
        let style_pos = receipt
            .html
            .find(r#"<style id="tofu-region-patch-css">"#)
            .expect("injected style");
        assert!(
            style_pos > svg_gt,
            "style block must be injected inside <svg> root: {}",
            receipt.html
        );

        let bare_svg = r#"<svg viewBox="0 0 10 10"><rect width="10" height="10"/></svg>"#;
        let styled = inject_css_override(bare_svg, "s1", "rect { fill: red; }");
        assert!(
            styled.starts_with(r#"<svg viewBox="0 0 10 10"><style id="s1">"#),
            "{styled}"
        );
    }
}
