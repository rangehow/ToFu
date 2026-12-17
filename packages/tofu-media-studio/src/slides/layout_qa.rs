use crate::common::{
    html_unescape, py_float_str, py_round, py_round_i64, py_str, py_str_or_empty, replace_html_tags,
};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

use super::components::expand_page_components;
use super::pptd::py_repr;
use super::render_html::ARROWHEAD_LENGTH;

pub const MEASURE_JS: &str = r#"
(headings = []) => {
  const round = value => Math.round(value * 10) / 10;
  const rectJSON = rect => ({
    left: round(rect.left), top: round(rect.top),
    right: round(rect.right), bottom: round(rect.bottom),
    width: round(rect.width), height: round(rect.height)
  });
  const textRects = root => {
    const out = [];
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let node;
    while ((node = walker.nextNode())) {
      if (!node.nodeValue || !node.nodeValue.trim()) continue;
      const range = document.createRange();
      range.selectNodeContents(node);
      for (const rect of range.getClientRects()) {
        if (rect.width > 0.1 && rect.height > 0.1) out.push(rectJSON(rect));
      }
      range.detach();
    }
    return out;
  };
  const canvas = document.createElement('canvas').getContext('2d');
  const inkRects = root => {
    const out = [];
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let node;
    while ((node = walker.nextNode())) {
      if (!node.nodeValue || !node.nodeValue.trim()) continue;
      const s = getComputedStyle(node.parentElement);
      canvas.font = `${s.fontStyle} ${s.fontWeight} ${s.fontSize} ${s.fontFamily}`;
      const m = canvas.measureText(node.nodeValue.trim());
      const range = document.createRange();
      range.selectNodeContents(node);
      for (const rect of range.getClientRects()) {
        if (rect.width <= 0.1 || rect.height <= 0.1) continue;
        const baseline = rect.top + m.fontBoundingBoxAscent;
        out.push(rectJSON({left: rect.left, right: rect.right,
          top: baseline - m.actualBoundingBoxAscent,
          bottom: baseline + m.actualBoundingBoxDescent,
          width: rect.width,
          height: m.actualBoundingBoxAscent + m.actualBoundingBoxDescent}));
      }
      range.detach();
    }
    return out;
  };
  const words = new Intl.Segmenter(undefined, {granularity: 'word'});
  const blockLines = block => {
    const lines = [];
    const lineOf = [];
    let text = '';
    const walker = document.createTreeWalker(block, NodeFilter.SHOW_TEXT);
    let node;
    while ((node = walker.nextNode())) {
      for (let i = 0; i < node.data.length; i++) {
        const range = document.createRange();
        range.setStart(node, i); range.setEnd(node, i + 1);
        const rect = range.getClientRects()[0];
        range.detach();
        text += node.data[i];
        if (!rect) { lineOf.push(lines.length - 1); continue; }
        const line = lines[lines.length - 1];
        if (!line || rect.top > (line.top + line.bottom) / 2) {
          lines.push({top: rect.top, bottom: rect.bottom, text: node.data[i]});
        } else {
          line.text += node.data[i];
          line.bottom = Math.max(line.bottom, rect.bottom);
        }
        lineOf.push(lines.length - 1);
      }
    }
    return {lines, lineOf, text};
  };
  const lineBreaks = root => {
    const out = {widow: false, split: false, lines: 0, blankRects: []};
    const blocks = [...root.querySelectorAll('p, li')];
    for (const block of (blocks.length ? blocks : [root])) {
      const {lines, lineOf, text} = blockLines(block);
      // Empty paragraphs have a line height but no text range or painted ink.
      if (block.localName === 'p' && !text.trim() && !block.querySelector('br')) {
        out.blankRects.push(rectJSON(block.getBoundingClientRect()));
        out.lines++;
        continue;
      }
      out.lines += lines.length;
      if (lines.length < 2) continue;
      const last = [...words.segment(lines[lines.length - 1].text)]
        .filter(s => s.isWordLike);
      if (last.length === 1) out.widow = true;
      for (const seg of words.segment(text)) {
        if (seg.isWordLike &&
            lineOf[seg.index] !== lineOf[seg.index + seg.segment.length - 1]) {
          out.split = true;
        }
      }
    }
    return out;
  };
  const CJK = /[\u2E80-\u9FFF\uF900-\uFAFF\u3040-\u30FF\uAC00-\uD7AF]/;
  const AFTER = new Set([...'，。；：！？,;:!?）)」』”’】》·｜|—…']);
  const BEFORE = new Set([...'（(「『“‘【《']);
  const HAN = /\p{Script=Han}/u;
  const LATIN = /[A-Za-z]/;
  const phrasePlan = inner => {
    const blocks = [...inner.querySelectorAll('p, li')];
    if (blocks.length > 1 || inner.querySelector('br')) return null;
    const block = blocks[0] || inner;
    const {lines, lineOf, text} = blockLines(block);
    if (lines.length < 2 || !CJK.test(text)) return null;
    const isSpace = c => /\s/.test(c);
    const prevSolid = i => { let j = i - 1; while (j >= 0 && isSpace(text[j])) j--; return j; };
    const phrase = [];
    for (let i = 1; i < text.length; i++) {
      const c = text[i];
      const j = prevSolid(i);
      if (isSpace(c) || j < 0) continue;
      const p = text[j];
      if ((AFTER.has(p) && !AFTER.has(c)) || (BEFORE.has(c) && !BEFORE.has(p)) ||
          (j < i - 1 && LATIN.test(p) && LATIN.test(c))) phrase.push(i);
    }
    const known = [];
    const segs = [...words.segment(text)].filter(s => s.isWordLike);
    const single = s => s.segment.length === 1 && HAN.test(s.segment);
    for (let k = 1; k < segs.length; k++) {
      const a = segs[k - 1], b = segs[k];
      if (text.slice(a.index + a.segment.length, b.index).trim()) continue;
      if (single(a) || single(b)) continue;
      if (/\d$/.test(a.segment) && /^\d/.test(b.segment)) continue;
      known.push(b.index);
    }
    const clone = block.cloneNode(true);
    clone.style.cssText += ';position:absolute;visibility:hidden;' +
      'white-space:nowrap;width:auto;max-width:none;left:0;top:0';
    block.parentElement.appendChild(clone);
    const nodes = [];
    const walker = document.createTreeWalker(clone, NodeFilter.SHOW_TEXT);
    let node, offset = 0;
    while ((node = walker.nextNode())) {
      nodes.push({node, start: offset}); offset += node.data.length;
    }
    const at = i => {
      let k = nodes.length - 1;
      while (k > 0 && nodes[k].start > i) k--;
      return [nodes[k].node, Math.min(i - nodes[k].start, nodes[k].node.data.length)];
    };
    const widths = new Map();
    const width = (a, b) => {
      const key = a + ':' + b;
      if (!widths.has(key)) {
        let s = a, e = b;
        while (s < e && isSpace(text[s])) s++;
        while (e > s && isSpace(text[e - 1])) e--;
        const range = document.createRange();
        range.setStart(...at(s)); range.setEnd(...at(e));
        widths.set(key, range.getBoundingClientRect().width);
        range.detach();
      }
      return widths.get(key);
    };
    const avail = block.getBoundingClientRect().width + 0.5;
    const solve = cands => {
      const points = [0, ...cands, text.length];
      let best = points.map((_, k) => {
        const w = k ? width(0, points[k]) : Infinity;
        return w <= avail ? {cost: w, breaks: []} : null;
      });
      for (let n = 2; n <= lines.length; n++) {
        best = points.map((end, k) => {
          let pick = null;
          for (let j = 1; j < k; j++) {
            if (!best[j]) continue;
            const w = width(points[j], end);
            if (w > avail) continue;
            const cost = Math.max(best[j].cost, w);
            if (!pick || cost < pick.cost) {
              pick = {cost, breaks: [...best[j].breaks, points[j]]};
            }
          }
          return pick;
        });
      }
      return best[points.length - 1];
    };
    let plan = solve(phrase);
    if (!plan) plan = solve([...new Set([...phrase, ...known])].sort((a, b) => a - b));
    clone.remove();
    if (!plan) return null;
    const current = [];
    for (let i = 1; i < text.length; i++) {
      if (!isSpace(text[i]) && lineOf[i] !== lineOf[prevSolid(i)]) current.push(i);
    }
    if (current.join() === plan.breaks.join()) return null;
    return plan.breaks.map(i => [...text.slice(0, i)].filter(c => !isSpace(c)).length);
  };
  const balancedWidth = inner => {
    const before = inner.style.textWrap;
    inner.style.textWrap = 'balance';
    const rects = textRects(inner);
    inner.style.textWrap = before;
    if (!rects.length) return 0;
    return Math.max(...rects.map(r => r.right)) - Math.min(...rects.map(r => r.left));
  };
  const cleanWidth = (inner, base, floor) => {
    const before = inner.style.width;
    let found = 0;
    for (let w = Math.floor(inner.getBoundingClientRect().width) - 1;
         w >= Math.ceil(floor); w--) {
      inner.style.width = w + 'px';
      const breaks = lineBreaks(inner);
      if (breaks.lines === base.lines && !breaks.widow && !breaks.split) {
        found = w;
        break;
      }
    }
    inner.style.width = before;
    return found;
  };
  const layer = [...document.querySelectorAll('.page > .el')];
  const texts = [...document.querySelectorAll('.el.text[data-element-id]')].map(el => {
    const style = getComputedStyle(el);
    const inner = el.firstElementChild || el;
    const innerStyle = getComputedStyle(inner);
    const breaks = lineBreaks(inner);
    const phrase = headings.includes(el.dataset.elementId) ? phrasePlan(inner) : null;
    const flawed = breaks.widow || breaks.split;
    const balanced = flawed ? balancedWidth(inner) : 0;
    return {
      phraseBreaks: phrase,
      widow: breaks.widow,
      split: breaks.split,
      painted: innerStyle.backgroundColor !== 'rgba(0, 0, 0, 0)' ||
               innerStyle.backgroundImage !== 'none',
      innerWidth: round(inner.getBoundingClientRect().width),
      balancedWidth: round(balanced),
      cleanWidth: flawed ? cleanWidth(inner, breaks, balanced) : 0,
      id: el.dataset.elementId,
      z: layer.indexOf(el),
      allowOverlap: el.dataset.allowOverlap === 'true',
      fontSize: Number.parseFloat(innerStyle.fontSize || '0') || 0,
      lineHeight: Number.parseFloat(innerStyle.lineHeight || '') || 0,
      outer: rectJSON(el.getBoundingClientRect()),
      rects: textRects(el),
      blankRects: breaks.blankRects,
      ink: inkRects(el),
      opacity: Number(style.opacity || 1),
      color: innerStyle.color,
      colors: (() => {
        const seen = new Map();
        const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
        let node;
        while ((node = walker.nextNode())) {
          if (!node.nodeValue || !node.nodeValue.trim()) continue;
          const s = getComputedStyle(node.parentElement);
          const size = Number.parseFloat(s.fontSize || '0') || 0;
          const bold = (Number.parseInt(s.fontWeight, 10) || 400) >= 700;
          const key = s.color + '|' + size + '|' + bold;
          if (!seen.has(key)) seen.set(key, {color: s.color, size, bold});
        }
        return [...seen.values()];
      })(),
      visible: style.display !== 'none' && style.visibility !== 'hidden' &&
               Number(style.opacity || 1) > 0.01
    };
  });
  const occluders = [...document.querySelectorAll('.el.image[data-element-id]')].map(el => {
    const style = getComputedStyle(el);
    return {
      id: el.dataset.elementId,
      type: 'image',
      z: layer.indexOf(el),
      outer: rectJSON(el.getBoundingClientRect()),
      visible: style.display !== 'none' && style.visibility !== 'hidden' &&
               Number(style.opacity || 1) > 0.01
    };
  });
  const boxes = selector => [...document.querySelectorAll(selector)].map(el => {
    const style = getComputedStyle(el);
    return {
      id: el.dataset.elementId,
      z: layer.indexOf(el),
      outer: rectJSON(el.getBoundingClientRect()),
      visible: style.display !== 'none' && style.visibility !== 'hidden' &&
               Number(style.opacity || 1) > 0.01
    };
  });
  const graphics = [...document.querySelectorAll(
      '.el.shape[data-element-id], .el.line[data-element-id]')].map(el => {
    const style = getComputedStyle(el);
    const path = el.querySelector('svg > path');
    const stroke = path ? getComputedStyle(path) : null;
    const stroked = !!stroke && stroke.stroke !== 'none' &&
      Number.parseFloat(stroke.strokeWidth || '0') > 0 &&
      Number(stroke.strokeOpacity || 1) > 0.01;
    const filled = !!stroke && stroke.fill !== 'none' &&
      Number(stroke.fillOpacity || 1) > 0.01;
    const points = [];
    if (path && (stroked || filled) && path.getTotalLength) {
      const matrix = path.getScreenCTM();
      const total = path.getTotalLength();
      const scale = matrix ? Math.max(Math.hypot(matrix.a, matrix.b),
                                      Math.hypot(matrix.c, matrix.d)) : 1;
      const steps = Math.max(1, Math.ceil(total * scale));
      for (let i = 0; i <= steps && matrix; i++) {
        const p = path.getPointAtLength(total * i / steps);
        points.push([round(matrix.a * p.x + matrix.c * p.y + matrix.e),
                     round(matrix.b * p.x + matrix.d * p.y + matrix.f)]);
      }
    }
    return {
      id: el.dataset.elementId,
      kind: el.classList.contains('line') ? 'line' : 'shape',
      z: layer.indexOf(el),
      stroked, filled,
      strokeWidth: stroked ? Number.parseFloat(stroke.strokeWidth) : 0,
      fill: filled ? stroke.fill : '',
      arrows: path ? [path.hasAttribute('marker-start'),
                      path.hasAttribute('marker-end')] : [false, false],
      opaque: Number(style.opacity || 1) >= 1 && filled &&
              Number(stroke.fillOpacity || 1) >= 1,
      outer: rectJSON(el.getBoundingClientRect()),
      points,
      visible: style.display !== 'none' && style.visibility !== 'hidden' &&
               Number(style.opacity || 1) > 0.01
    };
  });
  const cells = [...document.querySelectorAll('.el.table[data-element-id]')]
    .flatMap(table => [...table.querySelectorAll('td, th')]
      .filter(cell => cell.textContent.trim())
      .map(cell => {
        const s = getComputedStyle(cell);
        return {table: table.dataset.elementId, color: s.color,
                background: s.backgroundColor,
                size: Number.parseFloat(s.fontSize || '0') || 0,
                bold: (Number.parseInt(s.fontWeight, 10) || 400) >= 700,
                text: cell.textContent.trim().slice(0, 40)};
      }));
  const tables = [...document.querySelectorAll('.el.table[data-element-id]')]
    .map(el => {
      const grid = el.querySelector('table');
      return {id: el.dataset.elementId,
              outer: rectJSON(el.getBoundingClientRect()),
              grid: grid ? rectJSON(grid.getBoundingClientRect()) : null};
    });
  const pageStyle = getComputedStyle(document.querySelector('.page'));
  return {texts, occluders, graphics, cells, tables,
          pageBackground: pageStyle.backgroundImage === 'none'
            ? pageStyle.backgroundColor : '',
          shapes: boxes('.el.shape[data-element-id]'),
          charts: boxes('.el.chart[data-element-id]'),
          targets: boxes('.el.table[data-element-id], .el.icon[data-element-id]')};
}
"#;

const WCAG_TEXT_CONTRAST: f64 = 4.5;
const WCAG_LARGE_TEXT_CONTRAST: f64 = 3.0;
const WCAG_LARGE_TEXT_PX: f64 = 24.0;
const WCAG_LARGE_BOLD_TEXT_PX: f64 = 18.67;

fn rgb_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^rgba?\(\s*([\d.]+)[,\s]+([\d.]+)[,\s]+([\d.]+)(?:[,\s/]+([\d.]+%?))?\s*\)$")
            .expect("valid regex")
    })
}

fn source_token_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?s)<[^>]*>|&(?:#\d+|#x[0-9a-fA-F]+|\w+);|.").expect("valid regex")
    })
}

#[derive(Clone, Copy, Debug)]
struct Rect {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let left = obj.get("left")?.as_f64()?;
        let top = obj.get("top")?.as_f64()?;
        let right = obj.get("right")?.as_f64()?;
        let bottom = obj.get("bottom")?.as_f64()?;
        let width = obj
            .get("width")
            .and_then(Value::as_f64)
            .unwrap_or(right - left);
        let height = obj
            .get("height")
            .and_then(Value::as_f64)
            .unwrap_or(bottom - top);
        Some(Self {
            left,
            top,
            right,
            bottom,
            width,
            height,
        })
    }

    fn to_ltrb_json(self) -> Value {
        json!({
            "left": self.left,
            "top": self.top,
            "right": self.right,
            "bottom": self.bottom,
        })
    }
}

fn rgba(value: &Value) -> Option<[f64; 4]> {
    let s = py_str_or_empty(Some(value));
    let cap = rgb_re().captures(s.trim())?;
    let r = cap[1].parse::<f64>().ok()?;
    let g = cap[2].parse::<f64>().ok()?;
    let b = cap[3].parse::<f64>().ok()?;
    let a = match cap.get(4).map(|m| m.as_str()) {
        None => 1.0,
        Some(s) if s.ends_with('%') => s[..s.len() - 1].parse::<f64>().ok()? / 100.0,
        Some(s) => s.parse::<f64>().ok()?,
    };
    Some([r, g, b, a])
}

fn luminance(rgb: [f64; 3]) -> f64 {
    let ch = |v: f64| {
        let c = v / 255.0;
        if c <= 0.04045 {
            c / 12.92
        } else {
            ((c + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * ch(rgb[0]) + 0.7152 * ch(rgb[1]) + 0.0722 * ch(rgb[2])
}

fn contrast(fg: [f64; 4], bg: [f64; 4], alpha: f64) -> f64 {
    let blended = [
        alpha * fg[0] + (1.0 - alpha) * bg[0],
        alpha * fg[1] + (1.0 - alpha) * bg[1],
        alpha * fg[2] + (1.0 - alpha) * bg[2],
    ];
    let l1 = luminance(blended);
    let l2 = luminance([bg[0], bg[1], bg[2]]);
    let (high, low) = if l1 >= l2 { (l1, l2) } else { (l2, l1) };
    (high + 0.05) / (low + 0.05)
}

fn intersection(a: Rect, b: Rect, tolerance: f64) -> (f64, f64) {
    let w = a.right.min(b.right) - a.left.max(b.left);
    let h = a.bottom.min(b.bottom) - a.top.max(b.top);
    if w <= tolerance || h <= tolerance {
        (0.0, 0.0)
    } else {
        (w, h)
    }
}

fn union_rects(rects: &[Rect]) -> Option<Rect> {
    if rects.is_empty() {
        return None;
    }
    let left = rects.iter().map(|r| r.left).fold(f64::INFINITY, f64::min);
    let top = rects.iter().map(|r| r.top).fold(f64::INFINITY, f64::min);
    let right = rects
        .iter()
        .map(|r| r.right)
        .fold(f64::NEG_INFINITY, f64::max);
    let bottom = rects
        .iter()
        .map(|r| r.bottom)
        .fold(f64::NEG_INFINITY, f64::max);
    Some(Rect {
        left,
        top,
        right,
        bottom,
        width: right - left,
        height: bottom - top,
    })
}

fn parse_rects(v: Option<&Value>) -> Vec<Rect> {
    v.and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Rect::from_value).collect())
        .unwrap_or_default()
}

fn line_count(rects: &[Rect]) -> usize {
    let mut sorted: Vec<f64> = rects.iter().map(|r| r.top).collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mut tops: Vec<f64> = Vec::new();
    for t in sorted {
        if tops.last().is_none_or(|&prev| (t - prev).abs() > 1.0) {
            tops.push(t);
        }
    }
    tops.len()
}

fn pptx_safety(font_size: f64, rects: &[Rect]) -> f64 {
    if line_count(rects) >= 2 {
        (font_size * 0.5).clamp(6.0, 24.0)
    } else {
        (font_size * 0.15).clamp(2.0, 6.0)
    }
}

fn line_boxes(rects: &[Rect], line_height: f64) -> Vec<Rect> {
    if line_height == 0.0 {
        return rects.to_vec();
    }
    rects
        .iter()
        .map(|r| {
            let deficit = ((r.height - line_height) / 2.0).max(0.0);
            Rect {
                left: r.left,
                right: r.right,
                width: r.width,
                top: r.top + deficit,
                bottom: r.bottom - deficit,
                height: r.height - 2.0 * deficit,
            }
        })
        .collect()
}

struct ActiveRecord<'a> {
    raw: &'a Value,
    id: String,
    z: i64,
    allow_overlap: bool,
    font_size: f64,
    opacity: f64,
    outer: Rect,
    content_bottom: f64,
    fit_rects: Vec<Rect>,
    rects: Vec<Rect>,
    ink: Vec<Rect>,
}

impl<'a> ActiveRecord<'a> {
    fn measured(&self) -> Value {
        let lines = union_rects(&self.fit_rects);
        json!({
            "outer": self.outer.to_ltrb_json(),
            "lines": lines.map(Rect::to_ltrb_json).unwrap_or(Value::Null),
            "contentBottom": self.content_bottom,
            "reserve": py_round(pptx_safety(self.font_size, &self.fit_rects), 1),
        })
    }
}

fn container_of<'a>(record: &ActiveRecord<'_>, shapes: &'a [Value]) -> Option<&'a Value> {
    let mut rects = record.rects.clone();
    if rects.is_empty() {
        return None;
    }
    rects.sort_by(|a, b| a.top.total_cmp(&b.top).then(a.left.total_cmp(&b.left)));
    let first_bottom = rects[0].bottom;
    let first: Vec<Rect> = rects.into_iter().filter(|r| r.top < first_bottom).collect();
    let line = union_rects(&first)?;
    let mut best: Option<(f64, &'a Value)> = None;
    for shape in shapes {
        if !shape
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let sz = shape.get("z").and_then(Value::as_i64).unwrap_or(-1);
        if sz >= record.z {
            continue;
        }
        let Some(box_r) = shape.get("outer").and_then(Rect::from_value) else {
            continue;
        };
        if line.left < box_r.left
            || line.right > box_r.right
            || !(box_r.top <= line.top && line.top < box_r.bottom)
        {
            continue;
        }
        let area = (box_r.right - box_r.left) * (box_r.bottom - box_r.top);
        if best.is_none_or(|(ba, _)| area < ba) {
            best = Some((area, shape));
        }
    }
    best.map(|(_, s)| s)
}

fn text_background(
    record: &ActiveRecord<'_>,
    graphics: &[Value],
    occluders: &[Value],
    page_background: &str,
) -> Option<[f64; 4]> {
    let lines = union_rects(&record.rects)?;
    for image in occluders {
        if image
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            && image.get("z").and_then(Value::as_i64).unwrap_or(-1) < record.z
        {
            if let Some(outer) = image.get("outer").and_then(Rect::from_value) {
                if intersection(lines, outer, 0.0).0 > 0.0 {
                    return None;
                }
            }
        }
    }
    let mut best: Option<(i64, &Value)> = None;
    for g in graphics {
        if !g.get("visible").and_then(Value::as_bool).unwrap_or(false)
            || !g.get("filled").and_then(Value::as_bool).unwrap_or(false)
        {
            continue;
        }
        let gz = g.get("z").and_then(Value::as_i64).unwrap_or(-1);
        if gz >= record.z {
            continue;
        }
        let Some(outer) = g.get("outer").and_then(Rect::from_value) else {
            continue;
        };
        if outer.left <= lines.left
            && outer.right >= lines.right
            && outer.top <= lines.top
            && outer.bottom >= lines.bottom
            && best.is_none_or(|(bz, _)| gz > bz)
        {
            best = Some((gz, g));
        }
    }
    if let Some((_, top)) = best {
        let fill = rgba(top.get("fill").unwrap_or(&Value::Null))?;
        if top.get("opaque").and_then(Value::as_bool).unwrap_or(false) && fill[3] >= 1.0 {
            return Some(fill);
        }
        return None;
    }
    let page = rgba(&Value::String(page_background.to_string()))?;
    if page[3] >= 1.0 {
        Some(page)
    } else {
        None
    }
}

fn rect_distance(point: (f64, f64), box_r: Rect) -> f64 {
    let dx = (box_r.left - point.0).max(0.0).max(point.0 - box_r.right);
    let dy = (box_r.top - point.1).max(0.0).max(point.1 - box_r.bottom);
    dx.hypot(dy)
}

fn ray_entry(
    tip: (f64, f64),
    source: (f64, f64),
    line_id: &str,
    boxes: &[(String, Rect)],
) -> Option<(f64, String)> {
    let length = (tip.0 - source.0).hypot(tip.1 - source.1);
    if length == 0.0 {
        return None;
    }
    let dx = (tip.0 - source.0) / length;
    let dy = (tip.1 - source.1) / length;
    let mut best: Option<(f64, &str)> = None;
    for (box_id, box_r) in boxes {
        if box_id == line_id || rect_distance(source, *box_r) == 0.0 {
            continue;
        }
        let mut low = 0.0f64;
        let mut high = f64::INFINITY;
        for (origin, step, lo, hi) in [
            (tip.0, dx, box_r.left, box_r.right),
            (tip.1, dy, box_r.top, box_r.bottom),
        ] {
            if step == 0.0 {
                if !(lo <= origin && origin <= hi) {
                    low = 1.0;
                    high = 0.0;
                }
                continue;
            }
            let a = (lo - origin) / step;
            let b = (hi - origin) / step;
            low = low.max(a.min(b));
            high = high.min(a.max(b));
        }
        if low <= high && high > 0.0 && best.is_none_or(|(bl, _)| low < bl) {
            best = Some((low, box_id.as_str()));
        }
    }
    best.map(|(d, id)| (d.max(0.0), id.to_string()))
}

fn arrow_findings(page_index: usize, graphics: &[Value], boxes: &[(String, Rect)]) -> Vec<Value> {
    let mut findings = Vec::new();
    for graphic in graphics {
        if graphic.get("kind").and_then(Value::as_str) != Some("line")
            || !graphic
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        let points: Vec<(f64, f64)> = graphic
            .get("points")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|p| {
                        let pa = p.as_array()?;
                        Some((pa.first()?.as_f64()?, pa.get(1)?.as_f64()?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        if points.len() < 2 {
            continue;
        }
        let sw = graphic
            .get("strokeWidth")
            .and_then(Value::as_f64)
            .filter(|&v| v != 0.0)
            .unwrap_or(1.0);
        let reach = ARROWHEAD_LENGTH * sw;
        let gid = py_str_or_empty(graphic.get("id"));
        let arrows = graphic
            .get("arrows")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        for (end, has_arrow) in arrows.iter().enumerate() {
            if !has_arrow.as_bool().unwrap_or(false) {
                continue;
            }
            let (tip, source) = if end != 0 {
                (points[points.len() - 1], points[0])
            } else {
                (points[0], points[points.len() - 1])
            };
            let entry = ray_entry(tip, source, &gid, boxes);
            if entry.as_ref().is_some_and(|(d, _)| *d <= reach) {
                continue;
            }
            let mut finding = json!({
                "type": "arrow_to_nothing",
                "page": page_index + 1,
                "elements": [gid],
                "end": end,
                "tip": [tip.0, tip.1],
                "message": format!(
                    "page {}: the arrow \"{gid}\" ends at x={:.0}, y={:.0}, pointing at no element",
                    page_index + 1, tip.0, tip.1
                ),
            });
            if let Some((gap, target)) = entry {
                let length = (tip.0 - source.0).hypot(tip.1 - source.1);
                let rx = tip.0 + (tip.0 - source.0) / length * gap;
                let ry = tip.1 + (tip.1 - source.1) / length * gap;
                if let Some(m) = finding.as_object_mut() {
                    m.insert("target".to_string(), Value::String(target.clone()));
                    m.insert("gap".to_string(), json!(py_round_i64(gap)));
                    m.insert("reach_point".to_string(), json!([rx, ry]));
                    m.insert(
                        "message".to_string(),
                        Value::String(format!(
                            "page {}: the arrow \"{gid}\" ends at x={:.0}, y={:.0} and stops {gap:.0}px short of \"{target}\"",
                            page_index + 1, tip.0, tip.1
                        )),
                    );
                }
            }
            findings.push(finding);
        }
    }
    findings
}

pub fn page_findings(
    records: &[Value],
    page_index: usize,
    tolerance: f64,
    occluders: &[Value],
    shapes: &[Value],
    graphics: &[Value],
    charts: &[Value],
    page_background: &str,
    targets: &[Value],
) -> Vec<Value> {
    let mut findings: Vec<Value> = Vec::new();
    let active: Vec<ActiveRecord<'_>> = records
        .iter()
        .filter(|r| r.get("visible").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|r| {
            let outer = r.get("outer").and_then(Rect::from_value)?;
            let content_rects = parse_rects(r.get("rects"));
            let lh = r.get("lineHeight").and_then(Value::as_f64).unwrap_or(0.0);
            let rects = line_boxes(&content_rects, lh);
            // Blank blocks already have their CSS line height. Include them in fit
            // and repair, but keep their full widths out of painted-text checks.
            let mut fit_rects = parse_rects(r.get("blankRects"));
            let content_bottom = content_rects
                .iter()
                .chain(&fit_rects)
                .map(|rect| rect.bottom)
                .reduce(f64::max)
                .unwrap_or(0.0);
            fit_rects.extend_from_slice(&rects);
            Some(ActiveRecord {
                raw: r,
                id: py_str_or_empty(r.get("id")),
                z: r.get("z").and_then(Value::as_i64).unwrap_or(-1),
                allow_overlap: r
                    .get("allowOverlap")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                font_size: r.get("fontSize").and_then(Value::as_f64).unwrap_or(0.0),
                opacity: r.get("opacity").and_then(Value::as_f64).unwrap_or(1.0),
                outer,
                content_bottom,
                fit_rects,
                rects,
                ink: parse_rects(r.get("ink")),
            })
        })
        .collect();

    for record in &active {
        let Some(actual) = union_rects(&record.fit_rects) else {
            continue;
        };
        let mut overflow = Map::new();
        for (k, v) in [
            ("left", (record.outer.left - actual.left).max(0.0)),
            ("top", (record.outer.top - actual.top).max(0.0)),
            ("right", (actual.right - record.outer.right).max(0.0)),
            ("bottom", (actual.bottom - record.outer.bottom).max(0.0)),
        ] {
            if v > tolerance {
                overflow.insert(k.to_string(), json!(py_round(v, 1)));
            }
        }
        if !overflow.is_empty() {
            let ov_val = Value::Object(overflow);
            findings.push(json!({
                "type": "text_overflow",
                "page": page_index + 1,
                "elements": [record.id],
                "overflow": ov_val,
                "required": py_round(pptx_safety(record.font_size, &record.fit_rects), 1),
                "measured": { record.id.clone(): record.measured() },
                "message": format!(
                    "page {}: text \"{}\" overflows its bounds ({})",
                    page_index + 1, record.id, py_repr(&ov_val)
                ),
            }));
        } else if line_count(&record.fit_rects) >= 2 {
            let clearance = record.outer.bottom - record.content_bottom;
            let needed = pptx_safety(record.font_size, &record.fit_rects);
            if clearance < needed {
                findings.push(json!({
                    "type": "pptx_text_overflow_risk",
                    "page": page_index + 1,
                    "elements": [record.id],
                    "clearance": py_round(clearance, 1),
                    "required": py_round(needed, 1),
                    "measured": { record.id.clone(): record.measured() },
                    "message": format!(
                        "page {}: multiline text \"{}\" has only {clearance:.1}px bottom clearance; reserve at least {needed:.1}px for PowerPoint font metrics",
                        page_index + 1, record.id
                    ),
                }));
            }
        }
    }

    for (i, first) in active.iter().enumerate() {
        if first.allow_overlap {
            continue;
        }
        for second in &active[i + 1..] {
            if second.allow_overlap {
                continue;
            }
            let mut best = (0.0f64, 0.0f64);
            for &a in &first.rects {
                for &b in &second.rects {
                    let hit = intersection(a, b, tolerance);
                    if hit.0 * hit.1 > best.0 * best.1 {
                        best = hit;
                    }
                }
            }
            if best.0 <= 0.0 || best.1 <= 0.0 || best.0 * best.1 < 8.0 {
                continue;
            }
            let overlap = json!({
                "width": py_round(best.0, 1),
                "height": py_round(best.1, 1),
            });
            findings.push(json!({
                "type": "text_collision",
                "page": page_index + 1,
                "elements": [first.id, second.id],
                "overlap": overlap,
                "measured": {
                    first.id.clone(): first.measured(),
                    second.id.clone(): second.measured(),
                },
                "message": format!(
                    "page {}: text \"{}\" collides with \"{}\" ({})",
                    page_index + 1, first.id, second.id, py_repr(&overlap)
                ),
            }));
        }
    }

    for record in &active {
        let Some(container) = container_of(record, shapes) else {
            continue;
        };
        let Some(actual) = union_rects(&record.rects) else {
            continue;
        };
        let Some(box_r) = container.get("outer").and_then(Rect::from_value) else {
            continue;
        };
        let mut outside = Map::new();
        for (k, v) in [
            ("left", (box_r.left - actual.left).max(0.0)),
            ("top", (box_r.top - actual.top).max(0.0)),
            ("right", (actual.right - box_r.right).max(0.0)),
            ("bottom", (actual.bottom - box_r.bottom).max(0.0)),
        ] {
            if v > tolerance {
                outside.insert(k.to_string(), json!(py_round(v, 1)));
            }
        }
        if !outside.is_empty() {
            let out_val = Value::Object(outside);
            let cid = py_str_or_empty(container.get("id"));
            findings.push(json!({
                "type": "text_outside_container",
                "page": page_index + 1,
                "elements": [record.id, cid],
                "outside": out_val,
                "container": container.get("outer").cloned().unwrap_or(Value::Null),
                "measured": { record.id.clone(): record.measured() },
                "message": format!(
                    "page {}: text \"{}\" runs outside its container \"{cid}\" ({})",
                    page_index + 1, record.id, py_repr(&out_val)
                ),
            }));
        }
    }

    for record in &active {
        if record.allow_overlap {
            continue;
        }
        let container_id = container_of(record, shapes).map(|c| py_str_or_empty(c.get("id")));
        let boxes: Vec<Rect> = record
            .ink
            .iter()
            .map(|r| Rect {
                left: r.left + tolerance,
                top: r.top + tolerance,
                right: r.right - tolerance,
                bottom: r.bottom - tolerance,
                width: r.width - 2.0 * tolerance,
                height: r.height - 2.0 * tolerance,
            })
            .collect();
        for graphic in graphics {
            if !graphic
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let gid = py_str_or_empty(graphic.get("id"));
            if container_id.as_deref() == Some(gid.as_str()) {
                continue;
            }
            let gz = graphic.get("z").and_then(Value::as_i64).unwrap_or(-1);
            let above = gz > record.z;
            let stroked = graphic
                .get("stroked")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let filled = graphic
                .get("filled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let opaque = graphic
                .get("opaque")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if !(stroked || (filled && (above || opaque))) {
                continue;
            }
            let hits: Vec<(f64, f64)> = graphic
                .get("points")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|p| {
                            let pa = p.as_array()?;
                            let x = pa.first()?.as_f64()?;
                            let y = pa.get(1)?.as_f64()?;
                            if boxes
                                .iter()
                                .any(|b| b.left < x && x < b.right && b.top < y && y < b.bottom)
                            {
                                Some((x, y))
                            } else {
                                None
                            }
                        })
                        .collect()
                })
                .unwrap_or_default();
            if hits.is_empty() {
                continue;
            }
            let left = hits.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
            let top = hits.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
            let right = hits.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            let bottom = hits.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
            let kind = py_str_or_empty(graphic.get("kind"));
            findings.push(json!({
                "type": "stroke_through_text",
                "page": page_index + 1,
                "elements": [record.id, gid],
                "crossing": {
                    "left": py_round(left, 1),
                    "top": py_round(top, 1),
                    "right": py_round(right, 1),
                    "bottom": py_round(bottom, 1),
                },
                "strokeWidth": graphic.get("strokeWidth").cloned().filter(|v| !v.is_null()).unwrap_or(json!(0)),
                "measured": { record.id.clone(): record.measured() },
                "message": format!(
                    "page {}: the {kind} \"{gid}\" draws through text \"{}\" at x={left:.0}..{right:.0}, y={top:.0}..{bottom:.0}",
                    page_index + 1, record.id
                ),
            }));
        }
    }

    for record in &active {
        let Some(background) = text_background(record, graphics, occluders, page_background) else {
            continue;
        };
        let rec_color = record.raw.get("color");
        let mut worst: Option<(f64, f64, String)> = None;
        if let Some(runs) = record.raw.get("colors").and_then(Value::as_array) {
            for run in runs {
                let run_col = run.get("color");
                if run_col != rec_color {
                    continue;
                }
                let Some(colour) = rgba(run_col.unwrap_or(&Value::Null)) else {
                    continue;
                };
                let size = run.get("size").and_then(Value::as_f64).unwrap_or(0.0);
                let bold = run.get("bold").and_then(Value::as_bool).unwrap_or(false);
                let large = size >= WCAG_LARGE_TEXT_PX || (bold && size >= WCAG_LARGE_BOLD_TEXT_PX);
                let needed = if large {
                    WCAG_LARGE_TEXT_CONTRAST
                } else {
                    WCAG_TEXT_CONTRAST
                };
                let ratio = contrast(colour, background, colour[3] * record.opacity);
                if ratio < needed && worst.as_ref().is_none_or(|w| ratio < w.0) {
                    worst = Some((ratio, needed, py_str_or_empty(run_col)));
                }
            }
        }
        if let Some((ratio, needed, col_str)) = worst {
            findings.push(json!({
                "type": "text_contrast",
                "page": page_index + 1,
                "elements": [record.id],
                "contrast": py_round(ratio, 2),
                "required": needed,
                "message": format!(
                    "page {}: text \"{}\" colour {col_str} has contrast {ratio:.2}:1 against its background (WCAG minimum {}:1)",
                    page_index + 1, record.id, py_float_str(needed)
                ),
            }));
        }
    }

    let mut target_boxes: Vec<(String, Rect)> = Vec::new();
    for r in &active {
        if let Some(u) = union_rects(&r.rects) {
            target_boxes.push((r.id.clone(), u));
        }
    }
    for g in graphics {
        if g.get("visible").and_then(Value::as_bool).unwrap_or(false)
            && g.get("kind").and_then(Value::as_str) == Some("shape")
        {
            if let Some(o) = g.get("outer").and_then(Rect::from_value) {
                target_boxes.push((py_str_or_empty(g.get("id")), o));
            }
        }
    }
    for list in [occluders, charts, targets] {
        for item in list {
            if item
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                if let Some(o) = item.get("outer").and_then(Rect::from_value) {
                    target_boxes.push((py_str_or_empty(item.get("id")), o));
                }
            }
        }
    }
    findings.extend(arrow_findings(page_index, graphics, &target_boxes));

    for chart in charts {
        if !chart
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            continue;
        }
        let Some(box_r) = chart.get("outer").and_then(Rect::from_value) else {
            continue;
        };
        let cz = chart.get("z").and_then(Value::as_i64).unwrap_or(-1);
        let cid = py_str_or_empty(chart.get("id"));
        for graphic in graphics {
            if !graphic
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                continue;
            }
            let gz = graphic.get("z").and_then(Value::as_i64).unwrap_or(-1);
            if gz <= cz {
                continue;
            }
            if !(graphic
                .get("stroked")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || graphic
                    .get("filled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false))
            {
                continue;
            }
            let hits_inside = graphic
                .get("points")
                .and_then(Value::as_array)
                .is_some_and(|pts| {
                    pts.iter().any(|p| {
                        p.as_array().is_some_and(|pa| {
                            let (Some(x), Some(y)) = (
                                pa.first().and_then(Value::as_f64),
                                pa.get(1).and_then(Value::as_f64),
                            ) else {
                                return false;
                            };
                            box_r.left + tolerance < x
                                && x < box_r.right - tolerance
                                && box_r.top + tolerance < y
                                && y < box_r.bottom - tolerance
                        })
                    })
                });
            if !hits_inside {
                continue;
            }
            let gid = py_str_or_empty(graphic.get("id"));
            let kind = py_str_or_empty(graphic.get("kind"));
            findings.push(json!({
                "type": "graphic_over_chart",
                "page": page_index + 1,
                "elements": [gid, cid],
                "message": format!(
                    "page {}: the {kind} \"{gid}\" is drawn over chart \"{cid}\"",
                    page_index + 1
                ),
            }));
        }
    }

    for record in &active {
        let Some(mut safe) = union_rects(&record.rects) else {
            continue;
        };
        safe.bottom += pptx_safety(record.font_size, &record.rects);
        for occluder in occluders {
            if !occluder
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || occluder.get("z").and_then(Value::as_i64).unwrap_or(-1) <= record.z
            {
                continue;
            }
            let Some(outer) = occluder.get("outer").and_then(Rect::from_value) else {
                continue;
            };
            let (width, height) = intersection(safe, outer, tolerance);
            if width <= 0.0 || height <= 0.0 || width * height < 8.0 {
                continue;
            }
            let overlap = json!({
                "width": py_round(width, 1),
                "height": py_round(height, 1),
            });
            let oid = py_str_or_empty(occluder.get("id"));
            findings.push(json!({
                "type": "text_image_occlusion_risk",
                "page": page_index + 1,
                "elements": [record.id, oid],
                "overlap": overlap,
                "message": format!(
                    "page {}: later image \"{oid}\" can cover PowerPoint overflow from text \"{}\" ({})",
                    page_index + 1, record.id, py_repr(&overlap)
                ),
            }));
        }
    }

    findings
}

pub fn contrast_shortfall(
    colour: &Value,
    background: &Value,
    size: f64,
    bold: bool,
) -> Option<(f64, f64)> {
    let fg = rgba(colour)?;
    let bg = rgba(background)?;
    if bg[3] < 1.0 {
        return None;
    }
    let large = size >= WCAG_LARGE_TEXT_PX || (bold && size >= WCAG_LARGE_BOLD_TEXT_PX);
    let needed = if large {
        WCAG_LARGE_TEXT_CONTRAST
    } else {
        WCAG_TEXT_CONTRAST
    };
    let ratio = contrast(fg, bg, fg[3]);
    if ratio < needed {
        Some((ratio, needed))
    } else {
        None
    }
}

pub fn cell_contrast(cells: &[Value], page_index: usize) -> Vec<Value> {
    let mut order: Vec<String> = Vec::new();
    let mut worst: HashMap<String, ((f64, f64), &Value)> = HashMap::new();
    for cell in cells {
        let size = cell.get("size").and_then(Value::as_f64).unwrap_or(0.0);
        let bold = cell.get("bold").and_then(Value::as_bool).unwrap_or(false);
        if let Some(short) = contrast_shortfall(
            cell.get("color").unwrap_or(&Value::Null),
            cell.get("background").unwrap_or(&Value::Null),
            size,
            bold,
        ) {
            let tid = py_str_or_empty(cell.get("table"));
            match worst.get(&tid) {
                None => {
                    order.push(tid.clone());
                    worst.insert(tid, (short, cell));
                }
                Some((prev, _)) if short.0 < prev.0 => {
                    worst.insert(tid, (short, cell));
                }
                _ => {}
            }
        }
    }
    order
        .into_iter()
        .filter_map(|tid| {
            let (short, cell) = worst.get(&tid)?;
            let text = py_str_or_empty(cell.get("text"));
            let col = py_str_or_empty(cell.get("color"));
            let bg = py_str_or_empty(cell.get("background"));
            Some(json!({
                "type": "text_contrast",
                "page": page_index + 1,
                "elements": [tid],
                "contrast": py_round(short.0, 2),
                "required": short.1,
                "message": format!(
                    "page {}: table \"{tid}\" cell \"{text}\" colour {col} on {bg} has contrast {:.2}:1 (WCAG minimum {}:1)",
                    page_index + 1, short.0, py_float_str(short.1)
                ),
            }))
        })
        .collect()
}

pub fn table_overflow(tables: &[Value], page_index: usize, tolerance: f64) -> Vec<Value> {
    let mut findings = Vec::new();
    for table in tables {
        let (Some(grid), Some(outer)) = (
            table.get("grid").and_then(Rect::from_value),
            table.get("outer").and_then(Rect::from_value),
        ) else {
            continue;
        };
        let below = grid.bottom - outer.bottom;
        let beside = grid.right - outer.right;
        if below <= tolerance && beside <= tolerance {
            continue;
        }
        let height = grid.bottom - outer.top;
        let width = grid.right - outer.left;
        let tid = py_str_or_empty(table.get("id"));
        findings.push(json!({
            "type": "table_overflow",
            "page": page_index + 1,
            "elements": [tid],
            "message": format!(
                "page {}: table \"{tid}\" renders {width:.0}x{height:.0}px but its box is {:.0}x{:.0}px, so its rows run over the elements around it. Give the box that size only where that space is empty; otherwise drop rows or columns the claim does not need, or shorten header and cell text. Keep the numbers the page claims.",
                page_index + 1,
                outer.right - outer.left,
                outer.bottom - outer.top
            ),
        }));
    }
    findings
}

pub fn text_over_table(
    records: &[Value],
    tables: &[Value],
    page_index: usize,
    tolerance: f64,
) -> Vec<Value> {
    let mut findings = Vec::new();
    for record in records {
        if !record
            .get("visible")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || record
                .get("allowOverlap")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        let rects = parse_rects(record.get("rects"));
        let Some(lines) = union_rects(&rects) else {
            continue;
        };
        let rid = py_str_or_empty(record.get("id"));
        for table in tables {
            let Some(grid) = table.get("grid").and_then(Rect::from_value) else {
                continue;
            };
            let (width, height) = intersection(lines, grid, tolerance);
            if width <= 0.0 || height <= 0.0 {
                continue;
            }
            let tid = py_str_or_empty(table.get("id"));
            findings.push(json!({
                "type": "text_table_collision",
                "page": page_index + 1,
                "elements": [rid, tid],
                "message": format!(
                    "page {}: text \"{rid}\" is painted over table \"{tid}\" ({width:.0}x{height:.0}px of its rows): table y={:.0}..{:.0}, text y={:.0}..{:.0}. Move the text or the table clear of each other into empty space, or shorten the table; keep the numbers the page claims.",
                    page_index + 1, grid.top, grid.bottom, lines.top, lines.bottom
                ),
            }));
        }
    }
    findings
}

pub fn sketched_plots(page_data: &Value, page_index: usize) -> Vec<Value> {
    if !page_data.is_object() {
        return Vec::new();
    }
    let elements = match expand_page_components(page_data) {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };
    let mut findings = Vec::new();
    for el in &elements {
        if el.get("elementType").and_then(Value::as_str) != Some("line") {
            continue;
        }
        let has_arrow = el.get("arrow").and_then(Value::as_array).is_some_and(|a| {
            a.iter().any(|v| match v {
                Value::Null => false,
                Value::Bool(b) => *b,
                Value::String(s) => !s.is_empty(),
                Value::Number(n) => n.as_f64().unwrap_or(0.0) != 0.0,
                _ => true,
            })
        });
        if has_arrow {
            continue;
        }
        let mut points: Vec<(f64, f64)> = Vec::new();
        for tok in py_str_or_empty(el.get("points")).split_whitespace() {
            if let Some((a, b)) = tok.split_once(',') {
                if let (Ok(x), Ok(y)) = (a.parse::<f64>(), b.parse::<f64>()) {
                    points.push((x, y));
                }
            }
        }
        if points.len() < 3
            || !points
                .windows(2)
                .any(|w| w[0].0 != w[1].0 && w[0].1 != w[1].1)
        {
            continue;
        }
        let eid = py_str_or_empty(el.get("elementId"));
        findings.push(json!({
            "type": "sketched_plot",
            "page": page_index + 1,
            "elements": [eid],
            "message": format!(
                "page {}: line \"{eid}\" sketches a curve through {} points",
                page_index + 1, points.len()
            ),
        }));
    }
    findings
}

pub fn page_line_breaks(records: &[Value], page_index: usize) -> Vec<Value> {
    let mut out = Vec::new();
    for r in records {
        if !r.get("visible").and_then(Value::as_bool).unwrap_or(false) {
            continue;
        }
        let widow = r.get("widow").and_then(Value::as_bool).unwrap_or(false);
        let split = r.get("split").and_then(Value::as_bool).unwrap_or(false);
        let phrase: Vec<i64> = r
            .get("phraseBreaks")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        if !(widow || split || !phrase.is_empty()) {
            continue;
        }
        let mut kinds = Vec::new();
        if widow {
            kinds.push("a single-word last line");
        }
        if split {
            kinds.push("a word split across lines");
        }
        if !phrase.is_empty() {
            kinds.push("heading lines not broken at their most balanced phrase boundaries");
        }
        let rid = py_str_or_empty(r.get("id"));
        out.push(json!({
            "phraseBreaks": phrase,
            "type": "text_line_break",
            "page": page_index + 1,
            "elements": [rid],
            "widow": widow,
            "split": split,
            "painted": r.get("painted").and_then(Value::as_bool).unwrap_or(false),
            "innerWidth": r.get("innerWidth").and_then(Value::as_f64).unwrap_or(0.0),
            "balancedWidth": r.get("balancedWidth").and_then(Value::as_f64).unwrap_or(0.0),
            "cleanWidth": r.get("cleanWidth").and_then(Value::as_f64).unwrap_or(0.0),
            "message": format!(
                "page {}: text \"{rid}\" has {}",
                page_index + 1,
                kinds.join(" and ")
            ),
        }));
    }
    out
}

pub fn analyze_page_measurement(
    measurement: &Value,
    page_raw: &Value,
    page_index: usize,
    tolerance: f64,
) -> Value {
    let empty: Vec<Value> = Vec::new();
    let records = measurement
        .get("texts")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let occluders = measurement
        .get("occluders")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let shapes = measurement
        .get("shapes")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let graphics = measurement
        .get("graphics")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let charts = measurement
        .get("charts")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let targets = measurement
        .get("targets")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let cells = measurement
        .get("cells")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let tables = measurement
        .get("tables")
        .and_then(Value::as_array)
        .unwrap_or(&empty);
    let page_bg = measurement
        .get("pageBackground")
        .and_then(Value::as_str)
        .unwrap_or("");

    let mut findings = page_findings(
        records, page_index, tolerance, occluders, shapes, graphics, charts, page_bg, targets,
    );
    findings.extend(sketched_plots(page_raw, page_index));
    findings.extend(cell_contrast(cells, page_index));
    findings.extend(table_overflow(tables, page_index, tolerance));
    findings.extend(text_over_table(records, tables, page_index, tolerance));
    let breaks = page_line_breaks(records, page_index);
    json!({
        "index": page_index,
        "ok": findings.is_empty(),
        "findings": findings,
        "line_breaks": breaks,
        "elementsMeasured": records.len(),
    })
}

pub fn heading_ids(elements: &[Value]) -> Vec<String> {
    elements
        .iter()
        .filter(|e| {
            e.is_object()
                && e.get("elementType").and_then(Value::as_str) == Some("text")
                && e.get("content")
                    .and_then(Value::as_object)
                    .and_then(|c| c.get("style"))
                    .and_then(Value::as_str)
                    == Some("$title")
        })
        .map(|e| py_str(e.get("elementId").unwrap_or(&Value::Null)))
        .collect()
}

fn text_elements(page_data: &Value) -> HashMap<String, &Value> {
    let mut out = HashMap::new();
    if let Some(elements) = page_data.get("elements").and_then(Value::as_array) {
        for el in elements {
            if el.is_object()
                && el.get("elementType").and_then(Value::as_str) == Some("text")
                && el.get("content").is_some_and(Value::is_object)
                && el
                    .get("bounds")
                    .and_then(Value::as_array)
                    .is_some_and(|b| b.len() == 4)
            {
                if let Some(id) = el.get("elementId").and_then(Value::as_str) {
                    out.insert(id.to_string(), el);
                }
            }
        }
    }
    out
}

fn valign_of(el: &Value) -> String {
    el.get("content")
        .and_then(|c| c.get("align"))
        .and_then(Value::as_array)
        .and_then(|a| a.get(1))
        .and_then(Value::as_str)
        .unwrap_or("top")
        .to_string()
}

pub fn with_line_breaks(text: &str, counts: &[i64]) -> String {
    let targets: HashSet<i64> = counts.iter().copied().filter(|&c| c > 0).collect();
    let mut out = String::new();
    let mut seen = 0i64;
    let mut at_break = false;
    for m in source_token_re().find_iter(text) {
        let tok = m.as_str();
        let visible = !tok.starts_with('<');
        let space = visible && html_unescape(tok).chars().all(char::is_whitespace);
        if at_break && space {
            continue;
        }
        out.push_str(tok);
        if visible && !space {
            seen += 1;
            at_break = targets.contains(&seen);
            if at_break {
                out.push_str("<br/>");
            }
        }
    }
    out
}

pub fn line_break_repairs(page_data: &Value, breaks: &[Value]) -> Map<String, Value> {
    let texts = text_elements(page_data);
    let mut repairs = Map::new();
    for flaw in breaks {
        let Some(eid) = flaw
            .get("elements")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(element) = texts.get(eid) else {
            continue;
        };
        let content = element.get("content").unwrap_or(&Value::Null);
        let phrase: Vec<i64> = flaw
            .get("phraseBreaks")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_i64).collect())
            .unwrap_or_default();
        if !phrase.is_empty() {
            let txt = py_str_or_empty(content.get("text"));
            repairs.insert(
                eid.to_string(),
                json!({"text": with_line_breaks(&txt, &phrase)}),
            );
            continue;
        }
        let halign = content
            .get("align")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .unwrap_or("left");
        if !matches!(halign, "left" | "center" | "right")
            || flaw
                .get("painted")
                .and_then(Value::as_bool)
                .unwrap_or(false)
        {
            continue;
        }
        let clean = flaw
            .get("cleanWidth")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let target = if clean != 0.0 {
            clean
        } else if flaw.get("widow").and_then(Value::as_bool).unwrap_or(false) {
            flaw.get("balancedWidth")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        } else {
            0.0
        };
        if target == 0.0 {
            continue;
        }
        let b = element["bounds"].as_array().expect("4 bounds");
        let mut x = b[0].as_f64().unwrap_or(0.0);
        let y = b[1].as_f64().unwrap_or(0.0);
        let width = b[2].as_f64().unwrap_or(0.0);
        let height = b[3].as_f64().unwrap_or(0.0);
        let inner_w = flaw
            .get("innerWidth")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let narrowed = (width - inner_w + target).ceil();
        if !(0.0 < narrowed && narrowed < width) {
            continue;
        }
        if halign == "center" {
            x += (width - narrowed) / 2.0;
        } else if halign == "right" {
            x += width - narrowed;
        }
        repairs.insert(
            eid.to_string(),
            json!({
                "bounds": [
                    py_round(x, 1),
                    py_round(y, 1),
                    py_round(narrowed, 1),
                    py_round(height, 1),
                ],
                "valign": valign_of(element),
            }),
        );
    }
    repairs
}

fn is_vertical(finding: &Value) -> bool {
    let kind = finding.get("type").and_then(Value::as_str);
    if kind == Some("pptx_text_overflow_risk") {
        return true;
    }
    if kind != Some("text_overflow") {
        return false;
    }
    finding
        .get("overflow")
        .and_then(Value::as_object)
        .is_none_or(|m| m.keys().all(|k| k == "top" || k == "bottom"))
}

fn fitted_box(element: &Value, measured: &Value) -> ((f64, f64), String) {
    let b = element["bounds"].as_array().expect("4 bounds");
    let y = b[1].as_f64().unwrap_or(0.0);
    let height = b[3].as_f64().unwrap_or(0.0);
    let need_top = measured["lines"]["top"].as_f64().unwrap_or(y);
    let need_bottom = measured["contentBottom"].as_f64().unwrap_or(y + height)
        + measured["reserve"].as_f64().unwrap_or(0.0);
    let mut valign = valign_of(element);
    let (top, bottom) = if valign == "middle" {
        let centre = y + height / 2.0;
        let half = (height / 2.0)
            .max(centre - need_top)
            .max(need_bottom - centre);
        (centre - half, centre + half)
    } else if valign == "bottom" {
        valign = "top".to_string();
        (need_top, need_bottom)
    } else {
        (y.min(need_top), (y + height).max(need_bottom))
    };
    let top_f = top.floor();
    let bot_c = bottom.ceil();
    ((top_f, bot_c - top_f), valign)
}

fn rule_repairs(page_data: &Value, findings: &[Value], page_height: i64) -> Map<String, Value> {
    let mut lines: HashMap<String, &Value> = HashMap::new();
    if let Some(elements) = page_data.get("elements").and_then(Value::as_array) {
        for el in elements {
            if el.is_object()
                && el.get("elementType").and_then(Value::as_str) == Some("line")
                && el
                    .get("bounds")
                    .and_then(Value::as_array)
                    .is_some_and(|b| b.len() == 4)
            {
                if let Some(id) = el.get("elementId").and_then(Value::as_str) {
                    lines.insert(id.to_string(), el);
                }
            }
        }
    }
    let mut out = Map::new();
    for finding in findings {
        if finding.get("type").and_then(Value::as_str) != Some("stroke_through_text") {
            continue;
        }
        let Some(els) = finding.get("elements").and_then(Value::as_array) else {
            continue;
        };
        if els.len() < 2 {
            continue;
        }
        let text_id = els[0].as_str().unwrap_or_default();
        let line_id = els[1].as_str().unwrap_or_default();
        let Some(line_el) = lines.get(line_id) else {
            continue;
        };
        if out.contains_key(line_id) {
            continue;
        }
        let Some(measured) = finding.get("measured").and_then(|m| m.get(text_id)) else {
            continue;
        };
        let Some(crossing) = finding.get("crossing").and_then(Value::as_object) else {
            continue;
        };
        let b = line_el["bounds"].as_array().expect("4 bounds");
        let x = b[0].as_f64().unwrap_or(0.0);
        let y = b[1].as_f64().unwrap_or(0.0);
        let w = b[2].as_f64().unwrap_or(0.0);
        let h = b[3].as_f64().unwrap_or(0.0);
        let half = finding
            .get("strokeWidth")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            / 2.0;
        let box_v = &measured["lines"];
        let bl = box_v["left"].as_f64().unwrap_or(0.0);
        let bt = box_v["top"].as_f64().unwrap_or(0.0);
        let br = box_v["right"].as_f64().unwrap_or(0.0);
        let bb = box_v["bottom"].as_f64().unwrap_or(0.0);

        let mut dx = 0.0f64;
        let mut dy = 0.0f64;
        let ct = crossing.get("top").and_then(Value::as_f64);
        let cb = crossing.get("bottom").and_then(Value::as_f64);
        let cl = crossing.get("left").and_then(Value::as_f64);
        let cr = crossing.get("right").and_then(Value::as_f64);
        if let Some(rule) = ct.filter(|_| ct == cb) {
            dy = if rule - bt <= bb - rule {
                bt - half - rule
            } else {
                bb + half - rule
            };
        } else if let Some(rule) = cl.filter(|_| cl == cr) {
            let ct_v = ct.unwrap_or(0.0);
            let cb_v = cb.unwrap_or(0.0);
            if y + h <= bb && ct_v > bt {
                dy = bt - half - cb_v;
            } else if y >= bt && cb_v < bb {
                dy = bb + half - ct_v;
            } else {
                dx = if rule - bl <= br - rule {
                    bl - half - rule
                } else {
                    br + half - rule
                };
            }
        } else {
            continue;
        }
        let new_x = if dx < 0.0 {
            (x + dx).floor() as i64
        } else {
            (x + dx).ceil() as i64
        };
        let new_y = if dy < 0.0 {
            (y + dy).floor() as i64
        } else {
            (y + dy).ceil() as i64
        };
        if new_y < 0
            || (new_y as f64) + h > (page_height as f64)
            || new_x < 0
            || ((new_x as f64) == x && (new_y as f64) == y)
        {
            continue;
        }
        out.insert(
            line_id.to_string(),
            json!({
                "bounds": [new_x, new_y, py_round(w, 1), py_round(h, 1)]
            }),
        );
    }
    out
}

pub fn relayout_repairs(
    page_data: &Value,
    findings: &[Value],
    page_height: i64,
    move_dir: &str,
) -> Map<String, Value> {
    let texts = text_elements(page_data);
    let mut boxes: HashMap<String, [f64; 4]> = HashMap::new();
    let mut valigns: HashMap<String, String> = HashMap::new();
    for (eid, el) in &texts {
        let b = el["bounds"].as_array().expect("4 bounds");
        boxes.insert(
            eid.clone(),
            [
                b[0].as_f64().unwrap_or(0.0),
                b[1].as_f64().unwrap_or(0.0),
                b[2].as_f64().unwrap_or(0.0),
                b[3].as_f64().unwrap_or(0.0),
            ],
        );
        valigns.insert(eid.clone(), valign_of(el));
    }
    let mut changed: HashSet<String> = HashSet::new();

    for finding in findings {
        if !is_vertical(finding) {
            continue;
        }
        let Some(eid) = finding
            .get("elements")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        else {
            continue;
        };
        let Some(el) = texts.get(eid) else {
            continue;
        };
        let Some(measured) = finding.get("measured").and_then(|m| m.get(eid)) else {
            continue;
        };
        let ((y, h), valign) = fitted_box(el, measured);
        if y < 0.0 || y + h > page_height as f64 {
            continue;
        }
        if let Some(b) = boxes.get_mut(eid) {
            b[1] = y;
            b[3] = h;
        }
        valigns.insert(eid.to_string(), valign);
        changed.insert(eid.to_string());
    }

    for finding in findings {
        if finding.get("type").and_then(Value::as_str) != Some("text_collision") {
            continue;
        }
        let Some(els) = finding.get("elements").and_then(Value::as_array) else {
            continue;
        };
        if els.len() < 2 {
            continue;
        }
        let first = els[0].as_str().unwrap_or_default();
        let second = els[1].as_str().unwrap_or_default();
        let Some(measured) = finding.get("measured").and_then(Value::as_object) else {
            continue;
        };
        let (Some(m1), Some(m2)) = (measured.get(first), measured.get(second)) else {
            continue;
        };
        let t1 = m1["lines"]["top"].as_f64().unwrap_or(0.0);
        let t2 = m2["lines"]["top"].as_f64().unwrap_or(0.0);
        let (upper, lower, m_upper, m_lower) = if t1 <= t2 {
            (first, second, m1, m2)
        } else {
            (second, first, m2, m1)
        };
        let shift = (m_upper["lines"]["bottom"].as_f64().unwrap_or(0.0)
            + m_upper["reserve"].as_f64().unwrap_or(0.0)
            - m_lower["lines"]["top"].as_f64().unwrap_or(0.0))
        .ceil();
        let target = if move_dir == "lower" { lower } else { upper };
        if !texts.contains_key(target) || shift <= 0.0 {
            continue;
        }
        let cur = boxes[target];
        let y = cur[1] + if target == lower { shift } else { -shift };
        if y < 0.0 || y + cur[3] > page_height as f64 {
            continue;
        }
        if let Some(b) = boxes.get_mut(target) {
            b[1] = y;
        }
        changed.insert(target.to_string());
    }

    let mut keys: Vec<String> = changed.into_iter().collect();
    keys.sort();
    let mut out = Map::new();
    for eid in keys {
        let b = boxes[&eid];
        out.insert(
            eid.clone(),
            json!({
                "bounds": [
                    py_round(b[0], 1),
                    py_round(b[1], 1),
                    py_round(b[2], 1),
                    py_round(b[3], 1),
                ],
                "valign": valigns[&eid],
            }),
        );
    }
    for (k, v) in rule_repairs(page_data, findings, page_height) {
        out.insert(k, v);
    }
    for finding in findings {
        if finding.get("type").and_then(Value::as_str) != Some("text_contrast") {
            continue;
        }
        let Some(eid) = finding
            .get("elements")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
        else {
            continue;
        };
        if !texts.contains_key(eid) {
            continue;
        }
        let entry = out
            .entry(eid.to_string())
            .or_insert_with(|| Value::Object(Map::new()));
        if let Some(m) = entry.as_object_mut() {
            m.insert(
                "color".to_string(),
                Value::String(if move_dir == "lower" {
                    "$ink".to_string()
                } else {
                    "$bg".to_string()
                }),
            );
        }
    }
    out
}

pub fn apply_relayout(page_data_in: &Value, repairs: &Value) -> Value {
    let mut page_data = page_data_in.clone();
    let Some(rep_map) = repairs.as_object() else {
        return page_data;
    };
    if let Some(elements) = page_data.get_mut("elements").and_then(Value::as_array_mut) {
        for el in elements {
            let Some(eid) = el
                .get("elementId")
                .and_then(Value::as_str)
                .map(String::from)
            else {
                continue;
            };
            let Some(repair) = rep_map.get(&eid).and_then(Value::as_object) else {
                continue;
            };
            if let Some(col) = repair.get("color") {
                if let Some(c) = el.get_mut("content").and_then(Value::as_object_mut) {
                    c.insert("color".to_string(), col.clone());
                }
            }
            if let Some(txt) = repair.get("text") {
                if let Some(c) = el.get_mut("content").and_then(Value::as_object_mut) {
                    c.insert("text".to_string(), txt.clone());
                }
            }
            let Some(bounds) = repair.get("bounds") else {
                continue;
            };
            if let Some(obj) = el.as_object_mut() {
                obj.insert("bounds".to_string(), bounds.clone());
            }
            if let Some(v_new) = repair.get("valign").and_then(Value::as_str) {
                if valign_of(el) != v_new {
                    let horizontal = el
                        .get("content")
                        .and_then(|c| c.get("align"))
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(Value::as_str)
                        .unwrap_or("left")
                        .to_string();
                    if let Some(c) = el.get_mut("content").and_then(Value::as_object_mut) {
                        c.insert("align".to_string(), json!([horizontal, v_new]));
                    }
                }
            }
        }
    }
    page_data
}

fn visible_chars(element: Option<&&Value>) -> usize {
    let Some(el) = element else {
        return 0;
    };
    let raw = py_str_or_empty(el.get("content").and_then(|c| c.get("text")));
    let stripped = html_unescape(&replace_html_tags(&raw, ""));
    stripped.chars().filter(|c| !c.is_whitespace()).count()
}

pub fn findings_text(findings: &[Value], page_data: Option<&Value>) -> String {
    let empty_obj = json!({});
    let texts = text_elements(page_data.unwrap_or(&empty_obj));
    let mut lines = Vec::new();

    for finding in findings {
        let message = match finding.get("message") {
            Some(v) if !v.is_null() && v.as_str().is_none_or(|s| !s.is_empty()) => py_str(v),
            _ => py_repr(finding),
        };
        let measured = finding.get("measured").and_then(Value::as_object);
        let has_measured = measured.is_some_and(|m| !m.is_empty());
        let kind = finding.get("type").and_then(Value::as_str).unwrap_or("");
        let els = finding.get("elements").and_then(Value::as_array);

        if is_vertical(finding) && has_measured {
            let eid = els
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(m) = measured.and_then(|mp| mp.get(eid)) {
                let available = m["outer"]["bottom"].as_f64().unwrap_or(0.0)
                    - m["outer"]["top"].as_f64().unwrap_or(0.0);
                let needed = m["contentBottom"].as_f64().unwrap_or(0.0)
                    + m["reserve"].as_f64().unwrap_or(0.0)
                    - m["lines"]["top"].as_f64().unwrap_or(0.0);
                let chars = visible_chars(texts.get(eid));
                let cut = if chars > 0 && needed > available {
                    format!(
                        ", or cut this text to about {} characters (now {chars})",
                        ((chars as f64) * available / needed) as i64
                    )
                } else {
                    String::new()
                };
                lines.push(format!(
                    "{message}. The box is {available:.0}px tall and the text needs {needed:.0}px including the PowerPoint reserve: make the box {needed:.0}px tall only if that space is empty{cut}; keep its claim and numbers."
                ));
                continue;
            }
        } else if kind == "text_overflow" && has_measured {
            let eid = els
                .and_then(|a| a.first())
                .and_then(Value::as_str)
                .unwrap_or_default();
            if let Some(m) = measured.and_then(|mp| mp.get(eid)) {
                let box_w = m["outer"]["right"].as_f64().unwrap_or(0.0)
                    - m["outer"]["left"].as_f64().unwrap_or(0.0);
                let run_w = m["lines"]["right"].as_f64().unwrap_or(0.0)
                    - m["lines"]["left"].as_f64().unwrap_or(0.0);
                lines.push(format!(
                    "{message}. Its widest line, a run that cannot wrap (a path, identifier, long word or no-wrap label), is {run_w:.0}px; the box is {box_w:.0}px wide: widen the box to at least {run_w:.0}px only into empty space, otherwise replace that run with a shorter wording; keep its claim and numbers."
                ));
                continue;
            }
        } else if kind == "text_collision" && has_measured {
            if let (Some(e0), Some(e1), Some(mp)) = (
                els.and_then(|a| a.first()).and_then(Value::as_str),
                els.and_then(|a| a.get(1)).and_then(Value::as_str),
                measured,
            ) {
                if let (Some(m0), Some(m1)) = (mp.get(e0), mp.get(e1)) {
                    let (upper, lower, above, below) = if m0["lines"]["top"].as_f64().unwrap_or(0.0)
                        <= m1["lines"]["top"].as_f64().unwrap_or(0.0)
                    {
                        (e0, e1, m0, m1)
                    } else {
                        (e1, e0, m1, m0)
                    };
                    let available = below["lines"]["top"].as_f64().unwrap_or(0.0)
                        - above["reserve"].as_f64().unwrap_or(0.0)
                        - above["lines"]["top"].as_f64().unwrap_or(0.0);
                    let needed = above["contentBottom"].as_f64().unwrap_or(0.0)
                        - above["lines"]["top"].as_f64().unwrap_or(0.0);
                    let chars = visible_chars(texts.get(upper));
                    let cut = if chars > 0 && available > 0.0 && available < needed {
                        format!(
                            ", or cut \"{upper}\" to about {} characters (now {chars}) so it ends above \"{lower}\"",
                            ((chars as f64) * available / needed) as i64
                        )
                    } else {
                        String::new()
                    };
                    lines.push(format!(
                        "{message}. \"{upper}\" text ends at y={:.0} but \"{lower}\" text starts at y={:.0}: move one box clear into empty space{cut}; keep their claims and numbers.",
                        above["lines"]["bottom"].as_f64().unwrap_or(0.0),
                        below["lines"]["top"].as_f64().unwrap_or(0.0)
                    ));
                    continue;
                }
            }
        } else if kind == "text_outside_container" && has_measured {
            if let (Some(eid), Some(cid)) = (
                els.and_then(|a| a.first()).and_then(Value::as_str),
                els.and_then(|a| a.get(1)).and_then(Value::as_str),
            ) {
                if let (Some(m), Some(box_v)) = (
                    measured.and_then(|mp| mp.get(eid)),
                    finding.get("container"),
                ) {
                    let available = box_v["bottom"].as_f64().unwrap_or(0.0)
                        - m["lines"]["top"].as_f64().unwrap_or(0.0);
                    let needed = m["lines"]["bottom"].as_f64().unwrap_or(0.0)
                        - m["lines"]["top"].as_f64().unwrap_or(0.0);
                    let chars = visible_chars(texts.get(eid));
                    let cut = if chars > 0 && available > 0.0 && available < needed {
                        format!(
                            ", or cut this text to about {} characters (now {chars})",
                            ((chars as f64) * available / needed) as i64
                        )
                    } else {
                        String::new()
                    };
                    lines.push(format!(
                        "{message}. The text spans x={:.0}..{:.0}, y={:.0}..{:.0}; \"{cid}\" spans x={:.0}..{:.0}, y={:.0}..{:.0}: grow the container or move the text inside it, only into empty space{cut}; keep its claim and numbers.",
                        m["lines"]["left"].as_f64().unwrap_or(0.0),
                        m["lines"]["right"].as_f64().unwrap_or(0.0),
                        m["lines"]["top"].as_f64().unwrap_or(0.0),
                        m["lines"]["bottom"].as_f64().unwrap_or(0.0),
                        box_v["left"].as_f64().unwrap_or(0.0),
                        box_v["right"].as_f64().unwrap_or(0.0),
                        box_v["top"].as_f64().unwrap_or(0.0),
                        box_v["bottom"].as_f64().unwrap_or(0.0),
                    ));
                    continue;
                }
            }
        } else if kind == "stroke_through_text" {
            if let (Some(eid), Some(gid)) = (
                els.and_then(|a| a.first()).and_then(Value::as_str),
                els.and_then(|a| a.get(1)).and_then(Value::as_str),
            ) {
                lines.push(format!(
                    "{message}. Move or resize \"{gid}\" so its outline clears the text, or move \"{eid}\" clear of it, only into empty space; keep their claims and numbers."
                ));
                continue;
            }
        } else if kind == "text_contrast" {
            let req = finding
                .get("required")
                .map(py_str)
                .unwrap_or_else(|| "4.5".to_string());
            lines.push(format!(
                "{message}. Use a theme text colour that reaches {req}:1 on that background ($ink on light, $bg on dark), or move the text onto a background it contrasts with."
            ));
            continue;
        } else if kind == "arrow_to_nothing" {
            if let Some(target) = finding
                .get("target")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let rp = finding.get("reach_point").and_then(Value::as_array);
                let rx = rp
                    .and_then(|a| a.first())
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                let ry = rp
                    .and_then(|a| a.get(1))
                    .and_then(Value::as_f64)
                    .unwrap_or(0.0);
                lines.push(format!(
                    "{message}, whose drawn content starts at x={rx:.0}, y={ry:.0} along it: end the arrow there (or move \"{target}\" up to its tip), keeping its direction."
                ));
                continue;
            } else {
                lines.push(format!(
                    "{message}. End it on the element it points to; if it is an axis, a timeline or a decoration, drop its arrowhead."
                ));
                continue;
            }
        } else if kind == "sketched_plot" {
            lines.push(format!(
                "{message}. A hand-drawn curve encodes no values: its peaks and any markers on it do not match the data. Replace it with a chart element built from the evidence numbers, or state the shape in words; delete markers placed on it."
            ));
            continue;
        } else if kind == "graphic_over_chart" {
            if let (Some(gid), Some(cid)) = (
                els.and_then(|a| a.first()).and_then(Value::as_str),
                els.and_then(|a| a.get(1)).and_then(Value::as_str),
            ) {
                lines.push(format!(
                    "{message}. PowerPoint and LibreOffice lay out a native chart's plot area themselves, so a hand-placed marker, leader line or reference line never lands on its data. Delete \"{gid}\" and say it with the chart itself (a series for a reference value, data labels) or with a text outside \"{cid}\"'s bounds."
                ));
                continue;
            }
        }
        lines.push(message);
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contrast_shortfall_and_cell_contrast_enforce_wcag_normal_and_large_thresholds() {
        // #777777 on white is ~4.48:1 -> fails normal 4.5:1, passes large 24px (3.0:1).
        let normal_fail = contrast_shortfall(
            &json!("rgb(119, 119, 119)"),
            &json!("rgb(255, 255, 255)"),
            16.0,
            false,
        )
        .expect("fails normal WCAG 4.5:1");
        assert!(normal_fail.0 < 4.5);
        assert_eq!(normal_fail.1, 4.5);

        assert_eq!(
            contrast_shortfall(
                &json!("rgb(119, 119, 119)"),
                &json!("rgb(255, 255, 255)"),
                24.0,
                false,
            ),
            None
        );

        // Semi-transparent background cannot be judged statically -> None.
        assert_eq!(
            contrast_shortfall(
                &json!("rgb(200, 200, 200)"),
                &json!("rgba(255, 255, 255, 0.5)"),
                14.0,
                false,
            ),
            None
        );

        // cell_contrast picks the worst-contrast cell per table.
        let cells = vec![
            json!({"table": "tbl1", "color": "rgb(140, 140, 140)", "background": "rgb(255, 255, 255)", "size": 14, "bold": false, "text": "medium"}),
            json!({"table": "tbl1", "color": "rgb(220, 220, 220)", "background": "rgb(255, 255, 255)", "size": 14, "bold": false, "text": "faint"}),
            json!({"table": "tbl2", "color": "rgb(10, 10, 10)", "background": "rgb(255, 255, 255)", "size": 14, "bold": false, "text": "clear"}),
        ];
        let findings = cell_contrast(&cells, 0);
        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0]["type"], json!("text_contrast"));
        assert_eq!(findings[0]["elements"], json!(["tbl1"]));
        assert!(findings[0]["message"].as_str().unwrap().contains("faint"));
    }

    #[test]
    fn table_overflow_text_over_table_and_sketched_plots_detect_geometry_defects() {
        let tables = vec![json!({
            "id": "t1",
            "outer": {"left": 80.0, "top": 200.0, "right": 580.0, "bottom": 360.0},
            "grid": {"left": 80.0, "top": 200.0, "right": 580.0, "bottom": 430.0}
        })];
        let ov = table_overflow(&tables, 1, 2.0);
        assert_eq!(ov.len(), 1);
        assert_eq!(ov[0]["type"], json!("table_overflow"));
        assert_eq!(ov[0]["page"], json!(2));

        let records = vec![json!({
            "id": "caption",
            "visible": true,
            "allowOverlap": false,
            "rects": [{"left": 100.0, "top": 380.0, "right": 400.0, "bottom": 410.0}]
        })];
        let coll = text_over_table(&records, &tables, 1, 2.0);
        assert_eq!(coll.len(), 1);
        assert_eq!(coll[0]["type"], json!("text_table_collision"));
        assert_eq!(coll[0]["elements"], json!(["caption", "t1"]));

        // Diagonal polyline without arrows flags sketched_plot; orthogonal connector or arrow does not.
        let page = json!({
            "elements": [
                {"elementId": "curve", "elementType": "line", "points": "0,100 50,20 100,90"},
                {"elementId": "axis", "elementType": "line", "points": "0,100 100,100 100,0"},
                {"elementId": "arrow", "elementType": "line", "points": "0,100 50,20 100,90", "arrow": [false, true]}
            ]
        });
        let plots = sketched_plots(&page, 2);
        assert_eq!(plots.len(), 1);
        assert_eq!(plots[0]["type"], json!("sketched_plot"));
        assert_eq!(plots[0]["elements"], json!(["curve"]));
    }

    #[test]
    fn trailing_blank_paragraph_requires_room_even_with_shrink_fit() {
        let page = json!({"elements": [{
            "elementId": "t", "elementType": "text", "bounds": [0, 0, 200, 50],
            "content": {"text": "A\nB\n", "fit": "shrink", "fontSize": 20}
        }]});
        let mut measurement = json!({"texts": [{
            "id": "t", "visible": true, "fontSize": 20, "lineHeight": 20,
            "outer": {"left": 0, "top": 0, "right": 200, "bottom": 50},
            "rects": [
                {"left": 0, "top": 0, "right": 12, "bottom": 20},
                {"left": 0, "top": 20, "right": 12, "bottom": 40}
            ],
            "blankRects": [{"left": 0, "top": 40, "right": 200, "bottom": 60}]
        }, {
            "id": "label", "visible": true,
            "outer": {"left": 80, "top": 40, "right": 180, "bottom": 60},
            "rects": [{"left": 80, "top": 40, "right": 120, "bottom": 60}]
        }]});
        let analysis = analyze_page_measurement(&measurement, &page, 0, 2.0);
        let findings = analysis["findings"].as_array().unwrap();
        assert_eq!(findings.len(), 1, "{analysis}");
        assert_eq!(findings[0]["type"], "text_overflow");
        let repairs = relayout_repairs(&page, findings, 720, "lower");
        let updated = apply_relayout(&page, &Value::Object(repairs));
        assert_eq!(updated["elements"][0]["bounds"][3], 70.0);
        assert_eq!(
            updated["elements"][0]["content"],
            page["elements"][0]["content"]
        );
        // The label only intersects the blank line. Growing the box clears QA.
        measurement["texts"][0]["outer"]["bottom"] = updated["elements"][0]["bounds"][3].clone();
        let recheck = analyze_page_measurement(&measurement, &updated, 0, 2.0);
        assert_eq!(recheck["ok"], true, "{recheck}");
    }

    #[test]
    fn with_line_breaks_relayout_repairs_and_findings_text_preserve_markup_and_fix_layout() {
        let broken = with_line_breaks("<strong>核心</strong> 判断 结论", &[2]);
        assert_eq!(broken, "<strong>核心<br/></strong>判断 结论");

        let page = json!({
            "elements": [
                {
                    "elementId": "h1",
                    "elementType": "text",
                    "bounds": [80.0, 60.0, 500.0, 40.0],
                    "content": {"text": "Long heading text that overflows vertically", "align": ["left", "top"]}
                },
                {
                    "elementId": "body",
                    "elementType": "text",
                    "bounds": [80.0, 100.0, 500.0, 80.0],
                    "content": {"text": "Body text", "align": ["left", "top"]}
                }
            ]
        });
        let measurement = json!({
            "pageBackground": "rgb(255, 255, 255)",
            "texts": [
                {
                    "id": "h1",
                    "z": 0,
                    "visible": true,
                    "fontSize": 24.0,
                    "lineHeight": 28.0,
                    "opacity": 1.0,
                    "color": "rgb(17, 24, 39)",
                    "colors": [{"color": "rgb(17, 24, 39)", "size": 24.0, "bold": true}],
                    "outer": {"left": 80.0, "top": 60.0, "right": 580.0, "bottom": 100.0},
                    "rects": [
                        {"left": 80.0, "top": 60.0, "right": 560.0, "bottom": 88.0},
                        {"left": 80.0, "top": 90.0, "right": 420.0, "bottom": 118.0}
                    ],
                    "ink": [],
                    "widow": true,
                    "split": false,
                    "painted": false,
                    "innerWidth": 500.0,
                    "balancedWidth": 440.0,
                    "cleanWidth": 450.0,
                    "phraseBreaks": []
                }
            ]
        });
        let analysis = analyze_page_measurement(&measurement, &page, 0, 2.0);
        assert_eq!(analysis["ok"], json!(false));
        let findings = analysis["findings"].as_array().expect("findings");
        assert_eq!(findings[0]["type"], json!("text_overflow"));
        assert_eq!(analysis["line_breaks"][0]["type"], json!("text_line_break"));

        let repairs = relayout_repairs(&page, findings, 720, "lower");
        assert!(repairs.contains_key("h1"), "{repairs:?}");
        let updated = apply_relayout(&page, &Value::Object(repairs));
        let new_h = updated["elements"][0]["bounds"][3].as_f64().unwrap();
        assert!(new_h >= 70.0, "expected grown box height, got {new_h}");

        let prose = findings_text(findings, Some(&page));
        assert!(prose.contains("PowerPoint reserve"), "{prose}");
        assert!(prose.contains("cut this text to about"), "{prose}");
    }
}
