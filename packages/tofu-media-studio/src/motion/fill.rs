use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub const MIN_VERTICAL_SPAN: f64 = 0.60;
pub const MAX_BOTTOM_DEAD_BAND: f64 = 0.28;

pub const MEASURE_JS: &str = r#"
() => {
  const root = document.querySelector('[data-composition-id]') || document.body;
  const H = parseFloat(root.getAttribute('data-height')) || window.innerHeight;
  const W = parseFloat(root.getAttribute('data-width')) || window.innerWidth;
  let top = Infinity, bottom = -Infinity, n = 0;
  const walk = (el) => {
    for (const c of el.children) {
      const cs = getComputedStyle(c);
      if (cs.display === 'none' || cs.visibility === 'hidden'
          || parseFloat(cs.opacity) === 0) continue;
      const r = c.getBoundingClientRect();
      const isBackdrop = (r.width >= W * 0.98 && r.height >= H * 0.98);
      const paints = (c.childElementCount === 0 && c.textContent.trim())
                     || cs.backgroundImage !== 'none'
                     || (cs.backgroundColor !== 'rgba(0, 0, 0, 0)' && !isBackdrop)
                     || c.tagName === 'IMG'
                     || String(c.tagName).toLowerCase() === 'svg';
      if (paints && !isBackdrop && r.height > 0 && r.width > 0) {
        top = Math.min(top, r.top); bottom = Math.max(bottom, r.bottom); n++;
      }
      walk(c);
    }
  };
  walk(root);
  if (!isFinite(top)) return null;
  return {H: H, W: W, top: top, bottom: bottom, n: n};
}
"#;

fn width_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-width="(\d+)""#).expect("valid regex"))
}

fn height_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r#"data-height="(\d+)""#).expect("valid regex"))
}

pub fn frame_size(html: &str) -> (i64, i64) {
    let w = width_re()
        .captures(html)
        .and_then(|c| c[1].parse::<i64>().ok())
        .unwrap_or(1080);
    let h = height_re()
        .captures(html)
        .and_then(|c| c[1].parse::<i64>().ok())
        .unwrap_or(1440);
    (w, h)
}

pub fn compute_fill_metrics(raw: &Value) -> Option<Value> {
    let obj = raw.as_object()?;
    let frame_h_raw = obj.get("H").and_then(Value::as_f64).unwrap_or(0.0);
    let frame_h = if frame_h_raw != 0.0 { frame_h_raw } else { 1.0 };
    let top = obj.get("top").and_then(Value::as_f64)?;
    let bottom = obj.get("bottom").and_then(Value::as_f64)?;
    let nodes = obj.get("n").and_then(Value::as_i64).unwrap_or(0);
    let vis_top = top.clamp(0.0, frame_h);
    let vis_bottom = bottom.clamp(0.0, frame_h);
    Some(json!({
        "span": (vis_bottom - vis_top).max(0.0) / frame_h,
        "top_dead": vis_top / frame_h,
        "bottom_dead": (frame_h - vis_bottom).max(0.0) / frame_h,
        "nodes": nodes,
    }))
}

pub fn findings_for_fill(m: Option<&Value>) -> Vec<String> {
    let Some(obj) = m.and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut findings = Vec::new();
    if let Some(span) = obj.get("span").and_then(Value::as_f64) {
        if span < MIN_VERTICAL_SPAN {
            findings.push(format!(
                "vertical span is only {:.0}% of the frame (minimum {:.0}%) — the composition occupies a fraction of a tall frame. Distribute the beat across the full height (space-between column, or add a supporting element) rather than centring one block.",
                span * 100.0,
                MIN_VERTICAL_SPAN * 100.0
            ));
        }
    }
    if let Some(bd) = obj.get("bottom_dead").and_then(Value::as_f64) {
        if bd > MAX_BOTTOM_DEAD_BAND {
            findings.push(format!(
                "{:.0}% of the frame height is empty below the last element (maximum {:.0}%) — the frame reads as bottom-weighted dead space. Extend the layout downward or rebalance the vertical rhythm.",
                bd * 100.0,
                MAX_BOTTOM_DEAD_BAND * 100.0
            ));
        }
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_metrics_and_findings_detect_low_span_and_bottom_dead_space() {
        assert_eq!(
            frame_size(r#"<div data-width="1920" data-height="1080"></div>"#),
            (1920, 1080)
        );
        assert_eq!(frame_size("<div></div>"), (1080, 1440));

        let m = compute_fill_metrics(&json!({"H": 1000.0, "top": 100.0, "bottom": 500.0, "n": 3}))
            .expect("metrics");
        assert!((m["span"].as_f64().unwrap() - 0.4).abs() < 1e-9);
        assert!((m["bottom_dead"].as_f64().unwrap() - 0.5).abs() < 1e-9);
        let findings = findings_for_fill(Some(&m));
        assert_eq!(findings.len(), 2);
        assert!(findings[0].contains("vertical span is only 40%"));
        assert!(findings[1].contains("50% of the frame height is empty"));

        let healthy =
            compute_fill_metrics(&json!({"H": 1000.0, "top": 80.0, "bottom": 850.0, "n": 6}))
                .expect("healthy");
        assert!(findings_for_fill(Some(&healthy)).is_empty());
    }
}
