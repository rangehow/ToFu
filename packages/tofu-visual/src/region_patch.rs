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
    let lower = open_tag.to_ascii_lowercase();
    let needle = format!("{attr_name}=");
    let pos = lower.find(&needle)?;
    let after = open_tag[pos + needle.len()..].trim_start();
    let (quote, rest) = if let Some(r) = after.strip_prefix('"') {
        ('"', r)
    } else {
        let r = after.strip_prefix('\'')?;
        ('\'', r)
    };
    let end = rest.find(quote)?;
    let val = rest[..end].trim();
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

/// Locate all balanced elements carrying `data-region="..."` in `html`.
pub fn extract_regions(html: &str) -> Vec<RegionSlice> {
    let bytes = html.as_bytes();
    let mut regions = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel) = html[cursor..].find('<') {
        let lt = cursor + rel;
        let Some(gt) = find_tag_close(bytes, lt) else {
            break;
        };
        let open_tag = &html[lt..=gt];
        cursor = gt + 1;

        let Some(tag_name) = extract_tag_name(open_tag) else {
            continue;
        };
        let Some(region_id) = extract_attr_value(open_tag, "data-region") else {
            continue;
        };

        let self_closing =
            open_tag.trim_end().ends_with("/>") || VOID_HTML_TAGS.contains(&tag_name.as_str());
        if self_closing {
            regions.push(RegionSlice {
                region_id,
                tag_name,
                start: lt,
                end: gt + 1,
            });
            continue;
        }

        // Balance nested tags of the same tag name to find the exact closing tag.
        let mut depth = 1usize;
        let mut scan = gt + 1;
        let mut found_end = None;
        while let Some(r2) = html[scan..].find('<') {
            let t_lt = scan + r2;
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
                if open_name.eq_ignore_ascii_case(&tag_name) && !is_self {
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

    // Sort descending by byte start and skip overlapping spans safely.
    replacements.sort_by_key(|a| std::cmp::Reverse(a.0));
    let mut out = html.to_string();
    let mut applied = Vec::new();
    let mut last_start = usize::MAX;
    for (start, end, rid, rep) in replacements {
        if end > last_start || end > out.len() || start > end {
            continue;
        }
        out.replace_range(start..end, &rep);
        last_start = start;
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

/// Inject a scoped `<style id="...">` block right before `</head>` (or prepend).
pub fn inject_css_override(html: &str, style_id: &str, css: &str) -> String {
    let block = format!("<style id=\"{style_id}\">\n{css}\n</style>\n");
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
}
