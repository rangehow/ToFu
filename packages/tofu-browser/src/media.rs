//! Page media inventory: fixed DOM script, acceptance, and rendering (`lib/browser/media.py`).

use serde_json::{json, Value};
use std::collections::HashSet;

use crate::content::{clean_text, observed_url_str_with_policy};
use crate::url_util::{char_slice, py_json_dumps, py_urljoin, val_to_str};

pub const MEDIA_INVENTORY_MAX_ITEMS: usize = 100;
const TEXT_MAX_CHARS: usize = 512;

pub const MEDIA_ELEMENT_JS: &str = r#"
      const renderedRect = (element) => {
        const rect = element.getBoundingClientRect();
        if (!(rect.width > 0 && rect.height > 0)) return null;
        const style = getComputedStyle(element);
        return style.display === 'none' || style.visibility === 'hidden'
          || style.visibility === 'collapse' ? null : rect;
      };
      const mediaKind = (element) => element instanceof HTMLImageElement ? 'image'
        : element instanceof HTMLVideoElement ? 'video'
        : element instanceof HTMLAudioElement ? 'audio' : '';
      const reflectedSrc = (element) =>
        (element.getAttribute('src') || '').trim() ? element.src : '';
      const displayedResource = (element) => {
        if (element.srcObject) return {source: 'stream', url: '', raw: ''};
        let raw = element.currentSrc || reflectedSrc(element);
        if (!raw && element instanceof HTMLMediaElement) {
          const first = Array.from(element.children).find(
            (child) => child.localName === 'source' && reflectedSrc(child));
          raw = first ? first.src : '';
        }
        const scheme = ((/^([a-z][a-z0-9+.-]*):/i.exec(raw) || [])[1] || '').toLowerCase();
        if (scheme === 'http' || scheme === 'https') return {source: 'http', url: raw, raw};
        return scheme === 'blob' || scheme === 'data'
          ? {source: scheme, url: '', raw} : {source: 'none', url: '', raw: ''};
      };
      const listedMedia = (element) => {
        const kind = mediaKind(element);
        if (!kind) return null;
        const rect = renderedRect(element);
        const resource = displayedResource(element);
        if (!rect && (kind === 'image' || resource.source === 'none')) return null;
        return {kind, rect, resource};
      };"#;

pub fn media_inventory_script() -> String {
    let bounds = py_json_dumps(&json!({
        "maxItems": MEDIA_INVENTORY_MAX_ITEMS,
        "maxText": TEXT_MAX_CHARS,
    }));
    format!(
        r#"(() => {{
      const bounds = {bounds};{MEDIA_ELEMENT_JS}
      const uniqueMatch = (selector, element) => {{
        try {{
          const hits = document.querySelectorAll(selector);
          return hits.length === 1 && hits[0] === element;
        }} catch (_error) {{
          return false;
        }}
      }};
      const stepOf = (node) => {{
        let index = 1;
        let alone = true;
        for (let sibling = node.previousElementSibling; sibling;
             sibling = sibling.previousElementSibling) {{
          if (sibling.localName === node.localName) {{
            index += 1;
            alone = false;
          }}
        }}
        for (let sibling = node.nextElementSibling; alone && sibling;
             sibling = sibling.nextElementSibling) {{
          if (sibling.localName === node.localName) alone = false;
        }}
        const tag = CSS.escape(node.localName);
        return alone ? tag : tag + ':nth-of-type(' + index + ')';
      }};
      // Bottom-up: stop at the shortest suffix already unique in the document
      // or at the nearest uniquely identified #id ancestor, else at :root.
      const selectorOf = (element) => {{
        if (element.getRootNode() !== document) return '';
        const steps = [];
        for (let node = element; node; node = node.parentElement) {{
          const anchor = node.id ? '#' + CSS.escape(node.id) : '';
          if (anchor && uniqueMatch(anchor, node)) {{
            steps.unshift(anchor);
            break;
          }}
          if (node === document.documentElement) {{
            steps.unshift(':root');
            break;
          }}
          steps.unshift(stepOf(node));
          if (uniqueMatch(steps.join(' > '), element)) break;
        }}
        const selector = steps.join(' > ');
        return uniqueMatch(selector, element) ? selector : '';
      }};
      const found = [];
      const visit = (root) => {{
        const walker = document.createTreeWalker(root, NodeFilter.SHOW_ELEMENT);
        for (let node = walker.nextNode(); node; node = walker.nextNode()) {{
          if (mediaKind(node)) found.push(node);
          if (node.shadowRoot) visit(node.shadowRoot);
        }}
      }};
      visit(document);
      const listed = [];
      found.forEach((element, order) => {{
        const media = listedMedia(element);
        if (media) listed.push({{element, order, ...media}});
      }});
      const area = (entry) => entry.rect ? entry.rect.width * entry.rect.height : 0;
      listed.sort((a, b) => (a.kind === 'image') - (b.kind === 'image')
        || area(b) - area(a) || a.order - b.order);
      // One entry per kind and raw resource string: the first after ordering,
      // with its occurrence count. Stream and source-less media have no
      // resource string and never collapse.
      const distinct = [];
      const firstByResource = new Map();
      for (const entry of listed) {{
        const key = entry.resource.raw && entry.kind + ' ' + entry.resource.raw;
        const first = key && firstByResource.get(key);
        if (first) {{
          first.count += 1;
          continue;
        }}
        entry.count = 1;
        distinct.push(entry);
        if (key) firstByResource.set(key, entry);
      }}
      const items = distinct.slice(0, bounds.maxItems).map(
        ({{element, order, kind, rect, resource, count}}) => {{
        const figure = element.closest('figure');
        const caption = figure && Array.from(figure.children).find(
          (child) => child.localName === 'figcaption');
        const label = [element.getAttribute('alt'), element.getAttribute('title'),
          element.getAttribute('aria-label'), caption && caption.textContent]
          .map((text) => (text || '').trim()).find(Boolean) || '';
        return {{
          order, kind, count, hidden: !rect, selector: selectorOf(element),
          width: rect ? rect.width : 0, height: rect ? rect.height : 0,
          intrinsic_width: kind === 'image' ? element.naturalWidth
            : kind === 'video' ? element.videoWidth : 0,
          intrinsic_height: kind === 'image' ? element.naturalHeight
            : kind === 'video' ? element.videoHeight : 0,
          duration: kind !== 'image' && Number.isFinite(element.duration)
            ? element.duration : null,
          label: label.slice(0, bounds.maxText),
          in_viewport: Boolean(rect) && rect.bottom > 0 && rect.right > 0
            && rect.top < innerHeight && rect.left < innerWidth,
          source: resource.source, url: resource.url,
          poster: kind === 'video' && /^https?:/i.test(element.poster) ? element.poster : ''
        }};
      }});
      return {{url: location.href, title: document.title, total: listed.length,
              distinct: distinct.length, items}};
    }})()"#
    )
}

fn clean_media_text(val: Option<&Value>) -> String {
    let Some(Value::String(s)) = val else {
        return String::new();
    };
    clean_text(char_slice(s, TEXT_MAX_CHARS))
        .split(['\n', '\r'])
        .collect::<Vec<_>>()
        .join(" ")
}

fn size_f64(val: Option<&Value>) -> f64 {
    match val {
        Some(Value::Number(n)) => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.is_finite() && f > 0.0 {
                f
            } else {
                0.0
            }
        }
        _ => 0.0,
    }
}

fn whole_i64(val: Option<&Value>) -> i64 {
    match val {
        Some(Value::Number(n)) => n.as_i64().filter(|&v| v > 0).unwrap_or(0),
        _ => 0,
    }
}

/// Extract all unique resolved URLs needed to evaluate `is_read_allowed` in Python.
pub fn extract_media_urls(result: &Value) -> Vec<String> {
    let mut urls = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |u: String| {
        if !u.is_empty() && seen.insert(u.clone()) {
            urls.push(u);
        }
    };
    let page = val_to_str(result.get("url"));
    if !page.is_empty() {
        if let Ok(j) = py_urljoin(&page, &page) {
            add(j);
        }
    }
    if let Some(items) = result.get("items").and_then(Value::as_array) {
        for raw in items {
            if let Some(m) = raw.as_object() {
                for key in ["url", "poster"] {
                    if let Some(Value::String(s)) = m.get(key) {
                        if !s.is_empty() {
                            if let Ok(j) = py_urljoin(&page, s) {
                                add(j);
                            }
                        }
                    }
                }
            }
        }
    }
    urls
}

fn py_round_i64(v: f64) -> i64 {
    // Python banker's rounding (round half to even)
    v.round_ties_even() as i64
}

pub fn accept_media_inventory(result: &Value, allowed: &dyn Fn(&str) -> bool) -> Value {
    let page = val_to_str(result.get("url"));
    let raw_items = result
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut accepted: Vec<Value> = Vec::new();
    for (index, raw) in raw_items.iter().enumerate() {
        let Some(m) = raw.as_object() else { continue };
        let Some(kind) = m.get("kind").and_then(Value::as_str) else {
            continue;
        };
        if !matches!(kind, "image" | "video" | "audio") {
            continue;
        }
        let raw_source = m.get("source").and_then(Value::as_str).unwrap_or("");
        let (source, url, reason) = if raw_source == "http" {
            let u = match m.get("url").and_then(Value::as_str) {
                Some(s) => observed_url_str_with_policy(s, &page, allowed),
                None => String::new(),
            };
            let r = if u.is_empty() { "withheld_signed" } else { "" };
            ("http".to_owned(), u, r.to_owned())
        } else {
            let s = if matches!(raw_source, "blob" | "data" | "stream" | "none") {
                raw_source
            } else {
                "none"
            };
            (s.to_owned(), String::new(), "not_http".to_owned())
        };
        let mut selector = m
            .get("selector")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        if selector.contains('\n') || clean_text(&selector) != selector {
            selector.clear();
        }
        let order = match m.get("order") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(index as i64),
            _ => index as i64,
        };
        let hidden = kind != "image" && m.get("hidden").and_then(Value::as_bool) == Some(true);
        let width = if hidden {
            0.0
        } else {
            size_f64(m.get("width"))
        };
        let height = if hidden {
            0.0
        } else {
            size_f64(m.get("height"))
        };
        let dur = size_f64(m.get("duration"));
        let duration = if kind != "image" && dur > 0.0 {
            json!(dur)
        } else {
            Value::Null
        };
        let poster = if kind == "video" {
            match m.get("poster").and_then(Value::as_str) {
                Some(s) => observed_url_str_with_policy(s, &page, allowed),
                None => String::new(),
            }
        } else {
            String::new()
        };
        accepted.push(json!({
            "order": order,
            "kind": kind,
            "count": whole_i64(m.get("count")).max(1),
            "hidden": hidden,
            "selector": selector,
            "width": width,
            "height": height,
            "intrinsic_width": py_round_i64(size_f64(m.get("intrinsic_width"))),
            "intrinsic_height": py_round_i64(size_f64(m.get("intrinsic_height"))),
            "duration": duration,
            "label": clean_media_text(m.get("label")),
            "in_viewport": !hidden && m.get("in_viewport").and_then(Value::as_bool) == Some(true),
            "source": source,
            "url": url,
            "reason": reason,
            "poster": poster,
        }));
    }
    accepted.sort_by(|a, b| {
        let a_img = a["kind"].as_str() == Some("image");
        let b_img = b["kind"].as_str() == Some("image");
        let a_area = a["width"].as_f64().unwrap_or(0.0) * a["height"].as_f64().unwrap_or(0.0);
        let b_area = b["width"].as_f64().unwrap_or(0.0) * b["height"].as_f64().unwrap_or(0.0);
        let a_ord = a["order"].as_i64().unwrap_or(0);
        let b_ord = b["order"].as_i64().unwrap_or(0);
        a_img
            .cmp(&b_img)
            .then_with(|| b_area.total_cmp(&a_area))
            .then_with(|| a_ord.cmp(&b_ord))
    });
    let distinct = whole_i64(result.get("distinct")).max(accepted.len() as i64);
    let total = whole_i64(result.get("total")).max(distinct);
    accepted.truncate(MEDIA_INVENTORY_MAX_ITEMS);
    json!({
        "title": clean_media_text(result.get("title")),
        "url": observed_url_str_with_policy(&page, &page, allowed),
        "total": total,
        "distinct": distinct,
        "items": accepted,
    })
}

pub fn render_media_inventory(inventory: &Value, tab_id: &Value) -> String {
    let items = inventory
        .get("items")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let total = inventory.get("total").and_then(Value::as_i64).unwrap_or(0);
    let distinct = inventory
        .get("distinct")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let title = inventory.get("title").and_then(Value::as_str).unwrap_or("");
    let url = inventory.get("url").and_then(Value::as_str).unwrap_or("");
    let tab_str = val_to_str(Some(tab_id));
    let head = if title.is_empty() {
        format!("Page media (tab {tab_str})")
    } else {
        format!("Page media (tab {tab_str}): {title}")
    };
    let mut lines = vec![head];
    if !url.is_empty() {
        lines.push(format!("URL: {url}"));
    }
    if total == 0 {
        lines.push(
            "No rendered <img>/<video>/<audio> elements. CSS background images, canvas drawings and iframe content are not inventoried; use browser_screenshot to see them."
                .to_owned(),
        );
        return lines.join("\n");
    }
    let mut summary = format!("{total} media elements");
    if distinct < total {
        summary.push_str(&format!(" ({distinct} distinct)"));
    }
    summary.push_str(", video/audio first, then images, largest first");
    if (items.len() as i64) < distinct {
        summary.push_str(&format!(
            "; showing {} of {distinct} (truncated at the {MEDIA_INVENTORY_MAX_ITEMS}-record receipt bound)",
            items.len()
        ));
    }
    summary.push(':');
    lines.push(summary);

    for (idx, item) in items.iter().enumerate() {
        let number = idx + 1;
        let hidden = item.get("hidden").and_then(Value::as_bool).unwrap_or(false);
        let size = if hidden {
            "hidden".to_owned()
        } else {
            let w = py_round_i64(item.get("width").and_then(Value::as_f64).unwrap_or(0.0));
            let h = py_round_i64(item.get("height").and_then(Value::as_f64).unwrap_or(0.0));
            format!("{w}x{h}px")
        };
        let kind = item.get("kind").and_then(Value::as_str).unwrap_or("");
        let mut line = format!("[{number}] {kind} {size}");
        let count = item.get("count").and_then(Value::as_i64).unwrap_or(1);
        if count > 1 {
            line.push_str(&format!(" x{count}"));
        }
        let iw = item
            .get("intrinsic_width")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        let ih = item
            .get("intrinsic_height")
            .and_then(Value::as_i64)
            .unwrap_or(0);
        if iw != 0 && ih != 0 {
            line.push_str(&format!(" (intrinsic {iw}x{ih})"));
        }
        if let Some(dur) = item.get("duration").and_then(Value::as_f64) {
            line.push_str(&format!(" {dur:.1}s"));
        }
        if item
            .get("in_viewport")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            line.push_str(" in-viewport");
        }
        let label = item.get("label").and_then(Value::as_str).unwrap_or("");
        if !label.is_empty() {
            line.push(' ');
            line.push_str(&serde_json::to_string(label).unwrap_or_default());
        }
        let source = item.get("source").and_then(Value::as_str).unwrap_or("");
        let item_url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let reason = item.get("reason").and_then(Value::as_str).unwrap_or("");
        let selector = item.get("selector").and_then(Value::as_str).unwrap_or("");
        if source != "http" {
            line.push_str(&format!(" | not stageable: {source} ({reason})"));
        } else if !item_url.is_empty() {
            line.push_str(&format!(" | url: {item_url}"));
        } else {
            let shown_sel = if selector.is_empty() {
                "(none: not addressable)"
            } else {
                selector
            };
            line.push_str(&format!(" | url: {reason} | selector: {shown_sel}"));
        }
        let poster = item.get("poster").and_then(Value::as_str).unwrap_or("");
        if !poster.is_empty() {
            line.push_str(&format!(" | poster: {poster}"));
        }
        lines.push(line);
    }
    lines.push(format!(
        "Stage an item with browser_download_url_to_server(url=<url>) when its url is shown, or browser_download_url_to_server(selector=<selector>, tab_id={tab_str}) when it is withheld, then read the staged path with inspect_image (image) or inspect_video (video or audio). blob/data/stream/none items have no fetchable URL; use browser_screenshot for a visual frame."
    ));
    lines.join("\n")
}
