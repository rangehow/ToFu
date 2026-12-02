use crate::common::{py_round, py_str_or_empty};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

fn sentence_final_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[。！？!?…]+$|(?:\.|\?|!)\s*$").expect("valid regex"))
}

pub fn build_storyboard(
    entries: &[Value],
    mut min_scene: f64,
    mut target_scene: f64,
    mut max_scene: f64,
) -> Vec<Value> {
    if entries.is_empty() {
        return Vec::new();
    }
    if min_scene <= 0.0 || target_scene < min_scene || max_scene < target_scene {
        min_scene = min_scene.max(0.5);
        target_scene = target_scene.max(min_scene);
        max_scene = max_scene.max(target_scene);
    }

    let mut scenes: Vec<Value> = Vec::new();
    let mut cur_start = entries[0]
        .get("start")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let mut cur_end = cur_start;
    let mut cur_texts: Vec<String> = Vec::new();

    let close =
        |scenes: &mut Vec<Value>, cur_start: f64, at_end: f64, cur_texts: &mut Vec<String>| {
            let text = cur_texts
                .iter()
                .filter(|t| !t.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" ")
                .trim()
                .to_string();
            let id = format!("scene-{:03}", scenes.len() + 1);
            scenes.push(json!({
                "id": id,
                "start": py_round(cur_start, 3),
                "end": py_round(at_end, 3),
                "text": text,
                "visual": "",
            }));
            cur_texts.clear();
        };

    for e in entries {
        let txt = py_str_or_empty(e.get("text"));
        cur_texts.push(txt.clone());
        cur_end = e.get("end").and_then(Value::as_f64).unwrap_or(cur_end);
        let dur = cur_end - cur_start;
        if dur >= max_scene || (dur >= target_scene && sentence_final_re().is_match(&txt)) {
            close(&mut scenes, cur_start, cur_end, &mut cur_texts);
            cur_start = cur_end;
        }
    }
    if !cur_texts.is_empty() {
        close(&mut scenes, cur_start, cur_end, &mut cur_texts);
    }

    if scenes.len() > 1 {
        let last_end = scenes.last().and_then(|s| s["end"].as_f64()).unwrap_or(0.0);
        let last_start = scenes
            .last()
            .and_then(|s| s["start"].as_f64())
            .unwrap_or(0.0);
        let prev_start = scenes[scenes.len() - 2]["start"].as_f64().unwrap_or(0.0);
        if last_end - last_start < min_scene && last_end - prev_start <= max_scene {
            let runt = scenes.pop().expect("non-empty");
            if let Some(prev) = scenes.last_mut() {
                prev["end"] = runt["end"].clone();
                let merged = format!(
                    "{} {}",
                    py_str_or_empty(prev.get("text")),
                    py_str_or_empty(runt.get("text"))
                );
                prev["text"] = Value::String(merged.trim().to_string());
            }
        }
    }

    scenes
}
