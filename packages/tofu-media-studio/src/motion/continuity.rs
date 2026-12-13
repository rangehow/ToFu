use crate::common::py_str_or_empty;
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

pub const CONTINUITY_VERSION: &str = "motion-continuity-v1";
pub const MAX_BEATS: usize = 24;

pub const PROBE_JS: &str = r#"({id, state}) => {
  const root = document.querySelector('body > [data-composition-id]');
  const nodes = Array.from(document.querySelectorAll('[id]')).filter(n => n.id === id);
  if (nodes.length !== 1) return {error: 'carrier must resolve to exactly one DOM node'};
  const node = nodes[0];
  if (!root || node === root || !root.contains(node))
    return {error: 'carrier must be a descendant of the composition root'};
  if (node.tagName.toLowerCase() === 'canvas')
    return {error: 'canvas internals are unsupported; use a persistent DOM/SVG carrier'};
  if (!state.identities.has(node)) state.identities.set(node, state.next++);
  const rect = node.getBoundingClientRect();
  let left = Math.max(0, rect.left), top = Math.max(0, rect.top);
  let right = Math.min(innerWidth, rect.right), bottom = Math.min(innerHeight, rect.bottom);
  let opacity = 1;
  const style = getComputedStyle(node);
  let visible = style.visibility === 'visible';
  for (let p = node; p; p = p.parentElement) {
    const s = getComputedStyle(p);
    opacity *= Number(s.opacity);
    if (s.display === 'none' || s.contentVisibility === 'hidden') visible = false;
    if (p !== node) {
      const r = p.getBoundingClientRect();
      if (s.overflowX !== 'visible') { left = Math.max(left, r.left); right = Math.min(right, r.right); }
      if (s.overflowY !== 'visible') { top = Math.max(top, r.top); bottom = Math.min(bottom, r.bottom); }
    }
  }
  const area = Math.max(0, right - left) * Math.max(0, bottom - top);
  return {identity: state.identities.get(node), visible, opacity,
          x: rect.x + rect.width / 2, y: rect.y + rect.height / 2,
          width: rect.width, height: rect.height,
          area_ratio: area / (innerWidth * innerHeight),
          frame_width: innerWidth, frame_height: innerHeight};
}"#;

fn id_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[A-Za-z][A-Za-z0-9_-]{0,63}\z").expect("valid regex"))
}

fn finite_num(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64().filter(|x| x.is_finite()),
        _ => None,
    }
}

pub fn validate_continuity_plan(plan: &Value) -> Vec<String> {
    let Some(obj) = plan.as_object() else {
        return vec!["continuity plan must be an object".to_string()];
    };
    let mut errors = Vec::new();
    if obj.get("version").and_then(Value::as_str) != Some(CONTINUITY_VERSION) {
        errors.push(format!("version must be {CONTINUITY_VERSION}"));
    }
    let duration = finite_num(obj.get("duration_s"));
    if duration.is_none_or(|d| !(0.0 < d && d <= 180.0)) {
        errors.push("duration_s must be finite and within (0, 180]".to_string());
    }
    let Some(beats) = obj
        .get("beats")
        .and_then(Value::as_array)
        .filter(|b| (2..=MAX_BEATS).contains(&b.len()))
    else {
        errors.push(format!("beats must contain 2..{MAX_BEATS} editorial beats"));
        return errors;
    };

    let mut cursor = 0.0f64;
    let mut seen: HashSet<String> = HashSet::new();
    for (index, beat) in beats.iter().enumerate() {
        let label = format!("beat {}", index + 1);
        let Some(bobj) = beat.as_object() else {
            errors.push(format!("{label}: must be an object"));
            continue;
        };
        match bobj.get("id").and_then(Value::as_str) {
            Some(bid) if id_re().is_match(bid) => {
                if !seen.insert(bid.to_string()) {
                    errors.push(format!("{label}: duplicate beat id {bid}"));
                }
            }
            _ => errors.push(format!("{label}: id must be a short DOM-safe identifier")),
        }
        let purpose_ok = bobj
            .get("purpose")
            .and_then(Value::as_str)
            .is_some_and(|p| (1..=400).contains(&p.trim().chars().count()));
        if !purpose_ok {
            errors.push(format!("{label}: purpose must contain 1..400 characters"));
        }
        let start = finite_num(bobj.get("start_s"));
        let end = finite_num(bobj.get("end_s"));
        match (start, end) {
            (Some(s), Some(e)) if e - s >= 0.25 => {
                if (s - cursor).abs() > 0.001 {
                    errors.push(format!("{label}: beats must be contiguous from t=0"));
                }
                cursor = e;
            }
            _ => errors.push(format!(
                "{label}: finite start/end and at least 0.25s required"
            )),
        }
        let handoff = bobj.get("handoff").filter(|v| !v.is_null());
        if index == 0 {
            if handoff.is_some() {
                errors.push(format!("{label}: opening beat cannot have a handoff"));
            }
            continue;
        }
        let Some(hobj) = handoff.and_then(Value::as_object) else {
            errors.push(format!("{label}: explicit incoming handoff required"));
            continue;
        };
        let kind = hobj.get("kind").and_then(Value::as_str).unwrap_or("");
        if !matches!(kind, "transform" | "hold" | "cut") {
            errors.push(format!(
                "{label}: handoff kind must be transform, hold or cut"
            ));
        }
        let reason_ok = hobj
            .get("reason")
            .and_then(Value::as_str)
            .is_some_and(|r| (1..=400).contains(&r.trim().chars().count()));
        if !reason_ok {
            errors.push(format!(
                "{label}: handoff reason must contain 1..400 characters"
            ));
        }
        let carrier = hobj.get("carrier_id").filter(|v| !v.is_null());
        if kind == "cut" {
            if carrier.is_some() {
                errors.push(format!("{label}: a cut must not claim a carrier"));
            }
        } else if !carrier
            .and_then(Value::as_str)
            .is_some_and(|c| id_re().is_match(c))
        {
            errors.push(format!(
                "{label}: handoff requires a DOM carrier_id (not a selector)"
            ));
        }
    }
    if let Some(d) = duration {
        if (cursor - d).abs() > 0.001 {
            errors.push("beats must cover the exact declared duration_s".to_string());
        }
    }
    errors
}

fn delta(a: &Value, b: &Value) -> (f64, f64) {
    let fw = a["frame_width"].as_f64().unwrap_or(1.0);
    let fh = a["frame_height"].as_f64().unwrap_or(1.0);
    let diag = fw.hypot(fh);
    let dist = (a["x"].as_f64().unwrap_or(0.0) - b["x"].as_f64().unwrap_or(0.0))
        .hypot(a["y"].as_f64().unwrap_or(0.0) - b["y"].as_f64().unwrap_or(0.0))
        / diag;
    let sw = (b["width"].as_f64().unwrap_or(0.0).max(0.001)
        / a["width"].as_f64().unwrap_or(0.0).max(0.001))
    .ln()
    .abs();
    let sh = (b["height"].as_f64().unwrap_or(0.0).max(0.001)
        / a["height"].as_f64().unwrap_or(0.0).max(0.001))
    .ln()
    .abs();
    (dist, sw.max(sh))
}

pub fn boundary_errors(samples: &[Value], kind: &str) -> Vec<String> {
    if samples.len() != 7 {
        return vec!["incomplete boundary samples".to_string()];
    }
    let mut errors: Vec<String> = Vec::new();
    let mut seen_err: HashSet<String> = HashSet::new();
    let mut push_uniq = |msg: String| {
        if seen_err.insert(msg.clone()) {
            errors.push(msg);
        }
    };
    for sample in samples {
        if let Some(err) = sample
            .get("error")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
        {
            push_uniq(err.to_string());
            continue;
        }
        let fields = [
            "opacity",
            "x",
            "y",
            "width",
            "height",
            "area_ratio",
            "frame_width",
            "frame_height",
        ];
        if !fields.iter().all(|k| finite_num(sample.get(*k)).is_some()) {
            push_uniq("carrier measurement is incomplete or non-finite".to_string());
        } else {
            let visible = sample
                .get("visible")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let opacity = sample["opacity"].as_f64().unwrap_or(0.0);
            let area_ratio = sample["area_ratio"].as_f64().unwrap_or(0.0);
            let width = sample["width"].as_f64().unwrap_or(0.0);
            let height = sample["height"].as_f64().unwrap_or(0.0);
            let fw = sample["frame_width"].as_f64().unwrap_or(0.0);
            let fh = sample["frame_height"].as_f64().unwrap_or(0.0);
            if !visible
                || opacity < 0.1
                || area_ratio < 0.001
                || width <= 0.0
                || height <= 0.0
                || fw <= 0.0
                || fh <= 0.0
            {
                push_uniq(
                    "carrier disappears, is clipped/offscreen, or is too small to read".to_string(),
                );
            } else if area_ratio > 0.85 {
                push_uniq(
                    "carrier covers almost the whole frame; declare a focal object, not the background"
                        .to_string(),
                );
            }
        }
    }
    if !errors.is_empty() {
        return errors;
    }
    let identities: HashSet<String> = samples
        .iter()
        .map(|s| {
            s.get("identity")
                .map(ToString::to_string)
                .unwrap_or_default()
        })
        .collect();
    if identities.len() != 1 {
        errors.push(
            "carrier DOM identity was replaced across the handoff or reverse seek".to_string(),
        );
    }
    for (a, b) in [(&samples[1], &samples[2]), (&samples[2], &samples[3])] {
        let (dist, scale) = delta(a, b);
        if dist > 0.12 || scale > 0.35 {
            errors
                .push("carrier jumps at the boundary; preserve its screen-space state".to_string());
            break;
        }
    }
    if kind == "transform" {
        let (dist, scale) = delta(&samples[0], &samples[4]);
        if dist < 0.01 && scale < 0.05 {
            errors.push(
                "transform handoff has no measurable position/size change; use hold if intentional"
                    .to_string(),
            );
        }
    }
    for (orig, replay) in [(0, 5), (4, 6)] {
        if samples[orig].get("pixel_digest") != samples[replay].get("pixel_digest") {
            errors.push(
                "reverse seek changed pixels at the same time; make animation time-addressable"
                    .to_string(),
            );
            break;
        }
    }
    errors
}

pub fn sample_times(prev_start: f64, at: f64, beat_end: f64) -> Vec<f64> {
    let window = 0.2f64
        .min((at - prev_start) / 4.0)
        .min((beat_end - at) / 4.0);
    let near = (1.0 / 60.0f64).min(window / 4.0);
    vec![
        at - window,
        at - near,
        at,
        at + near,
        at + window,
        at - window,
        at + window,
    ]
}

pub fn assemble_report(boundaries: &[Value]) -> Value {
    let checked: Vec<&Value> = boundaries
        .iter()
        .filter(|b| b.get("kind").and_then(Value::as_str) != Some("cut"))
        .collect();
    let mut errors: Vec<String> = Vec::new();
    for b in &checked {
        let bid = py_str_or_empty(b.get("beat_id"));
        if let Some(errs) = b.get("errors").and_then(Value::as_array) {
            for e in errs {
                errors.push(format!("{bid}: {}", py_str_or_empty(Some(e))));
            }
        }
    }
    if checked.is_empty() {
        errors.push(
            "no carried boundaries were declared; cuts alone do not demonstrate continuity"
                .to_string(),
        );
    }
    let ok = errors.is_empty();
    json!({
        "ok": ok,
        "status": if ok { "sampled_pass" } else { "failed" },
        "version": CONTINUITY_VERSION,
        "boundaries": boundaries,
        "checked_boundaries": checked.len(),
        "declared_cuts": boundaries.len() - checked.len(),
        "errors": errors,
        "limitations": "Sampled DOM/SVG identity, geometry and seek repeatability only. Not an artistic score, occlusion/mask proof, or a check of undeclared cuts. Inspect the contact sheets and watch the rendered film.",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_continuity_plan_checks_contiguity_handoffs_and_cut_carrier_exclusivity() {
        let good = json!({
            "version": CONTINUITY_VERSION,
            "duration_s": 6.0,
            "beats": [
                {"id": "b1", "purpose": "Open", "start_s": 0.0, "end_s": 3.0},
                {"id": "b2", "purpose": "Morph", "start_s": 3.0, "end_s": 6.0, "handoff": {"kind": "transform", "carrier_id": "hero-card", "reason": "Keep focal object"}}
            ]
        });
        assert!(validate_continuity_plan(&good).is_empty());

        let bad = json!({
            "version": "old",
            "duration_s": 6.0,
            "beats": [
                {"id": "b1", "purpose": "Open", "start_s": 0.0, "end_s": 2.0, "handoff": {"kind": "cut", "reason": "bad"}},
                {"id": "b1", "purpose": "", "start_s": 2.5, "end_s": 5.0, "handoff": {"kind": "cut", "carrier_id": "hero", "reason": "illegal carrier"}}
            ]
        });
        let errs = validate_continuity_plan(&bad).join("\n");
        assert!(
            errs.contains("version must be motion-continuity-v1"),
            "{errs}"
        );
        assert!(
            errs.contains("opening beat cannot have a handoff"),
            "{errs}"
        );
        assert!(errs.contains("duplicate beat id b1"), "{errs}");
        assert!(errs.contains("beats must be contiguous from t=0"), "{errs}");
        assert!(errs.contains("a cut must not claim a carrier"), "{errs}");
        assert!(
            errs.contains("beats must cover the exact declared duration_s"),
            "{errs}"
        );
    }

    #[test]
    fn boundary_errors_and_assemble_report_detect_jumps_identity_loss_and_seek_drift() {
        let sample = |id: i64, x: f64, digest: &str| {
            json!({
                "identity": id,
                "visible": true,
                "opacity": 1.0,
                "x": x,
                "y": 500.0,
                "width": 200.0,
                "height": 200.0,
                "area_ratio": 0.08,
                "frame_width": 1000.0,
                "frame_height": 1000.0,
                "pixel_digest": digest
            })
        };

        // Smooth transform across boundary passes cleanly.
        let smooth = vec![
            sample(1, 300.0, "a"),
            sample(1, 380.0, "b"),
            sample(1, 400.0, "c"),
            sample(1, 420.0, "d"),
            sample(1, 500.0, "e"),
            sample(1, 300.0, "a"),
            sample(1, 500.0, "e"),
        ];
        assert!(boundary_errors(&smooth, "transform").is_empty());

        // Identity replacement + boundary jump + reverse-seek mismatch all flagged.
        let broken = vec![
            sample(1, 300.0, "a"),
            sample(1, 300.0, "b"),
            sample(2, 700.0, "c"),
            sample(2, 700.0, "d"),
            sample(2, 700.0, "e"),
            sample(1, 300.0, "DIFFERENT"),
            sample(2, 700.0, "e"),
        ];
        let errs = boundary_errors(&broken, "transform").join("\n");
        assert!(errs.contains("carrier DOM identity was replaced"), "{errs}");
        assert!(errs.contains("carrier jumps at the boundary"), "{errs}");
        assert!(errs.contains("reverse seek changed pixels"), "{errs}");

        // Cuts-only report fails continuity check.
        let cuts_only = assemble_report(&[json!({"beat_id": "b2", "kind": "cut", "errors": []})]);
        assert_eq!(cuts_only["ok"], json!(false));
        assert_eq!(cuts_only["status"], json!("failed"));
    }
}
