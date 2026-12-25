//! Unified Single-Pass DOM Layout, WCAG Contrast, Arrow-Geometry, Aesthetic
//! Restraint, and Real Layout Telemetry QA shared by Paper Figures & Slide Decks.
//!
//! Combines the sharpest deterministic checks from both legacy pipelines into
//! ONE read-only CDP `Runtime.evaluate` probe:
//! - True glyph ink-box text collision detection (Canvas 2D `measureText` ascent/descent)
//! - Text box clipping (`scrollWidth/Height > clientWidth/Height`) & canvas overflow
//! - Per-node WCAG 2.1 contrast against the actual painted opaque ancestor backdrop
//! - SVG arrow-tip CTM anchor geometry (text stabs, floating tips, deep penetration)
//! - Aesthetic restraint (Tailwind pastel card mosaics, excessive chromatic hue families)
//! - Real layout telemetry (`whitespace_ratio`, `panel_count`, `min_font_pt`, `median_font_pt`)

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Domain-specific deterministic DOM QA policy port (`PaperFigure` vs `SlidePage`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomQaPolicy {
    pub domain: String,
    pub min_font_pt: f64,
    pub max_pastel_cards: usize,
    pub max_chromatic_hues: usize,
    pub enforce_wcag_contrast: bool,
    pub enforce_arrow_anchoring: bool,
}

impl DomQaPolicy {
    /// Policy for academic CCF-A paper figures (print-width vector PDF).
    pub fn paper_figure(min_font_pt: f64) -> Self {
        Self {
            domain: "paper_figure".into(),
            min_font_pt: min_font_pt.max(4.5),
            max_pastel_cards: 4,
            max_chromatic_hues: 3,
            enforce_wcag_contrast: true,
            enforce_arrow_anchoring: true,
        }
    }

    /// Policy for widescreen presentation slides (10-foot auditorium legibility).
    pub fn slide_page(min_font_pt: f64) -> Self {
        Self {
            domain: "slide_page".into(),
            min_font_pt: min_font_pt.max(10.0),
            max_pastel_cards: 6,
            max_chromatic_hues: 4,
            enforce_wcag_contrast: true,
            enforce_arrow_anchoring: true,
        }
    }
}

/// Real measured layout telemetry extracted directly from Chromium DOM geometry
/// (replacing hardcoded estimates in paper figure receipts and slide QA).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MeasuredLayoutTelemetry {
    pub viewport_px: [u32; 2],
    pub checked_text_nodes: usize,
    pub panel_count: usize,
    pub region_ids: Vec<String>,
    pub whitespace_ratio: f64,
    pub min_font_pt: Option<f64>,
    pub median_font_pt: Option<f64>,
    pub font_scale_ratio: f64,
    pub has_table: bool,
    pub has_math_svg: bool,
    pub has_icons: bool,
}

/// Unified deterministic DOM visual audit verdict consumed by both pipelines.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UnifiedDomAudit {
    pub active: bool,
    pub passed: bool,
    pub domain: String,
    pub telemetry: MeasuredLayoutTelemetry,
    pub clipped_count: usize,
    pub overlap_pair_count: usize,
    pub overflow_count: usize,
    pub low_contrast_count: usize,
    pub arrow_misaligned_count: usize,
    pub pastel_card_count: usize,
    pub chromatic_hue_families: usize,
    pub visible_texts: Vec<String>,
    pub findings: Vec<String>,
}

/// Build the single-pass CDP `Runtime.evaluate` JS probe measuring text ink overlaps,
/// clipping, canvas overflow, WCAG 2.1 contrast, SVG arrow-tip CTM anchoring,
/// aesthetic restraint, and real canvas whitespace/panel telemetry.
pub fn build_dom_qa_js(viewport_width: u32, viewport_height: u32) -> String {
    format!(
        r#"(() => {{
  const vw = {viewport_width}, vh = {viewport_height};
  const pxToPt = 72.0 / 96.0;
  const r2 = v => Math.round(v * 100) / 100;

  function parseRgba(s) {{
    if (!s || s === 'none' || s === 'transparent') return null;
    const m = s.match(/rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)/);
    if (!m) return null;
    const a = m[4] === undefined ? 1 : parseFloat(m[4]);
    if (a < 0.05) return null;
    return [parseFloat(m[1]), parseFloat(m[2]), parseFloat(m[3]), a];
  }}
  function blendRgba(fg, bg) {{
    const a = fg[3];
    return [
      a * fg[0] + (1 - a) * bg[0],
      a * fg[1] + (1 - a) * bg[1],
      a * fg[2] + (1 - a) * bg[2],
      1
    ];
  }}
  function relLum(rgb) {{
    const ch = v => {{
      const c = v / 255;
      return c <= 0.04045 ? c / 12.92 : Math.pow((c + 0.055) / 1.055, 2.4);
    }};
    return 0.2126 * ch(rgb[0]) + 0.7152 * ch(rgb[1]) + 0.0722 * ch(rgb[2]);
  }}
  function contrastRatio(fg, bg) {{
    const eff = fg[3] < 0.99 ? blendRgba(fg, bg) : fg;
    const l1 = relLum(eff), l2 = relLum(bg);
    const hi = Math.max(l1, l2), lo = Math.min(l1, l2);
    return (hi + 0.05) / (lo + 0.05);
  }}
  function effectiveBg(el) {{
    const stack = [];
    let cur = el;
    while (cur && cur.nodeType === 1) {{
      const cs = window.getComputedStyle(cur);
      const c = parseRgba(cs.backgroundColor);
      if (c) {{
        stack.push(c);
        if (c[3] >= 0.99) break;
      }}
      cur = cur.parentElement;
    }}
    let acc = [255, 255, 255, 1];
    for (let i = stack.length - 1; i >= 0; i--) acc = blendRgba(stack[i], acc);
    return acc;
  }}
  function rgbToHsl(r, g, b) {{
    const rn = r/255, gn = g/255, bn = b/255;
    const mx = Math.max(rn, gn, bn), mn = Math.min(rn, gn, bn), l = (mx + mn) / 2, d = mx - mn;
    if (d < 1e-6) return [0, 0, l];
    const s = l > 0.5 ? d / (2 - mx - mn) : d / (mx + mn);
    let h = mx === rn ? ((gn - bn) / d + (gn < bn ? 6 : 0)) : (mx === gn ? ((bn - rn) / d + 2) : ((rn - gn) / d + 4));
    return [h * 60, s, l];
  }}
  function hueBucket(h) {{
    const x = ((h % 360) + 360) % 360;
    if (x < 25 || x >= 335) return 0;
    if (x < 75) return 1;
    if (x < 175) return 2;
    if (x < 235) return 3;
    if (x < 290) return 4;
    return 5;
  }}

  const canvasCtx = document.createElement('canvas').getContext('2d');
  const nodes = [];
  const svgPaintedShapes = [];
  let checkedTextNodes = 0;
  const clipped = [];
  const overflows = [];
  const lowContrast = [];
  const fontPts = [];
  const visibleTexts = [];
  let pastelCards = 0;
  const chromaticHues = new Set();

  // Coarse occupancy grid (64x36) for accurate non-double-counted whitespace ratio.
  const GW = 64, GH = 36;
  const occupied = new Uint8Array(GW * GH);
  function markOccupied(x0, y0, x1, y1) {{
    const cx0 = Math.max(0, Math.min(GW - 1, Math.floor((x0 / vw) * GW)));
    const cx1 = Math.max(0, Math.min(GW - 1, Math.floor((x1 / vw) * GW)));
    const cy0 = Math.max(0, Math.min(GH - 1, Math.floor((y0 / vh) * GH)));
    const cy1 = Math.max(0, Math.min(GH - 1, Math.floor((y1 / vh) * GH)));
    for (let y = cy0; y <= cy1; y++) {{
      for (let x = cx0; x <= cx1; x++) occupied[y * GW + x] = 1;
    }}
  }}

  const regionIds = [];
  const seenRegions = new Set();
  for (const rel of document.querySelectorAll('[data-region]')) {{
    const rid = (rel.getAttribute('data-region') || '').trim();
    if (rid && !seenRegions.has(rid)) {{ seenRegions.add(rid); regionIds.push(rid); }}
  }}

  let hasTable = !!document.querySelector('table');
  let hasMathSvg = !!document.querySelector('svg.fs-math, svg.fm-math, svg.tofu-math');
  let hasIcons = !!document.querySelector('svg.fs-ico');
  let structuralPanels = 0;

  const all = document.querySelectorAll('body *');
  for (const el of all) {{
    if (el.closest('defs, marker, clipPath, mask')) continue;
    const cs = window.getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) <= 0.01) continue;
    const r = el.getBoundingClientRect();
    if (r.width < 1 || r.height < 1) continue;
    const tag = el.tagName.toLowerCase();
    const inIcon = !!el.closest('svg.fs-ico');
    const isFullCanvas = r.width >= vw * 0.96 && r.height >= vh * 0.96;

    if (!inIcon && !isFullCanvas && r.width >= 30 && r.height >= 14) {{
      const col = tag === 'rect' ? parseRgba(cs.fill) : parseRgba(cs.backgroundColor);
      const borderW = parseFloat(cs.borderTopWidth) || parseFloat(cs.strokeWidth) || 0;
      if (col || borderW > 0.2) {{
        if (r.width >= vw * 0.14 && r.height >= vh * 0.14 && r.width <= vw * 0.88 && r.height <= vh * 0.88) {{
          structuralPanels++;
        }}
        markOccupied(r.left, r.top, r.right, r.bottom);
      }}
      if (col) {{
        const chroma = (Math.max(col[0], col[1], col[2]) - Math.min(col[0], col[1], col[2])) / 255;
        const [h, s, l] = rgbToHsl(col[0], col[1], col[2]);
        if (chroma >= 0.045 && s >= 0.22 && l >= 0.18 && l <= 0.96) chromaticHues.add(hueBucket(h));
        if (chroma >= 0.045 && s >= 0.25 && l >= 0.84 && l <= 0.985) pastelCards++;
      }}
    }}

    if (tag === 'img' || tag === 'image' || tag === 'svg') {{
      if (!isFullCanvas) markOccupied(r.left, r.top, r.right, r.bottom);
    }}

    if (el.namespaceURI === 'http://www.w3.org/2000/svg' && (tag === 'rect' || tag === 'circle' || tag === 'ellipse' || tag === 'polygon' || tag === 'path')) {{
      const sFill = parseRgba(cs.fill);
      if (sFill) {{
        const fo = parseFloat(cs.fillOpacity);
        const op = parseFloat(cs.opacity);
        const effAlpha = sFill[3] * (isFinite(fo) ? fo : 1) * (isFinite(op) ? op : 1);
        if (effAlpha >= 0.05) {{
          svgPaintedShapes.push({{
            svg: el.ownerSVGElement,
            x0: r.left,
            y0: r.top,
            x1: r.right,
            y1: r.bottom,
            rgba: [sFill[0], sFill[1], sFill[2], Math.min(1, effAlpha)]
          }});
        }}
      }}
    }}

    const isSvgText = tag === 'text' || tag === 'tspan';
    const hasDirectText = Array.from(el.childNodes).some(n => n.nodeType === 3 && n.textContent.trim().length > 0);
    if (isSvgText || hasDirectText) {{
      const text = (el.textContent || '').replace(/\s+/g, ' ').trim();
      if (text) {{
        checkedTextNodes++;
        if (visibleTexts.length < 400) visibleTexts.push(text.slice(0, 180));
        const fsPx = parseFloat(cs.fontSize);
        const fsPt = isFinite(fsPx) && fsPx > 0 ? fsPx * pxToPt : 0;
        if (fsPt > 0) fontPts.push(fsPt);

        // Use per-line client rects for wrapped inline elements so a multi-line
        // `<span>` flowing after an inline label does not inflate into a union
        // bounding box that falsely overlaps the preceding sibling on line 1.
        const rawRects = (!isSvgText && cs.display === 'inline')
          ? Array.from(el.getClientRects()).filter(rc => rc.width > 0.5 && rc.height > 0.5)
          : [];
        const lineRects = rawRects.length > 0 ? rawRects : [r];
        let ascentDelta = null;
        let descentDelta = null;
        if (!isSvgText && canvasCtx) {{
          try {{
            canvasCtx.font = `${{cs.fontStyle}} ${{cs.fontWeight}} ${{cs.fontSize}} ${{cs.fontFamily}}`;
            const m = canvasCtx.measureText(text.slice(0, 48));
            if (isFinite(m.actualBoundingBoxAscent) && isFinite(m.actualBoundingBoxDescent) && isFinite(m.fontBoundingBoxAscent)) {{
              ascentDelta = m.fontBoundingBoxAscent - m.actualBoundingBoxAscent;
              descentDelta = m.fontBoundingBoxAscent + m.actualBoundingBoxDescent;
            }}
          }} catch (_e) {{}}
        }}
        for (const lr of lineRects) {{
          let x0 = lr.left, y0 = lr.top, x1 = lr.right, y1 = lr.bottom;
          if (ascentDelta !== null && lr.height <= (fsPx || 12) * 1.65) {{
            y0 = Math.max(lr.top, lr.top + ascentDelta);
            y1 = Math.min(lr.bottom, lr.top + descentDelta);
          }}
          markOccupied(x0, y0, x1, y1);
          nodes.push({{ el, tag, text: text.slice(0, 32), x0, y0, x1, y1 }});
        }}

        // WCAG 2.1 contrast check against actual painted backdrop (including
        // earlier SVG shapes painted behind `<text>` in painter's order).
        const fg = isSvgText ? parseRgba(cs.fill) : parseRgba(cs.color);
        if (fg && lowContrast.length < 12) {{
          let bg = effectiveBg(el);
          if (isSvgText && el.ownerSVGElement) {{
            const cx = (r.left + r.right) / 2;
            const cy = (r.top + r.bottom) / 2;
            for (const sh of svgPaintedShapes) {{
              if (sh.svg === el.ownerSVGElement && sh.x0 <= cx && cx <= sh.x1 && sh.y0 <= cy && cy <= sh.y1) {{
                bg = blendRgba(sh.rgba, bg);
              }}
            }}
          }}
          const ratio = contrastRatio(fg, bg);
          const fw = parseInt(cs.fontWeight, 10) || 400;
          const isLarge = fsPx >= 24.0 || (fsPx >= 18.67 && fw >= 700);
          const floor = isLarge ? 3.0 : 4.5;
          if (ratio + 0.05 < floor) {{
            lowContrast.push(`${{text.slice(0, 24)}} (contrast ${{ratio.toFixed(2)}}:1 < ${{floor.toFixed(1)}}:1)`);
          }}
        }}
      }}
    }}

    if (!isSvgText && (cs.overflow === 'hidden' || cs.overflowX === 'hidden' || cs.overflowY === 'hidden')) {{
      if (el.scrollWidth > el.clientWidth + 2 || el.scrollHeight > el.clientHeight + 2) {{
        if (clipped.length < 12) clipped.push(tag + ':' + (el.textContent || '').trim().slice(0, 28));
      }}
    }}
    if (r.right > vw + 2.5 || r.bottom > vh + 2.5 || r.left < -2.5 || r.top < -2.5) {{
      if (isSvgText || hasDirectText) {{
        if (overflows.length < 12) overflows.push(tag + ':' + (el.textContent || '').trim().slice(0, 28));
      }}
    }}
  }}

  const overlaps = [];
  for (let i = 0; i < nodes.length && overlaps.length < 12; i++) {{
    for (let j = i + 1; j < nodes.length && overlaps.length < 12; j++) {{
      const a = nodes[i], b = nodes[j];
      if (a.el === b.el || a.el.contains(b.el) || b.el.contains(a.el)) continue;
      const ox = Math.min(a.x1, b.x1) - Math.max(a.x0, b.x0);
      const oy = Math.min(a.y1, b.y1) - Math.max(a.y0, b.y0);
      if (ox > 1.5 && oy > 1.5 && ox * oy > 4.0) {{
        overlaps.push(a.text + ' <-> ' + b.text);
      }}
    }}
  }}

  // SVG arrow-tip CTM anchoring check.
  const arrowIssues = [];
  const targetBoxes = [];
  for (const el of all) {{
    const t = el.tagName.toLowerCase();
    if (el.closest('svg.fs-ico, svg.fs-math, svg.fm-math')) continue;
    if (t === 'rect' || t === 'circle' || t === 'ellipse' || t === 'polygon' || t === 'text') {{
      const r = el.getBoundingClientRect();
      if (r.width >= 3 && r.height >= 3 && r.width < vw * 0.92) {{
        targetBoxes.push({{ el, tag: t, x0: r.left, y0: r.top, x1: r.right, y1: r.bottom, text: (el.textContent || '').trim().slice(0, 24) }});
      }}
    }}
  }}
  const arrowEls = document.querySelectorAll('svg line[marker-end], svg path[marker-end], svg polyline[marker-end]');
  for (const ae of arrowEls) {{
    if (ae.closest('svg.fs-ico, svg.fs-math, svg.fm-math')) continue;
    try {{
      const len = typeof ae.getTotalLength === 'function' ? ae.getTotalLength() : 0;
      if (len < 6) continue;
      const ptEnd = ae.getPointAtLength(len);
      const ctm = ae.getScreenCTM();
      if (!ctm) continue;
      const tx = ptEnd.x * ctm.a + ptEnd.y * ctm.c + ctm.e;
      const ty = ptEnd.x * ctm.b + ptEnd.y * ctm.d + ctm.f;
      let minDist = Infinity;
      let stabbedText = null;
      let deepBox = false;
      for (const tb of targetBoxes) {{
        if (tb.el === ae) continue;
        const dx = Math.max(tb.x0 - tx, 0, tx - tb.x1);
        const dy = Math.max(tb.y0 - ty, 0, ty - tb.y1);
        const dist = Math.hypot(dx, dy);
        if (dist < minDist) minDist = dist;
        if (tb.tag === 'text' && tx > tb.x0 + 1.5 && tx < tb.x1 - 1.5 && ty > tb.y0 + 1.5 && ty < tb.y1 - 1.5) {{
          stabbedText = tb.text || 'text';
        }}
        if (tb.tag === 'rect' && tb.x1 - tb.x0 >= 28 && tb.y1 - tb.y0 >= 22) {{
          const inset = Math.min(tx - tb.x0, tb.x1 - tx, ty - tb.y0, tb.y1 - ty);
          if (inset > 11) deepBox = true;
        }}
      }}
      if (stabbedText) {{
        arrowIssues.push('dom.arrow_stab_into_text: tip lands inside "' + stabbedText + '"');
      }} else if (minDist > 16) {{
        arrowIssues.push('dom.arrow_floating_tip: tip at (' + Math.round(tx) + ',' + Math.round(ty) + ') is ' + Math.round(minDist) + 'px from nearest target');
      }} else if (deepBox && minDist === 0) {{
        const nearInner = targetBoxes.some(tb => tb.tag !== 'rect' && Math.hypot(Math.max(tb.x0 - tx, 0, tx - tb.x1), Math.max(tb.y0 - ty, 0, ty - tb.y1)) <= 8);
        if (!nearInner) {{
          arrowIssues.push('dom.arrow_deep_penetration: tip penetrates >11px inside container box instead of stopping at border');
        }}
      }}
      if (arrowIssues.length >= 10) break;
    }} catch (_e) {{}}
  }}

  let occCells = 0;
  for (let i = 0; i < occupied.length; i++) occCells += occupied[i];
  const whitespaceRatio = r2(Math.max(0, Math.min(1, 1 - occCells / (GW * GH))));
  fontPts.sort((a, b) => a - b);
  const minFontPt = fontPts.length ? r2(fontPts[0]) : null;
  const medianFontPt = fontPts.length ? r2(fontPts[Math.floor(fontPts.length / 2)]) : null;
  const panelCount = regionIds.length > 0 ? regionIds.length : Math.min(structuralPanels, 12);

  return {{
    viewportPx: [vw, vh],
    checked: checkedTextNodes,
    panelCount,
    regionIds,
    whitespaceRatio,
    minFontPt,
    medianFontPt,
    hasTable,
    hasMathSvg,
    hasIcons,
    clipped,
    overlaps,
    overflows,
    lowContrast,
    arrowIssues,
    pastelCards,
    chromaticHues: chromaticHues.size,
    visibleTexts
  }};
}})()"#
    )
}

fn extract_required_str_vec(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    findings: &mut Vec<String>,
) -> Vec<String> {
    let Some(arr) = obj.get(key).and_then(Value::as_array) else {
        findings.push(format!(
            "dom.probe_malformed: missing or non-array required field `{key}`"
        ));
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(s) = item.as_str() {
            out.push(s.to_string());
        } else {
            findings.push(format!(
                "dom.probe_malformed: non-string element inside required field `{key}`"
            ));
        }
    }
    out
}

fn extract_required_u64(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    findings: &mut Vec<String>,
) -> usize {
    match obj.get(key).and_then(Value::as_u64) {
        Some(v) => v as usize,
        None => {
            findings.push(format!(
                "dom.probe_malformed: missing or non-integer required field `{key}`"
            ));
            0
        }
    }
}

fn extract_required_bool(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    findings: &mut Vec<String>,
) -> bool {
    match obj.get(key).and_then(Value::as_bool) {
        Some(v) => v,
        None => {
            findings.push(format!(
                "dom.probe_malformed: missing or non-boolean required field `{key}`"
            ));
            false
        }
    }
}

fn extract_optional_font_pt(
    obj: &serde_json::Map<String, Value>,
    key: &str,
    findings: &mut Vec<String>,
) -> Option<f64> {
    match obj.get(key) {
        None => {
            findings.push(format!(
                "dom.probe_malformed: missing required field `{key}`"
            ));
            None
        }
        Some(Value::Null) => None,
        Some(v) => match v.as_f64().filter(|n| n.is_finite() && *n > 0.0) {
            Some(n) => Some(n),
            None => {
                findings.push(format!(
                    "dom.probe_malformed: invalid numeric value for `{key}`"
                ));
                None
            }
        },
    }
}

/// Evaluate raw probe JSON returned by [`build_dom_qa_js`] under an explicit [`DomQaPolicy`].
///
/// Fails closed (`passed: false`) whenever the probe payload is empty, non-object,
/// or missing required schema fields.
pub fn evaluate_dom_qa(raw: &Value, policy: &DomQaPolicy) -> UnifiedDomAudit {
    let mut findings = Vec::new();
    let Some(obj) = raw.as_object() else {
        findings.push(
            "dom.probe_malformed: DOM QA probe returned empty or non-object JSON".to_string(),
        );
        return UnifiedDomAudit {
            active: true,
            passed: false,
            domain: policy.domain.clone(),
            telemetry: MeasuredLayoutTelemetry::default(),
            findings,
            ..UnifiedDomAudit::default()
        };
    };

    let (vp_w, vp_h) = match obj.get("viewportPx").and_then(Value::as_array) {
        Some(arr) if arr.len() == 2 => {
            let w = arr.first().and_then(Value::as_u64).unwrap_or(0) as u32;
            let h = arr.get(1).and_then(Value::as_u64).unwrap_or(0) as u32;
            if w == 0 || h == 0 {
                findings.push(
                    "dom.probe_malformed: `viewportPx` must contain positive [width, height]"
                        .to_string(),
                );
            }
            (w, h)
        }
        _ => {
            findings.push(
                "dom.probe_malformed: missing or invalid required field `viewportPx`".to_string(),
            );
            (0, 0)
        }
    };

    let checked_text_nodes = extract_required_u64(obj, "checked", &mut findings);
    let panel_count = extract_required_u64(obj, "panelCount", &mut findings);
    let region_ids = extract_required_str_vec(obj, "regionIds", &mut findings);
    let whitespace_ratio = match obj
        .get("whitespaceRatio")
        .and_then(Value::as_f64)
        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v))
    {
        Some(v) => v,
        None => {
            findings.push(
                "dom.probe_malformed: missing or out-of-range required field `whitespaceRatio`"
                    .to_string(),
            );
            0.0
        }
    };
    let min_font_pt = extract_optional_font_pt(obj, "minFontPt", &mut findings);
    let median_font_pt = extract_optional_font_pt(obj, "medianFontPt", &mut findings);
    let font_scale_ratio = match (min_font_pt, median_font_pt) {
        (Some(mn), Some(med)) if mn > 0.1 => ((med / mn) * 100.0).round() / 100.0,
        _ => 1.0,
    };

    let has_table = extract_required_bool(obj, "hasTable", &mut findings);
    let has_math_svg = extract_required_bool(obj, "hasMathSvg", &mut findings);
    let has_icons = extract_required_bool(obj, "hasIcons", &mut findings);

    let clipped = extract_required_str_vec(obj, "clipped", &mut findings);
    let overlaps = extract_required_str_vec(obj, "overlaps", &mut findings);
    let overflows = extract_required_str_vec(obj, "overflows", &mut findings);
    let low_contrast = extract_required_str_vec(obj, "lowContrast", &mut findings);
    let arrow_issues = extract_required_str_vec(obj, "arrowIssues", &mut findings);
    let visible_texts = extract_required_str_vec(obj, "visibleTexts", &mut findings);
    let pastel_card_count = extract_required_u64(obj, "pastelCards", &mut findings);
    let chromatic_hue_families = extract_required_u64(obj, "chromaticHues", &mut findings);

    for c in &clipped {
        findings.push(format!("dom.text_clipped: {c}"));
    }
    for o in &overlaps {
        findings.push(format!("dom.text_overlap: {o}"));
    }
    for ov in &overflows {
        findings.push(format!("dom.canvas_overflow: {ov}"));
    }
    if policy.enforce_wcag_contrast {
        for lc in &low_contrast {
            findings.push(format!("dom.wcag_low_contrast: {lc}"));
        }
    }
    if policy.enforce_arrow_anchoring {
        for ai in &arrow_issues {
            findings.push(ai.clone());
        }
    }
    if pastel_card_count > policy.max_pastel_cards {
        findings.push(format!(
            "dom.ai_pastel_card_mosaic: {pastel_card_count} rendered pastel-tinted boxes detected (limit <= {}); use crisp surfaces and restrained hairlines",
            policy.max_pastel_cards
        ));
    }
    if chromatic_hue_families > policy.max_chromatic_hues {
        findings.push(format!(
            "dom.excessive_accent_palette: {chromatic_hue_families} chromatic hue families rendered (limit <= {}); restrict to 1 primary accent + at most 1 semantic contrast + neutrals",
            policy.max_chromatic_hues
        ));
    }
    if let Some(pt) = min_font_pt {
        if pt + 0.05 < policy.min_font_pt {
            findings.push(format!(
                "dom.font_below_floor: computed min font {pt:.2}pt < {:.1}pt floor",
                policy.min_font_pt
            ));
        }
    }

    UnifiedDomAudit {
        active: true,
        passed: findings.is_empty(),
        domain: policy.domain.clone(),
        telemetry: MeasuredLayoutTelemetry {
            viewport_px: [vp_w, vp_h],
            checked_text_nodes,
            panel_count,
            region_ids,
            whitespace_ratio,
            min_font_pt,
            median_font_pt,
            font_scale_ratio,
            has_table,
            has_math_svg,
            has_icons,
        },
        clipped_count: clipped.len(),
        overlap_pair_count: overlaps.len(),
        overflow_count: overflows.len(),
        low_contrast_count: if policy.enforce_wcag_contrast {
            low_contrast.len()
        } else {
            0
        },
        arrow_misaligned_count: if policy.enforce_arrow_anchoring {
            arrow_issues.len()
        } else {
            0
        },
        pastel_card_count,
        chromatic_hue_families,
        visible_texts,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn evaluates_contrast_arrows_and_real_telemetry_by_domain_policy() {
        let raw = json!({
            "viewportPx": [640, 320],
            "checked": 18,
            "panelCount": 3,
            "regionIds": ["panel_a", "panel_b", "panel_c"],
            "whitespaceRatio": 0.41,
            "minFontPt": 7.5,
            "medianFontPt": 9.0,
            "hasTable": true,
            "hasMathSvg": true,
            "hasIcons": true,
            "clipped": [],
            "overlaps": [],
            "overflows": [],
            "lowContrast": ["Muted label (contrast 2.10:1 < 4.5:1)"],
            "arrowIssues": ["dom.arrow_floating_tip: tip at (100,40) is 22px from nearest target"],
            "pastelCards": 2,
            "chromaticHues": 2,
            "visibleTexts": ["Stage 1", "78.2%"]
        });

        let fig = evaluate_dom_qa(&raw, &DomQaPolicy::paper_figure(6.0));
        assert!(!fig.passed);
        assert_eq!(fig.low_contrast_count, 1);
        assert_eq!(fig.arrow_misaligned_count, 1);
        assert_eq!(fig.telemetry.panel_count, 3);
        assert!((fig.telemetry.whitespace_ratio - 0.41).abs() < 1e-6);
        assert!(fig.findings.iter().any(|f| f.contains("wcag_low_contrast")));
        assert!(fig
            .findings
            .iter()
            .any(|f| f.contains("arrow_floating_tip")));

        // Slide policy also enforces higher floor (>= 10pt), catching 7.5pt labels.
        let slide = evaluate_dom_qa(&raw, &DomQaPolicy::slide_page(12.0));
        assert!(slide
            .findings
            .iter()
            .any(|f| f.contains("dom.font_below_floor")));
    }

    #[test]
    fn fails_closed_on_empty_or_malformed_probe_json() {
        let policy = DomQaPolicy::paper_figure(6.0);

        for malformed in [
            json!({}),
            json!(null),
            json!("probe crashed"),
            json!([]),
            json!({"viewportPx": [640, 320], "checked": 1}),
            json!({
                "viewportPx": [0, 320],
                "checked": 0,
                "panelCount": 0,
                "regionIds": [],
                "whitespaceRatio": 0.5,
                "minFontPt": null,
                "medianFontPt": null,
                "hasTable": false,
                "hasMathSvg": false,
                "hasIcons": false,
                "clipped": [],
                "overlaps": [],
                "overflows": [],
                "lowContrast": [],
                "arrowIssues": [],
                "pastelCards": 0,
                "chromaticHues": 0,
                "visibleTexts": []
            }),
            json!({
                "viewportPx": [640, 320],
                "checked": 1,
                "panelCount": 1,
                "regionIds": [],
                "whitespaceRatio": 0.5,
                "minFontPt": 8.0,
                "medianFontPt": 9.0,
                "hasTable": false,
                "hasMathSvg": false,
                "hasIcons": false,
                "clipped": [{"unexpected": true}],
                "overlaps": [],
                "overflows": [],
                "lowContrast": [],
                "arrowIssues": [],
                "pastelCards": 0,
                "chromaticHues": 0,
                "visibleTexts": []
            }),
        ] {
            let audit = evaluate_dom_qa(&malformed, &policy);
            assert!(audit.active);
            assert!(
                !audit.passed,
                "malformed probe must fail closed: {malformed}"
            );
            assert!(
                audit
                    .findings
                    .iter()
                    .any(|f| f.starts_with("dom.probe_malformed:")),
                "expected dom.probe_malformed finding for {malformed}, got {:?}",
                audit.findings
            );
        }

        // Complete valid payload with zero text nodes (`minFontPt: null`) passes cleanly.
        let valid_empty_text = json!({
            "viewportPx": [640, 320],
            "checked": 0,
            "panelCount": 1,
            "regionIds": [],
            "whitespaceRatio": 0.6,
            "minFontPt": null,
            "medianFontPt": null,
            "hasTable": false,
            "hasMathSvg": false,
            "hasIcons": false,
            "clipped": [],
            "overlaps": [],
            "overflows": [],
            "lowContrast": [],
            "arrowIssues": [],
            "pastelCards": 0,
            "chromaticHues": 0,
            "visibleTexts": []
        });
        let ok_audit = evaluate_dom_qa(&valid_empty_text, &policy);
        assert!(
            ok_audit.passed,
            "unexpected findings: {:?}",
            ok_audit.findings
        );
    }
}
