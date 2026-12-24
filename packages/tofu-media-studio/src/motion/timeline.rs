use crate::common::{py_round, py_str_or_empty};
use serde_json::{json, Value};
use std::collections::HashMap;

pub const TIMELINE_CONTRACT_VERSION: &str = "motion-timeline-v1";

pub fn transition_spec(kind: &str) -> Option<(f64, &'static str)> {
    match kind {
        "cold-open" => Some((0.0, "")),
        "cut" => Some((0.0, "")),
        "match-cut" => Some((0.0, "")),
        "push" => Some((0.32, "slideleft")),
        "wipe" => Some((0.28, "wipeleft")),
        "dissolve" => Some((0.40, "fade")),
        _ => None,
    }
}

fn seconds(v: Option<&Value>, fallback: f64) -> f64 {
    let parsed = match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(true)) => Some(1.0),
        Some(Value::Bool(false)) => Some(0.0),
        _ => None,
    };
    match parsed {
        Some(x) if x >= 0.0 && x.is_finite() => x,
        _ => fallback,
    }
}

fn content_duration(scene: &Value, durations: &HashMap<String, f64>) -> f64 {
    let sid = py_str_or_empty(scene.get("id"));
    if let Some(&d) = durations.get(&sid) {
        return (if d >= 0.0 && d.is_finite() { d } else { 0.001 }).max(0.001);
    }
    if let Some(explicit) = scene.get("content_duration_s").filter(|v| !v.is_null()) {
        return seconds(Some(explicit), 0.001).max(0.001);
    }
    let span = seconds(scene.get("end"), 0.0) - seconds(scene.get("start"), 0.0);
    span.max(0.001)
}

pub fn transition_plan(scenes: &[Value]) -> Vec<Value> {
    if scenes.len() <= 1 {
        return Vec::new();
    }
    scenes[1..]
        .iter()
        .map(|scene| {
            let kind = py_str_or_empty(scene.get("transition_in"));
            let dur = seconds(scene.get("transition_in_duration_s"), 0.0);
            json!({
                "scene_id": py_str_or_empty(scene.get("id")),
                "kind": if kind.is_empty() { "cut" } else { &kind },
                "duration_s": py_round(dur, 4),
                "ffmpeg": py_str_or_empty(scene.get("transition_ffmpeg")),
            })
        })
        .collect()
}

pub fn normalise_timeline_contract(
    scenes_in: &[Value],
    durations: Option<&HashMap<String, f64>>,
    fps_in: f64,
) -> (Vec<Value>, Value) {
    if scenes_in.is_empty() {
        return (
            Vec::new(),
            json!({
                "version": TIMELINE_CONTRACT_VERSION,
                "duration_s": 0.0,
                "fps": fps_in,
                "transitions": [],
            }),
        );
    }
    let empty_durs = HashMap::new();
    let dur_map = durations.unwrap_or(&empty_durs);
    let fps = (if fps_in >= 0.0 && fps_in.is_finite() {
        fps_in
    } else {
        30.0
    })
    .max(1.0);
    let mut scenes = scenes_in.to_vec();
    let mut cursor = 0.0f64;

    for (index, scene) in scenes.iter_mut().enumerate() {
        let content = content_duration(scene, dur_map);
        let raw_kind = py_str_or_empty(scene.get("transition_in"))
            .trim()
            .to_ascii_lowercase();
        let kind = if index == 0 {
            "cold-open".to_string()
        } else if transition_spec(&raw_kind).is_some() {
            raw_kind
        } else {
            "cut".to_string()
        };
        let (default_overlap, ffmpeg) = transition_spec(&kind).unwrap_or((0.0, ""));
        let requested = seconds(scene.get("transition_duration_s"), default_overlap);
        let max_overlap = 0.8f64.min(content * 0.25);
        let mut overlap = if !ffmpeg.is_empty() {
            requested.min(max_overlap)
        } else {
            0.0
        };
        if overlap > 0.0 && overlap < 1.0 / fps {
            overlap = 1.0 / fps;
        }
        overlap = py_round(overlap, 4);
        let start = py_round(cursor, 4);
        let end = py_round(start + content, 4);
        if let Some(obj) = scene.as_object_mut() {
            obj.insert(
                "timeline_contract_version".to_string(),
                Value::String(TIMELINE_CONTRACT_VERSION.to_string()),
            );
            obj.insert(
                "content_duration_s".to_string(),
                json!(py_round(content, 4)),
            );
            obj.insert("timeline_start_s".to_string(), json!(start));
            obj.insert("timeline_end_s".to_string(), json!(end));
            obj.insert("transition_in".to_string(), Value::String(kind));
            obj.insert("transition_in_duration_s".to_string(), json!(overlap));
            obj.insert(
                "transition_ffmpeg".to_string(),
                Value::String(if overlap != 0.0 {
                    ffmpeg.to_string()
                } else {
                    String::new()
                }),
            );
            obj.insert(
                "transition_window_s".to_string(),
                if overlap != 0.0 {
                    json!([start, py_round(start + overlap, 4)])
                } else {
                    json!([])
                },
            );
        }
        cursor = end;
    }

    let incoming_overlaps: Vec<f64> = scenes
        .iter()
        .map(|s| {
            s.get("transition_in_duration_s")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
        })
        .collect();
    for (index, scene) in scenes.iter_mut().enumerate() {
        let outgoing = if index + 1 < incoming_overlaps.len() {
            incoming_overlaps[index + 1]
        } else {
            0.0
        };
        let content = scene
            .get("content_duration_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let render_duration = content + outgoing;
        if let Some(obj) = scene.as_object_mut() {
            obj.insert(
                "outgoing_handle_s".to_string(),
                json!(py_round(outgoing, 4)),
            );
            obj.insert(
                "render_duration_s".to_string(),
                json!(py_round(render_duration, 4)),
            );
        }
    }

    let summary = json!({
        "version": TIMELINE_CONTRACT_VERSION,
        "duration_s": py_round(cursor, 4),
        "fps": fps,
        "transitions": transition_plan(&scenes),
    });
    (scenes, summary)
}

pub fn timeline_contract_errors(scenes: &Value) -> Vec<String> {
    let Some(arr) = scenes.as_array().filter(|a| !a.is_empty()) else {
        return vec!["timeline must be a non-empty scene list".to_string()];
    };
    let mut errors = Vec::new();
    let mut cursor = 0.0f64;
    for (index, scene) in arr.iter().enumerate() {
        let raw_id = py_str_or_empty(scene.get("id"));
        let label = if raw_id.is_empty() {
            format!("#{}", index + 1)
        } else {
            raw_id
        };
        if scene
            .get("timeline_contract_version")
            .and_then(Value::as_str)
            != Some(TIMELINE_CONTRACT_VERSION)
        {
            errors.push(format!("scene {label}: missing timeline contract version"));
            continue;
        }
        let content = seconds(scene.get("content_duration_s"), -1.0);
        let handle = seconds(scene.get("outgoing_handle_s"), -1.0);
        let render = seconds(scene.get("render_duration_s"), -1.0);
        let start = seconds(scene.get("timeline_start_s"), -1.0);
        let end = seconds(scene.get("timeline_end_s"), -1.0);
        if content <= 0.0 {
            errors.push(format!("scene {label}: content duration must be positive"));
        }
        if (start - cursor).abs() > 0.01 || (end - (start + content)).abs() > 0.01 {
            errors.push(format!("scene {label}: program timeline is not contiguous"));
        }
        if (render - (content + handle)).abs() > 0.01 {
            errors.push(format!(
                "scene {label}: render duration does not include handle"
            ));
        }
        if index + 1 < arr.len() {
            let expected = seconds(arr[index + 1].get("transition_in_duration_s"), 0.0);
            if (handle - expected).abs() > 0.01 {
                errors.push(format!("scene {label}: outgoing handle/transition drift"));
            }
        } else if handle > 0.001 {
            errors.push(format!(
                "scene {label}: final scene cannot have an outgoing handle"
            ));
        }
        cursor = end;
    }
    errors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_timeline_contract_computes_handles_clamps_overlaps_and_detects_drift() {
        assert_eq!(transition_spec("dissolve"), Some((0.40, "fade")));
        assert_eq!(transition_spec("unknown"), None);

        let scenes = vec![
            json!({"id": "s1", "start": 0.0, "end": 4.0, "transition_in": "wipe"}),
            json!({"id": "s2", "start": 4.0, "end": 5.0, "transition_in": "dissolve", "transition_duration_s": 0.6}),
            json!({"id": "s3", "start": 5.0, "end": 8.0, "transition_in": "cut"}),
        ];
        let (norm, summary) = normalise_timeline_contract(&scenes, None, 30.0);
        assert_eq!(summary["duration_s"], json!(8.0));
        // Opening scene is forced to cold-open with zero overlap.
        assert_eq!(norm[0]["transition_in"], json!("cold-open"));
        assert_eq!(norm[0]["transition_in_duration_s"], json!(0.0));
        // s2 has 1.0s content -> overlap clamped to 25% = 0.25s, added as outgoing handle on s1.
        assert_eq!(norm[1]["transition_in_duration_s"], json!(0.25));
        assert_eq!(norm[1]["transition_ffmpeg"], json!("fade"));
        assert_eq!(norm[0]["outgoing_handle_s"], json!(0.25));
        assert_eq!(norm[0]["render_duration_s"], json!(4.25));
        assert_eq!(norm[2]["outgoing_handle_s"], json!(0.0));
        assert!(timeline_contract_errors(&Value::Array(norm.clone())).is_empty());

        // Tampering outgoing_handle_s or non-contiguous start triggers contract errors.
        let mut tampered = norm;
        tampered[0]["outgoing_handle_s"] = json!(0.9);
        tampered[2]["timeline_start_s"] = json!(6.0);
        let errs = timeline_contract_errors(&Value::Array(tampered)).join("\n");
        assert!(
            errs.contains("render duration does not include handle"),
            "{errs}"
        );
        assert!(errs.contains("outgoing handle/transition drift"), "{errs}");
        assert!(
            errs.contains("program timeline is not contiguous"),
            "{errs}"
        );
    }
}
