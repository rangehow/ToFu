//! Unified Editable Visual Scene IR (`VisualScene`) shared across academic paper
//! figures and slide decks.
//!
//! Upgrades the legacy flat `FigureVectorScene` contract into a lossless,
//! theme-aware, region-grouped scene graph that preserves:
//! - Semantic `data-region` ownership per element (for region-scoped patching AND
//!   PowerPoint step-by-step `motion.reveal` animations),
//! - Native HTML `<table>` elements (exported as native OOXML `<a:tbl>` rather
//!   than shattered into dozens of rectangles),
//! - Semantic `PaletteTokens` mapping (`$bg`, `$ink`, `$muted`, `$primary`,
//!   `$accent`, `$hairline`) so paper figures embedded in slides restyle cleanly
//!   across light and dark themes via `restyle_slides`,
//! - Wrapped multi-line text boxes, DrawingML connectors with arrowheads, crisp
//!   inline vector SVG math/icon assets, and embedded curated raster/SVG images.

#![forbid(unsafe_code)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Semantic palette tokens bound to a `VisualScene` for theme-aware export and restyling.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaletteTokens {
    #[serde(default = "default_white")]
    pub bg: String,
    #[serde(default = "default_ink")]
    pub ink: String,
    #[serde(default = "default_muted")]
    pub muted: String,
    #[serde(default = "default_primary")]
    pub primary: String,
    #[serde(default = "default_accent")]
    pub accent: String,
    #[serde(default = "default_hairline")]
    pub hairline: String,
}

impl Default for PaletteTokens {
    fn default() -> Self {
        Self {
            bg: default_white(),
            ink: default_ink(),
            muted: default_muted(),
            primary: default_primary(),
            accent: default_accent(),
            hairline: default_hairline(),
        }
    }
}

fn default_white() -> String {
    "#FFFFFF".to_string()
}
fn default_ink() -> String {
    "#1E293B".to_string()
}
fn default_muted() -> String {
    "#64748B".to_string()
}
fn default_primary() -> String {
    "#1D4E6E".to_string()
}
fn default_accent() -> String {
    "#A83E30".to_string()
}
fn default_hairline() -> String {
    "#CBD5E1".to_string()
}

impl PaletteTokens {
    /// Construct palette tokens for one of ToFu's four academic figure palettes.
    pub fn for_academic_palette(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "nature" => Self {
                bg: "#FFFFFF".into(),
                ink: "#181C24".into(),
                muted: "#475569".into(),
                primary: "#0072B2".into(),
                accent: "#D55E00".into(),
                hairline: "#CBD5E1".into(),
            },
            "okabe_ito" | "okabe-ito" => Self {
                bg: "#FFFFFF".into(),
                ink: "#181C24".into(),
                muted: "#475569".into(),
                primary: "#0072B2".into(),
                accent: "#E69F00".into(),
                hairline: "#CBD5E1".into(),
            },
            "acl" => Self {
                bg: "#FFFFFF".into(),
                ink: "#1E293B".into(),
                muted: "#475569".into(),
                primary: "#1E40AF".into(),
                accent: "#9F1239".into(),
                hairline: "#CBD5E1".into(),
            },
            _ => Self::default(),
        }
    }

    /// Match a concrete `#RRGGBB` hex color against this palette, returning a semantic
    /// PPTD theme token (`$bg`, `$ink`, `$muted`, `$primary`, `$accent`, `$hairline`)
    /// when it matches exactly (case-insensitive).
    pub fn match_token(&self, hex: &str) -> Option<&'static str> {
        let norm = hex.trim().to_ascii_uppercase();
        if norm == self.bg.to_ascii_uppercase() {
            Some("$bg")
        } else if norm == self.ink.to_ascii_uppercase() {
            Some("$ink")
        } else if norm == self.muted.to_ascii_uppercase() {
            Some("$muted")
        } else if norm == self.primary.to_ascii_uppercase() {
            Some("$primary")
        } else if norm == self.accent.to_ascii_uppercase() {
            Some("$accent")
        } else if norm == self.hairline.to_ascii_uppercase() {
            Some("$hairline")
        } else {
            None
        }
    }

    pub fn to_pptd_colors_json(&self) -> serde_json::Value {
        serde_json::json!({
            "bg": self.bg,
            "ink": self.ink,
            "muted": self.muted,
            "primary": self.primary,
            "accent": self.accent,
            "hairline": self.hairline,
        })
    }
}

/// Named semantic region extracted from `data-region="..."` containers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualRegion {
    pub id: String,
    pub bounds_pt: [f64; 4],
    #[serde(default)]
    pub element_ids: Vec<String>,
}

/// One vector primitive in a [`VisualScene`], backwards-compatible with `FigureVectorScene`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VisualElement {
    Shape {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        shape_name: String,
        bounds_pt: [f64; 4],
        #[serde(default)]
        corner_radius_pt: Option<f64>,
        #[serde(default)]
        fill_hex: Option<String>,
        #[serde(default = "default_alpha")]
        fill_alpha: f64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fill_token: Option<String>,
        #[serde(default)]
        stroke_hex: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stroke_token: Option<String>,
        #[serde(default)]
        stroke_width_pt: f64,
        #[serde(default)]
        stroke_style: String,
        #[serde(default)]
        svg_path: Option<String>,
    },
    Connector {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        points_pt: Vec<[f64; 2]>,
        stroke_hex: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stroke_token: Option<String>,
        stroke_width_pt: f64,
        #[serde(default)]
        stroke_style: String,
        #[serde(default)]
        arrow_start: String,
        #[serde(default)]
        arrow_end: String,
    },
    Text {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        bounds_pt: [f64; 4],
        text: String,
        font_family: String,
        /// Clockwise degrees about the center of the unrotated text bounds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rotation: Option<f64>,
        font_size_pt: f64,
        #[serde(default)]
        bold: bool,
        #[serde(default)]
        italic: bool,
        color_hex: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        color_token: Option<String>,
        #[serde(default)]
        align: String,
        #[serde(default)]
        wrap: bool,
        #[serde(default = "default_line_height")]
        line_height: f64,
    },
    Table {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        bounds_pt: [f64; 4],
        #[serde(default)]
        headers: Vec<String>,
        rows: Vec<Vec<String>>,
        #[serde(default)]
        col_widths_pt: Vec<f64>,
        #[serde(default)]
        header_bg: Option<String>,
        #[serde(default)]
        header_color: Option<String>,
        #[serde(default)]
        body_bg: Option<String>,
        #[serde(default)]
        body_color: Option<String>,
        #[serde(default)]
        border_color: Option<String>,
        #[serde(default = "default_table_font_pt")]
        font_size_pt: f64,
    },
    SvgAsset {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        bounds_pt: [f64; 4],
        svg_markup: String,
    },
    Image {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<String>,
        bounds_pt: [f64; 4],
        data_uri: String,
    },
}

fn default_alpha() -> f64 {
    1.0
}
fn default_line_height() -> f64 {
    1.15
}
fn default_table_font_pt() -> f64 {
    9.0
}

impl VisualElement {
    pub fn id(&self) -> &str {
        match self {
            Self::Shape { id, .. }
            | Self::Connector { id, .. }
            | Self::Text { id, .. }
            | Self::Table { id, .. }
            | Self::SvgAsset { id, .. }
            | Self::Image { id, .. } => id,
        }
    }

    pub fn region(&self) -> Option<&str> {
        match self {
            Self::Shape { region, .. }
            | Self::Connector { region, .. }
            | Self::Text { region, .. }
            | Self::Table { region, .. }
            | Self::SvgAsset { region, .. }
            | Self::Image { region, .. } => region.as_deref(),
        }
    }
}

/// Complete laid-out visual scene in print points, suitable for direct lossless
/// PPTX export, PPTD sidecar embedding, and region-level slide animation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VisualScene {
    pub width_pt: f64,
    pub height_pt: f64,
    #[serde(default = "default_white")]
    pub background_hex: String,
    #[serde(default)]
    pub palette_tokens: PaletteTokens,
    #[serde(default)]
    pub regions: Vec<VisualRegion>,
    pub elements: Vec<VisualElement>,
}

impl VisualScene {
    /// Populate semantic `$primary` / `$accent` / `$ink` / `$muted` / `$hairline` / `$bg`
    /// tokens on every element whose concrete hex matches `palette_tokens`, and group
    /// element IDs under each declared [`VisualRegion`].
    pub fn bind_palette_tokens(&mut self, palette: PaletteTokens) {
        self.palette_tokens = palette;
        let mut by_region: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for el in &mut self.elements {
            if let Some(reg) = el.region().map(str::to_string) {
                by_region.entry(reg).or_default().push(el.id().to_string());
            }
            match el {
                VisualElement::Shape {
                    fill_hex,
                    fill_token,
                    stroke_hex,
                    stroke_token,
                    ..
                } => {
                    if fill_token.is_none() {
                        *fill_token = fill_hex
                            .as_deref()
                            .and_then(|h| self.palette_tokens.match_token(h))
                            .map(str::to_string);
                    }
                    if stroke_token.is_none() {
                        *stroke_token = stroke_hex
                            .as_deref()
                            .and_then(|h| self.palette_tokens.match_token(h))
                            .map(str::to_string);
                    }
                }
                VisualElement::Connector {
                    stroke_hex,
                    stroke_token,
                    ..
                } => {
                    if stroke_token.is_none() {
                        *stroke_token = self
                            .palette_tokens
                            .match_token(stroke_hex)
                            .map(str::to_string);
                    }
                }
                VisualElement::Text {
                    color_hex,
                    color_token,
                    ..
                } => {
                    if color_token.is_none() {
                        *color_token = self
                            .palette_tokens
                            .match_token(color_hex)
                            .map(str::to_string);
                    }
                }
                VisualElement::Table { .. }
                | VisualElement::SvgAsset { .. }
                | VisualElement::Image { .. } => {}
            }
        }
        for reg in &mut self.regions {
            if let Some(ids) = by_region.remove(&reg.id) {
                reg.element_ids = ids;
            }
        }
        for (id, element_ids) in by_region {
            self.regions.push(VisualRegion {
                id,
                bounds_pt: [0.0, 0.0, 0.0, 0.0],
                element_ids,
            });
        }
    }
}

// ── WCAG 2.1 Color & Contrast Helpers ─────────────────────────────────────

/// Parse `#RGB`, `#RRGGBB`, or `#RRGGBBAA` into `[r, g, b]` (`0..=255`).
pub fn parse_hex_rgb(hex: &str) -> Option<[u8; 3]> {
    let s = hex.trim().strip_prefix('#')?;
    if !s.is_ascii() || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    match s.len() {
        3 => {
            let r = u8::from_str_radix(&s[0..1], 16).ok()?;
            let g = u8::from_str_radix(&s[1..2], 16).ok()?;
            let b = u8::from_str_radix(&s[2..3], 16).ok()?;
            Some([r * 17, g * 17, b * 17])
        }
        6 | 8 => {
            let r = u8::from_str_radix(&s[0..2], 16).ok()?;
            let g = u8::from_str_radix(&s[2..4], 16).ok()?;
            let b = u8::from_str_radix(&s[4..6], 16).ok()?;
            Some([r, g, b])
        }
        _ => None,
    }
}

/// WCAG 2.1 relative luminance (`0.0..=1.0`).
pub fn relative_luminance(rgb: [u8; 3]) -> f64 {
    let ch = |v: u8| {
        let c = f64::from(v) / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(rgb[0]) + 0.7152 * ch(rgb[1]) + 0.0722 * ch(rgb[2])
}

/// WCAG 2.1 contrast ratio (`1.0..=21.0`) between two sRGB colors.
pub fn contrast_ratio(fg: [u8; 3], bg: [u8; 3]) -> f64 {
    let l1 = relative_luminance(fg);
    let l2 = relative_luminance(bg);
    let (hi, lo) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (hi + 0.05) / (lo + 0.05)
}

/// Pick the highest-contrast readable ink (`#111827` or `#F8FAFC`) on `bg_hex`.
pub fn readable_ink_on(bg_hex: &str) -> &'static str {
    let Some(bg) = parse_hex_rgb(bg_hex) else {
        return "#111827";
    };
    let dark = contrast_ratio([0x11, 0x18, 0x27], bg);
    let light = contrast_ratio([0xF8, 0xFA, 0xFC], bg);
    if light > dark {
        "#F8FAFC"
    } else {
        "#111827"
    }
}

/// Build the single-pass CDP `Runtime.evaluate` JS expression that extracts a
/// complete [`VisualScene`] (preserving `data-region` hierarchy, native `<table>`,
/// wrapped text blocks, connectors with arrowheads, SVG math/icons, and images).
pub fn build_scene_extract_js(width_pt: f64, height_pt: f64) -> String {
    format!(
        r#"(() => {{
  const pxToPt = 72.0 / 96.0;
  const r2 = v => Math.round(v * 100) / 100;
  function parseColor(s) {{
    if (!s || s === 'none' || s === 'transparent') return null;
    const m = s.match(/rgba?\(\s*([\d.]+)\s*,\s*([\d.]+)\s*,\s*([\d.]+)(?:\s*,\s*([\d.]+))?\s*\)/);
    if (!m) return null;
    const a = m[4] === undefined ? 1 : parseFloat(m[4]);
    if (a < 0.02) return null;
    const h = n => Math.max(0, Math.min(255, Math.round(parseFloat(n)))).toString(16).padStart(2, '0').toUpperCase();
    return {{ hex: '#' + h(m[1]) + h(m[2]) + h(m[3]), alpha: r2(a) }};
  }}
  function strokeStyleFrom(dash, borderStyle) {{
    if (borderStyle === 'dotted') return 'dotted';
    if (borderStyle === 'dashed') return 'dashed';
    if (dash && dash !== 'none' && dash !== '0px') {{
      const first = parseFloat(dash.split(/[,\s]+/)[0] || '0');
      return first > 0 && first <= 2.5 ? 'dotted' : 'dashed';
    }}
    return 'solid';
  }}
  function nearestRegion(el) {{
    const host = el.closest ? el.closest('[data-region]') : null;
    if (!host) return null;
    const id = (host.getAttribute('data-region') || '').trim();
    return id || null;
  }}

  const bodyBg = parseColor(window.getComputedStyle(document.body).backgroundColor)
    || parseColor(window.getComputedStyle(document.documentElement).backgroundColor);
  const canvasBgHex = bodyBg ? bodyBg.hex : '#FFFFFF';

  const regions = [];
  const seenRegions = new Set();
  for (const rel of document.querySelectorAll('[data-region]')) {{
    const rid = (rel.getAttribute('data-region') || '').trim();
    if (!rid || seenRegions.has(rid)) continue;
    seenRegions.add(rid);
    const rr = rel.getBoundingClientRect();
    regions.push({{
      id: rid,
      bounds_pt: [r2(rr.left * pxToPt), r2(rr.top * pxToPt), r2(Math.max(rr.width * pxToPt, 0.5)), r2(Math.max(rr.height * pxToPt, 0.5))],
      element_ids: []
    }});
  }}

  const elements = [];
  let seq = 1;
  const skippedSubtrees = new Set();
  const isSkipped = el => {{
    let cur = el;
    while (cur) {{
      if (skippedSubtrees.has(cur)) return true;
      cur = cur.parentElement;
    }}
    return false;
  }};
  const all = document.querySelectorAll('body *');
  for (const el of all) {{
    if (isSkipped(el)) continue;
    const cs = window.getComputedStyle(el);
    if (cs.display === 'none' || cs.visibility === 'hidden' || parseFloat(cs.opacity) === 0) continue;
    const r = el.getBoundingClientRect();
    const tag = el.tagName.toLowerCase();
    if (el.closest('defs, marker, clipPath, mask')) continue;
    const isLineLike = (tag === 'line' || tag === 'polyline' || tag === 'path');
    if (isLineLike ? (r.width < 0.5 && r.height < 0.5) : (r.width < 0.5 || r.height < 0.5)) continue;
    const xPt = r2(r.left * pxToPt), yPt = r2(r.top * pxToPt);
    const wPt = r2(r.width * pxToPt), hPt = r2(r.height * pxToPt);
    const region = nearestRegion(el);

    // 0. Native HTML <table> extracted atomically (preserving editable OOXML tables).
    if (tag === 'table') {{
      skippedSubtrees.add(el);
      const trs = Array.from(el.querySelectorAll('tr'));
      if (trs.length > 0) {{
        let headers = [];
        const rows = [];
        let headerBg = null, headerColor = null, bodyBgT = null, bodyColor = null, borderColor = null, fontPt = 9.0;
        const firstRowCells = Array.from(trs[0].children).filter(c => c.tagName === 'TH' || c.tagName === 'TD');
        const colWidths = firstRowCells.map(c => r2(Math.max(c.getBoundingClientRect().width * pxToPt, 8.0)));
        trs.forEach((tr, rIdx) => {{
          const cells = Array.from(tr.children).filter(c => c.tagName === 'TH' || c.tagName === 'TD');
          if (!cells.length) return;
          const texts = cells.map(c => (c.innerText || c.textContent || '').replace(/\s+/g, ' ').trim());
          const c0s = window.getComputedStyle(cells[0]);
          const isHeaderRow = rIdx === 0 && (cells.every(c => c.tagName === 'TH') || tr.parentElement && tr.parentElement.tagName === 'THEAD');
          if (isHeaderRow) {{
            headers = texts;
            const bgc = parseColor(c0s.backgroundColor); if (bgc) headerBg = bgc.hex;
            const fgc = parseColor(c0s.color); if (fgc) headerColor = fgc.hex;
          }} else {{
            rows.push(texts);
            if (!bodyBgT) {{ const bgc = parseColor(c0s.backgroundColor); if (bgc) bodyBgT = bgc.hex; }}
            if (!bodyColor) {{ const fgc = parseColor(c0s.color); if (fgc) bodyColor = fgc.hex; }}
            if (!borderColor) {{ const bdc = parseColor(c0s.borderBottomColor) || parseColor(c0s.borderTopColor); if (bdc) borderColor = bdc.hex; }}
            fontPt = r2(Math.max((parseFloat(c0s.fontSize) || 12) * pxToPt, 6.0));
          }}
        }});
        if (headers.length > 0 || rows.length > 0) {{
          elements.push({{
            kind: 'table',
            id: 'tbl_' + (seq++),
            region,
            bounds_pt: [xPt, yPt, Math.max(wPt, 12), Math.max(hPt, 10)],
            headers,
            rows,
            col_widths_pt: colWidths,
            header_bg: headerBg,
            header_color: headerColor,
            body_bg: bodyBgT,
            body_color: bodyColor,
            border_color: borderColor,
            font_size_pt: fontPt
          }});
          continue;
        }}
      }}
    }}

    // 1. Atomic vector SVG assets: Computer Modern math (`fs-math`/`fm-math`) & flat icons (`fs-ico`).
    const cls = typeof el.className === 'string' ? el.className : (el.className && el.className.baseVal) || '';
    const hasConnector = !!el.querySelector('line, polyline, [marker-end], [marker-start]');
    const isAtomicSvg = tag === 'svg' && (
      cls.includes('fs-math') || cls.includes('fm-math') || cls.includes('fs-ico') || cls.includes('tofu-math') ||
      (r.width <= 48 && r.height <= 48 && !hasConnector && !el.querySelector('text, image'))
    );
    if (isAtomicSvg) {{
      skippedSubtrees.add(el);
      const clone = el.cloneNode(true);
      if (!clone.getAttribute('xmlns')) clone.setAttribute('xmlns', 'http://www.w3.org/2000/svg');
      const curCol = parseColor(cs.color);
      let markup = clone.outerHTML;
      if (curCol) markup = markup.replace(/currentColor/g, curCol.hex);
      elements.push({{
        kind: 'svg_asset',
        id: 'svg_' + (seq++),
        region,
        bounds_pt: [xPt, yPt, Math.max(wPt, 1), Math.max(hPt, 1)],
        svg_markup: markup
      }});
      continue;
    }}

    // 1b. Embedded images (`<img>` and SVG `<image>`).
    if (tag === 'img' || tag === 'image') {{
      const src = tag === 'img' ? (el.currentSrc || el.getAttribute('src') || '')
        : (el.getAttribute('href') || el.getAttribute('xlink:href') || '');
      if (src.startsWith('data:image/')) {{
        elements.push({{
          kind: 'image',
          id: 'img_' + (seq++),
          region,
          bounds_pt: [xPt, yPt, Math.max(wPt, 1), Math.max(hPt, 1)],
          data_uri: src
        }});
        continue;
      }}
    }}

    // 2. SVG geometric primitives inside larger diagram SVGs.
    if (el.namespaceURI === 'http://www.w3.org/2000/svg') {{
      if (tag === 'rect' || tag === 'circle' || tag === 'ellipse') {{
        const fill = parseColor(cs.fill);
        const stroke = parseColor(cs.stroke);
        const sw = parseFloat(cs.strokeWidth) || 0;
        if (!fill && (!stroke || sw <= 0.05)) continue;
        if (tag === 'rect' && xPt <= 0.5 && yPt <= 0.5 && wPt >= {width_pt} - 1 && hPt >= {height_pt} - 1 && fill && fill.hex === canvasBgHex && (!stroke || sw <= 0.05)) continue;
        const rx = tag === 'rect' ? (parseFloat(el.getAttribute('rx') || el.getAttribute('ry') || '0') * pxToPt) : 0;
        const shapeName = (tag === 'circle' || tag === 'ellipse') ? 'ellipse' : (rx > 0.5 ? 'roundRect' : 'rect');
        elements.push({{
          kind: 'shape',
          id: 'shp_' + (seq++),
          region,
          shape_name: shapeName,
          bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
          corner_radius_pt: rx > 0.5 ? r2(rx) : null,
          fill_hex: fill ? fill.hex : null,
          fill_alpha: fill ? fill.alpha : 1.0,
          stroke_hex: (stroke && sw > 0.05) ? stroke.hex : null,
          stroke_width_pt: (stroke && sw > 0.05) ? r2(sw * pxToPt) : 0.0,
          stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
          svg_path: null
        }});
        continue;
      }}
      if (tag === 'polygon') {{
        const fill = parseColor(cs.fill);
        const stroke = parseColor(cs.stroke);
        const sw = parseFloat(cs.strokeWidth) || 0;
        if (!fill && (!stroke || sw <= 0.05)) continue;
        const ctm = el.getScreenCTM();
        const ptsAttr = (el.getAttribute('points') || '').trim().split(/[\s,]+/).map(Number).filter(Number.isFinite);
        if (ctm && ptsAttr.length >= 6) {{
          const cmds = [];
          for (let i = 0; i + 1 < ptsAttr.length; i += 2) {{
            const gx = (ptsAttr[i] * ctm.a + ptsAttr[i+1] * ctm.c + ctm.e) * pxToPt - xPt;
            const gy = (ptsAttr[i] * ctm.b + ptsAttr[i+1] * ctm.d + ctm.f) * pxToPt - yPt;
            cmds.push((i === 0 ? 'M' : 'L') + r2(gx) + ',' + r2(gy));
          }}
          cmds.push('Z');
          elements.push({{
            kind: 'shape',
            id: 'poly_' + (seq++),
            region,
            shape_name: 'custom',
            bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
            corner_radius_pt: null,
            fill_hex: fill ? fill.hex : null,
            fill_alpha: fill ? fill.alpha : 1.0,
            stroke_hex: (stroke && sw > 0.05) ? stroke.hex : null,
            stroke_width_pt: (stroke && sw > 0.05) ? r2(sw * pxToPt) : 0.0,
            stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
            svg_path: cmds.join(' ')
          }});
        }}
        continue;
      }}
      if (tag === 'line' || tag === 'polyline' || tag === 'path') {{
        const stroke = parseColor(cs.stroke);
        const fill = parseColor(cs.fill);
        const sw = parseFloat(cs.strokeWidth) || 0;
        const ctm = el.getScreenCTM();
        if (!ctm) continue;
        const hasMarkerEnd = !!(el.getAttribute('marker-end') || (cs.markerEnd && cs.markerEnd !== 'none'));
        const hasMarkerStart = !!(el.getAttribute('marker-start') || (cs.markerStart && cs.markerStart !== 'none'));
        if (stroke && sw > 0.05 && (!fill || hasMarkerEnd || hasMarkerStart || tag === 'line' || tag === 'polyline')) {{
          const pts = [];
          if (tag === 'line') {{
            const x1 = parseFloat(el.getAttribute('x1') || '0'), y1 = parseFloat(el.getAttribute('y1') || '0');
            const x2 = parseFloat(el.getAttribute('x2') || '0'), y2 = parseFloat(el.getAttribute('y2') || '0');
            pts.push([r2((x1 * ctm.a + y1 * ctm.c + ctm.e) * pxToPt), r2((x1 * ctm.b + y1 * ctm.d + ctm.f) * pxToPt)]);
            pts.push([r2((x2 * ctm.a + y2 * ctm.c + ctm.e) * pxToPt), r2((x2 * ctm.b + y2 * ctm.d + ctm.f) * pxToPt)]);
          }} else if (typeof el.getTotalLength === 'function') {{
            const len = el.getTotalLength();
            if (len >= 1) {{
              const steps = Math.max(2, Math.min(20, Math.ceil(len / 14)));
              for (let i = 0; i <= steps; i++) {{
                const p = el.getPointAtLength((len * i) / steps);
                pts.push([r2((p.x * ctm.a + p.y * ctm.c + ctm.e) * pxToPt), r2((p.x * ctm.b + p.y * ctm.d + ctm.f) * pxToPt)]);
              }}
            }}
          }}
          if (pts.length >= 2) {{
            elements.push({{
              kind: 'connector',
              id: 'conn_' + (seq++),
              region,
              points_pt: pts,
              stroke_hex: stroke.hex,
              stroke_width_pt: r2(Math.max(0.4, sw * pxToPt)),
              stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
              arrow_start: hasMarkerStart ? 'triangle' : 'none',
              arrow_end: hasMarkerEnd ? 'triangle' : 'none'
            }});
          }}
        }} else if (fill && typeof el.getTotalLength === 'function') {{
          const len = el.getTotalLength();
          if (len >= 2) {{
            const steps = Math.max(4, Math.min(24, Math.ceil(len / 10)));
            const cmds = [];
            for (let i = 0; i <= steps; i++) {{
              const p = el.getPointAtLength((len * i) / steps);
              const gx = (p.x * ctm.a + p.y * ctm.c + ctm.e) * pxToPt - xPt;
              const gy = (p.x * ctm.b + p.y * ctm.d + ctm.f) * pxToPt - yPt;
              cmds.push((i === 0 ? 'M' : 'L') + r2(gx) + ',' + r2(gy));
            }}
            cmds.push('Z');
            elements.push({{
              kind: 'shape',
              id: 'path_' + (seq++),
              region,
              shape_name: 'custom',
              bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
              corner_radius_pt: null,
              fill_hex: fill.hex,
              fill_alpha: fill.alpha,
              stroke_hex: (stroke && sw > 0.05) ? stroke.hex : null,
              stroke_width_pt: (stroke && sw > 0.05) ? r2(sw * pxToPt) : 0.0,
              stroke_style: strokeStyleFrom(cs.strokeDasharray, ''),
              svg_path: cmds.join(' ')
            }});
          }}
        }}
        continue;
      }}
      if (tag === 'text') {{
        const txt = (el.textContent || '').replace(/\s+/g, ' ').trim();
        if (!txt) continue;
        const col = parseColor(cs.fill) || {{ hex: '#1E293B' }};
        const fsPt = r2((parseFloat(cs.fontSize) || 10) * pxToPt);
        const fw = parseInt(cs.fontWeight, 10) || 400;
        const anchor = cs.textAnchor || 'start';
        const align = anchor === 'middle' ? 'center' : (anchor === 'end' ? 'right' : 'left');
        elements.push({{
          kind: 'text',
          id: 'txt_' + (seq++),
          region,
          bounds_pt: [r2(xPt - 1), r2(yPt - 0.5), r2(wPt + 3), r2(hPt + 1.5)],
          text: txt,
          font_family: (cs.fontFamily || 'Inter').split(',')[0].replace(/['"]/g, '').trim() || 'Inter',
          font_size_pt: Math.max(fsPt, 4.5),
          bold: fw >= 600 || cs.fontWeight === 'bold',
          italic: cs.fontStyle === 'italic',
          color_hex: col.hex,
          align: align,
          wrap: false,
          line_height: 1.15
        }});
        continue;
      }}
      continue;
    }}

    // 3. HTML styled containers (cards, macro-stage zones, badges, dividers).
    const bg = parseColor(cs.backgroundColor);
    const bw = Math.max(
      parseFloat(cs.borderTopWidth) || 0,
      parseFloat(cs.borderRightWidth) || 0,
      parseFloat(cs.borderBottomWidth) || 0,
      parseFloat(cs.borderLeftWidth) || 0
    );
    const bStyle = cs.borderTopStyle !== 'none' ? cs.borderTopStyle
      : (cs.borderLeftStyle !== 'none' ? cs.borderLeftStyle : cs.borderBottomStyle);
    const bCol = bw > 0.1 && bStyle !== 'none'
      ? (parseColor(cs.borderTopColor) || parseColor(cs.borderLeftColor) || parseColor(cs.borderBottomColor))
      : null;
    const isFullCanvas = xPt <= 0.5 && yPt <= 0.5 && wPt >= {width_pt} - 1 && hPt >= {height_pt} - 1 && bg && bg.hex === canvasBgHex && !bCol;
    if ((bg || bCol) && !isFullCanvas) {{
      const brPx = parseFloat(cs.borderTopLeftRadius) || 0;
      const brPt = r2(brPx * pxToPt);
      const isPillCircle = brPx >= Math.min(r.width, r.height) * 0.48 && Math.abs(r.width - r.height) <= 2.0;
      const shapeName = isPillCircle ? 'ellipse' : (brPt > 0.5 ? 'roundRect' : 'rect');
      elements.push({{
        kind: 'shape',
        id: 'box_' + (seq++),
        region,
        shape_name: shapeName,
        bounds_pt: [xPt, yPt, Math.max(wPt, 0.5), Math.max(hPt, 0.5)],
        corner_radius_pt: brPt > 0.5 ? brPt : null,
        fill_hex: bg ? bg.hex : null,
        fill_alpha: bg ? bg.alpha : 1.0,
        stroke_hex: bCol ? bCol.hex : null,
        stroke_width_pt: bCol ? r2(bw * pxToPt) : 0.0,
        stroke_style: strokeStyleFrom('', bStyle || 'solid'),
        svg_path: null
      }});
    }}

    // 4. HTML text leaves (preserving multi-line wrapping via Range client rects).
    for (const child of el.childNodes) {{
      if (child.nodeType !== 3) continue;
      const txt = (child.textContent || '').replace(/\s+/g, ' ').trim();
      if (!txt) continue;
      const range = document.createRange();
      range.selectNodeContents(child);
      const rects = Array.from(range.getClientRects()).filter(rc => rc.width > 0.5 && rc.height > 0.5);
      const tr = range.getBoundingClientRect();
      range.detach();
      if (tr.width < 0.5 || tr.height < 0.5) continue;
      const col = parseColor(cs.color) || {{ hex: '#1E293B' }};
      const fsPx = parseFloat(cs.fontSize) || 10;
      const fsPt = r2(fsPx * pxToPt);
      const lhPx = parseFloat(cs.lineHeight);
      const lineHeight = isFinite(lhPx) && fsPx > 0 ? r2(Math.max(1.0, Math.min(2.0, lhPx / fsPx))) : 1.15;
      const fw = parseInt(cs.fontWeight, 10) || 400;
      const ta = cs.textAlign || 'left';
      const align = ta === 'center' ? 'center' : (ta === 'right' || ta === 'end' ? 'right' : 'left');
      const wrapped = rects.length > 1;
      elements.push({{
        kind: 'text',
        id: 'txt_' + (seq++),
        region,
        bounds_pt: [
          r2(tr.left * pxToPt - 0.5),
          r2(tr.top * pxToPt - 0.5),
          r2(tr.width * pxToPt + 3.0),
          r2(tr.height * pxToPt + 2.0)
        ],
        text: txt,
        font_family: (cs.fontFamily || 'Inter').split(',')[0].replace(/['"]/g, '').trim() || 'Inter',
        font_size_pt: Math.max(fsPt, 4.5),
        bold: fw >= 600 || cs.fontWeight === 'bold',
        italic: cs.fontStyle === 'italic',
        color_hex: col.hex,
        align: align,
        wrap: wrapped,
        line_height: lineHeight
      }});
    }}
  }}
  return {{
    width_pt: {width_pt},
    height_pt: {height_pt},
    background_hex: canvasBgHex,
    regions: regions,
    elements: elements
  }};
}})()"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_tokens_bind_and_group_regions() {
        let mut scene = VisualScene {
            width_pt: 480.0,
            height_pt: 220.0,
            background_hex: "#FFFFFF".into(),
            palette_tokens: PaletteTokens::default(),
            regions: vec![VisualRegion {
                id: "stage_1".into(),
                bounds_pt: [10.0, 10.0, 200.0, 180.0],
                element_ids: Vec::new(),
            }],
            elements: vec![
                VisualElement::Shape {
                    id: "box_1".into(),
                    region: Some("stage_1".into()),
                    shape_name: "roundRect".into(),
                    bounds_pt: [16.0, 20.0, 180.0, 50.0],
                    corner_radius_pt: Some(4.0),
                    fill_hex: Some("#FFFFFF".into()),
                    fill_alpha: 1.0,
                    fill_token: None,
                    stroke_hex: Some("#1D4E6E".into()),
                    stroke_token: None,
                    stroke_width_pt: 1.0,
                    stroke_style: "solid".into(),
                    svg_path: None,
                },
                VisualElement::Text {
                    id: "txt_1".into(),
                    region: Some("stage_1".into()),
                    bounds_pt: [24.0, 32.0, 160.0, 20.0],
                    text: "Encoder".into(),
                    font_family: "Inter".into(),
                    rotation: None,
                    font_size_pt: 9.0,
                    bold: true,
                    italic: false,
                    color_hex: "#1E293B".into(),
                    color_token: None,
                    align: "center".into(),
                    wrap: false,
                    line_height: 1.15,
                },
            ],
        };
        scene.bind_palette_tokens(PaletteTokens::for_academic_palette("editorial"));
        assert_eq!(scene.regions[0].element_ids, vec!["box_1", "txt_1"]);
        if let VisualElement::Shape {
            fill_token,
            stroke_token,
            ..
        } = &scene.elements[0]
        {
            assert_eq!(fill_token.as_deref(), Some("$bg"));
            assert_eq!(stroke_token.as_deref(), Some("$primary"));
        } else {
            panic!("expected shape");
        }
        if let VisualElement::Text { color_token, .. } = &scene.elements[1] {
            assert_eq!(color_token.as_deref(), Some("$ink"));
        } else {
            panic!("expected text");
        }
    }

    #[test]
    fn wcag_contrast_ratios_and_ink_selection() {
        let dark_on_white = contrast_ratio([0x1E, 0x29, 0x3B], [0xFF, 0xFF, 0xFF]);
        assert!(dark_on_white > 12.0);
        assert_eq!(readable_ink_on("#0B1220"), "#F8FAFC");
        assert_eq!(readable_ink_on("#FAF8F5"), "#111827");
    }

    #[test]
    fn parse_hex_rgb_rejects_non_ascii_and_invalid_hex_without_panicking() {
        assert_eq!(parse_hex_rgb("#abc"), Some([0xAA, 0xBB, 0xCC]));
        assert_eq!(parse_hex_rgb("#1D4E6E"), Some([0x1D, 0x4E, 0x6E]));
        assert_eq!(parse_hex_rgb("#1D4E6EFF"), Some([0x1D, 0x4E, 0x6E]));
        // Byte lengths 3, 6, and 8 containing multi-byte UTF-8 must never panic on slice boundaries.
        assert_eq!(parse_hex_rgb("#中"), None);
        assert_eq!(parse_hex_rgb("#你好"), None);
        assert_eq!(parse_hex_rgb("#你好ab"), None);
        assert_eq!(parse_hex_rgb("#🦀🦀"), None);
        assert_eq!(parse_hex_rgb("#éa"), None);
        assert_eq!(parse_hex_rgb("#ééé"), None);
        // Invalid alpha digits and leading `+` signs must also be rejected.
        assert_eq!(parse_hex_rgb("#1D4E6EZZ"), None);
        assert_eq!(parse_hex_rgb("#+1+2+3"), None);
        assert_eq!(readable_ink_on("#你好"), "#111827");
    }
}
