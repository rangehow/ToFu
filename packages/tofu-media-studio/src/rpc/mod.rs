//! JSON-lines RPC dispatcher for `tofu-media-studio`.

mod motion;
mod slides;

use serde_json::{json, Value};

use crate::common::{crate_version_payload, RpcError, RpcResult};

#[derive(Default)]
pub struct RpcState;

impl RpcState {
    pub fn new() -> Self {
        Self
    }
}

pub fn dispatch_op(_state: &mut RpcState, op: &str, payload: &Value) -> RpcResult<Value> {
    if op == "version" {
        return Ok(crate_version_payload());
    }
    if op == "health" {
        return Ok(json!({
            "ok": true,
            "crate": "tofu-media-studio",
            "version": crate::VERSION,
            "pure_rust": true,
        }));
    }
    if let Some(res) = slides::dispatch(op, payload) {
        return res;
    }
    if let Some(res) = motion::dispatch(op, payload) {
        return res;
    }
    Err(RpcError::value_error(format!(
        "unknown tofu-media-studio op: {op}"
    )))
}

pub(crate) fn str_field<'a>(payload: &'a Value, key: &str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or("")
}

pub(crate) fn str_field_or<'a>(payload: &'a Value, key: &str, default: &'a str) -> &'a str {
    payload.get(key).and_then(Value::as_str).unwrap_or(default)
}

pub(crate) fn i64_field(payload: &Value, key: &str, default: i64) -> i64 {
    payload
        .get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(default)
}

pub(crate) fn usize_field(payload: &Value, key: &str, default: usize) -> usize {
    payload
        .get(key)
        .and_then(|v| {
            v.as_u64()
                .map(|u| u as usize)
                .or_else(|| v.as_i64().filter(|&i| i >= 0).map(|i| i as usize))
        })
        .unwrap_or(default)
}

pub(crate) fn f64_field(payload: &Value, key: &str, default: f64) -> f64 {
    payload.get(key).and_then(Value::as_f64).unwrap_or(default)
}

pub(crate) fn bool_field(payload: &Value, key: &str, default: bool) -> bool {
    payload.get(key).and_then(Value::as_bool).unwrap_or(default)
}

pub(crate) fn arr_slice<'a>(payload: &'a Value, key: &str) -> &'a [Value] {
    payload
        .get(key)
        .and_then(Value::as_array)
        .map(|v| v.as_slice())
        .unwrap_or(&[])
}

pub(crate) fn string_vec(payload: &Value, key: &str) -> Vec<String> {
    arr_slice(payload, key)
        .iter()
        .map(|v| match v {
            Value::String(s) => s.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_and_version_work() {
        let mut st = RpcState::new();
        let h = dispatch_op(&mut st, "health", &json!({})).expect("health");
        assert_eq!(h["ok"], json!(true));
        assert_eq!(h["pure_rust"], json!(true));
        let v = dispatch_op(&mut st, "version", &json!({})).expect("version");
        assert_eq!(v["crate"], json!("tofu-media-studio"));
    }

    #[test]
    fn unknown_op_fails_closed() {
        let mut st = RpcState::new();
        let err = dispatch_op(&mut st, "nonexistent_op", &json!({})).unwrap_err();
        assert_eq!(err.error_type, "ValueError");
    }

    #[test]
    fn slides_and_motion_roundtrip_ops() {
        let mut st = RpcState::new();
        let size = dispatch_op(
            &mut st,
            "slides_contracts_normalise_size",
            &json!({"value": [1280, 720]}),
        )
        .expect("slide size");
        assert_eq!(size, json!([1280, 720]));

        let bad_size = dispatch_op(
            &mut st,
            "slides_contracts_normalise_size",
            &json!({"value": [1920, 1080]}),
        )
        .unwrap_err();
        assert_eq!(bad_size.error_type, "BadRequest");

        let parsed_rt = dispatch_op(
            &mut st,
            "slides_richtext_parse",
            &json!({"text": "Hello <b>Rust</b> world", "theme": {}}),
        )
        .expect("richtext");
        assert_eq!(parsed_rt.as_array().unwrap().len(), 1);

        let rendered = dispatch_op(
            &mut st,
            "slides_render_html_page",
            &json!({
                "deck_width": 1280,
                "deck_height": 720,
                "deck_root": "/tmp",
                "theme": {"colors": {"bg": "#FFFFFF", "text": "#111827"}},
                "page": {
                    "id": "p1",
                    "background": {"type": "solid", "color": "#FFFFFF"},
                    "elements": [
                        {
                            "elementId": "title",
                            "elementType": "text",
                            "bounds": [60, 40, 600, 80],
                            "content": {"text": "Hello Rust Slides", "fontSize": 36}
                        }
                    ]
                }
            }),
        )
        .expect("render html");
        assert!(rendered["html"]
            .as_str()
            .unwrap()
            .contains("Hello Rust Slides"));

        let srt = dispatch_op(
            &mut st,
            "motion_srt_parse",
            &json!({"text": "1\n00:00:00,000 --> 00:00:03,500\nHello world\n\n2\n00:00:03,500 --> 00:00:07,200\nSecond cue\n"}),
        )
        .expect("srt parse");
        assert_eq!(srt["entries"].as_array().unwrap().len(), 2);
        assert_eq!(srt["entries"][0]["text"], json!("Hello world"));

        let sb = dispatch_op(
            &mut st,
            "motion_storyboard_build",
            &json!({"entries": srt["entries"]}),
        )
        .expect("storyboard");
        assert!(!sb.as_array().unwrap().is_empty());

        let catalog =
            dispatch_op(&mut st, "motion_shot_recipe_catalog", &json!({})).expect("shot catalog");
        assert!(catalog.as_array().unwrap().len() >= 10);

        let html = dispatch_op(
            &mut st,
            "motion_template_render_scene_html",
            &json!({
                "scene": {"id": "scene-001", "start": 0.0, "end": 4.0, "text": "Pure Rust motion"},
                "width": 1080,
                "height": 1440,
                "scene_index": 1,
                "total_scenes": 3
            }),
        )
        .expect("render scene html");
        let html_str = html.as_str().unwrap();
        assert!(html_str.contains("data-composition-id=\"main\""));
        assert!(html_str.contains("Pure Rust motion"));

        let gate_errs = dispatch_op(
            &mut st,
            "motion_gates_check_composition_html",
            &json!({"html": html_str}),
        )
        .expect("gate check");
        assert_eq!(gate_errs.as_array().unwrap().len(), 0);

        let ass = dispatch_op(
            &mut st,
            "motion_subtitle_build_ass_from_cues",
            &json!({
                "cues": [{"start": 0.0, "end": 3.0, "text": "Testing subtitle wrapping"}],
                "style": {
                    "width": 1080, "height": 1440, "font_name": "Sans", "font_px": 44,
                    "margin_v": 96, "margin_h": 64, "usable_px": 952, "outline": 3, "shadow": 1,
                    "alignment": 2
                }
            }),
        )
        .expect("ass");
        assert!(ass["ass"].as_str().unwrap().contains("[Events]"));

        let verdict = dispatch_op(
            &mut st,
            "motion_engine_quality_verdict",
            &json!({
                "degraded_narration": false,
                "scene_gate_issues": {},
                "authoring": true,
                "authored": 3,
                "total": 3,
                "scene_records": [{"scene_id": "scene-001", "mode": "authored", "graphics": 2}]
            }),
        )
        .expect("verdict");
        assert_eq!(verdict["degraded"], json!(false));
    }
}
