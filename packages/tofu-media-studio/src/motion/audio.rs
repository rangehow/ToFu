use crate::common::{py_round, py_str_or_empty, RpcError};
use crate::slides::pptd::py_repr_str;
use regex::Regex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::sync::OnceLock;

pub const DEFAULT_TAIL_PAD: f64 = 0.35;
pub const MAX_NARRATION_SCENES: usize = 16;
pub const MAX_NARRATION_CHUNKS: usize = 64;
pub const MAX_SCENE_DURATION_S: f64 = 60.0;
pub const MAX_SCENE_AUDIO_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_NARRATION_DISK_BYTES: usize = 192 * 1024 * 1024;
pub const MAX_SCENE_ID_CHARS: usize = 128;
pub const NARRATION_MANIFEST_VERSION: i64 = 2;

fn sentence_end_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"[。！？!?；;…\n]|\.(?:\s|$)").expect("valid regex"))
}

pub fn manifest_request_contract(
    voice: &Value,
    speed: &Value,
    alignment: &str,
    tail_pad: &Value,
) -> Result<Value, RpcError> {
    let norm_speed = match speed {
        Value::Null => None,
        Value::Number(n) => {
            let f = n.as_f64().ok_or_else(|| {
                RpcError::value_error("speed and tail_pad must be finite numbers")
            })?;
            if !f.is_finite() {
                return Err(RpcError::value_error("speed must be finite"));
            }
            Some(f)
        }
        Value::String(s) => {
            let f = s
                .trim()
                .parse::<f64>()
                .map_err(|_| RpcError::value_error("speed and tail_pad must be finite numbers"))?;
            if !f.is_finite() {
                return Err(RpcError::value_error("speed must be finite"));
            }
            Some(f)
        }
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        _ => {
            return Err(RpcError::value_error(
                "speed and tail_pad must be finite numbers",
            ))
        }
    };
    let norm_tail = match tail_pad {
        Value::Number(n) => n
            .as_f64()
            .ok_or_else(|| RpcError::value_error("speed and tail_pad must be finite numbers"))?,
        Value::String(s) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| RpcError::value_error("speed and tail_pad must be finite numbers"))?,
        Value::Bool(b) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => {
            return Err(RpcError::value_error(
                "speed and tail_pad must be finite numbers",
            ))
        }
    };
    if !norm_tail.is_finite() || norm_tail < 0.0 {
        return Err(RpcError::value_error(
            "tail_pad must be a finite non-negative number",
        ));
    }
    Ok(json!({
        "voice": py_str_or_empty(Some(voice)),
        "speed": norm_speed,
        "alignment": alignment,
        "tail_pad": norm_tail,
    }))
}

pub fn scene_text_sha256(text: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(text.trim().as_bytes());
    hex::encode(hasher.finalize())
}

pub fn chunk_text(text: &str, max_chars: usize) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() || max_chars == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut rest = trimmed.to_string();
    while !rest.is_empty() {
        let chars: Vec<char> = rest.chars().collect();
        if chars.len() <= max_chars {
            chunks.push(rest);
            break;
        }
        let window: String = chars[..max_chars].iter().collect();
        let mut cut_byte = 0usize;
        for m in sentence_end_re().find_iter(&window) {
            cut_byte = m.end();
        }
        let cut_chars = if cut_byte > 0 {
            window[..cut_byte].chars().count()
        } else {
            max_chars
        };
        let head: String = chars[..cut_chars].iter().collect();
        let tail: String = chars[cut_chars..].iter().collect();
        let h_trim = head.trim();
        if !h_trim.is_empty() {
            chunks.push(h_trim.to_string());
        }
        rest = tail.trim().to_string();
    }
    chunks
}

pub fn plan_narration_scenes(scenes: &[Value], max_chars: usize) -> Value {
    if scenes.is_empty() {
        return json!({"ok": false, "degraded": false, "detail": "no scenes"});
    }
    if scenes.len() > MAX_NARRATION_SCENES {
        return json!({
            "ok": false,
            "degraded": false,
            "detail": format!("{} narration scenes exceed the {MAX_NARRATION_SCENES}-scene limit", scenes.len()),
        });
    }
    let mut entries = Vec::with_capacity(scenes.len());
    let mut voiced_plans = Vec::new();
    let mut silent_indexes = Vec::new();
    let mut total_chunks = 0usize;
    let mut seen_ids: HashSet<String> = HashSet::new();

    for (scene_index, sc) in scenes.iter().enumerate() {
        let sid_raw = py_str_or_empty(sc.get("id"));
        let scene_id = if sid_raw.is_empty() {
            format!("scene-{:03}", scene_index + 1)
        } else {
            sid_raw
        };
        if scene_id.chars().count() > MAX_SCENE_ID_CHARS
            || scene_id == "."
            || scene_id == ".."
            || scene_id.contains('/')
            || scene_id.contains('\\')
            || scene_id.contains('\0')
        {
            return json!({
                "ok": false,
                "degraded": false,
                "detail": format!("unsafe narration scene id {}", py_repr_str(&scene_id)),
            });
        }
        if !seen_ids.insert(scene_id.clone()) {
            return json!({
                "ok": false,
                "degraded": false,
                "detail": format!("duplicate narration scene id {}", py_repr_str(&scene_id)),
            });
        }
        let text = py_str_or_empty(sc.get("text")).trim().to_string();
        let parse_f = |v: Option<&Value>| -> Result<f64, ()> {
            match v {
                None | Some(Value::Null) => Ok(0.0),
                Some(Value::Number(n)) => n.as_f64().ok_or(()),
                Some(Value::String(s)) if s.is_empty() => Ok(0.0),
                Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| ()),
                Some(Value::Bool(b)) => Ok(if *b { 1.0 } else { 0.0 }),
                _ => Err(()),
            }
        };
        let (Ok(end_v), Ok(start_v)) = (parse_f(sc.get("end")), parse_f(sc.get("start"))) else {
            return json!({
                "ok": false,
                "degraded": false,
                "detail": format!("scene {scene_id} start/end must be finite numbers"),
            });
        };
        let srt_dur = end_v - start_v;
        if !srt_dur.is_finite() || srt_dur < 0.0 || srt_dur > MAX_SCENE_DURATION_S {
            return json!({
                "ok": false,
                "degraded": false,
                "detail": format!("scene {scene_id} duration {srt_dur:.3}s is outside 0..{MAX_SCENE_DURATION_S:.0}s"),
            });
        }
        let entry = json!({
            "scene_id": scene_id,
            "wav": "",
            "text_chars": text.chars().count(),
            "text_sha256": scene_text_sha256(&text),
            "audio_duration": 0.0,
            "srt_duration": py_round(srt_dur, 3),
            "target_duration": py_round(srt_dur, 3),
            "overflow": 0.0,
        });
        entries.push(entry);
        if text.is_empty() {
            silent_indexes.push(scene_index);
        } else {
            let chunks = chunk_text(&text, max_chars);
            total_chunks += chunks.len();
            voiced_plans.push(json!({
                "scene_index": scene_index,
                "scene_id": scene_id,
                "srt_dur": srt_dur,
                "chunks": chunks,
            }));
        }
    }

    if total_chunks > MAX_NARRATION_CHUNKS {
        return json!({
            "ok": false,
            "degraded": false,
            "detail": format!("narration requires {total_chunks} TTS chunks; limit is {MAX_NARRATION_CHUNKS}"),
        });
    }

    json!({
        "ok": true,
        "entries": entries,
        "silent_indexes": silent_indexes,
        "voiced_plans": voiced_plans,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_request_contract_validates_finite_speed_and_non_negative_tail_pad() {
        let ok = manifest_request_contract(&json!("alloy"), &json!("1.15"), "scene", &json!(0.35))
            .expect("valid contract");
        assert_eq!(ok["voice"], json!("alloy"));
        assert_eq!(ok["speed"], json!(1.15));
        assert_eq!(ok["tail_pad"], json!(0.35));

        let neg_tail =
            manifest_request_contract(&json!(""), &Value::Null, "scene", &json!(-0.1)).unwrap_err();
        assert_eq!(neg_tail.error_type, "ValueError");
        assert_eq!(
            neg_tail.message,
            "tail_pad must be a finite non-negative number"
        );

        let bad_speed = manifest_request_contract(&json!(""), &json!("fast"), "scene", &json!(0.2))
            .unwrap_err();
        assert_eq!(bad_speed.error_type, "ValueError");
        assert_eq!(
            bad_speed.message,
            "speed and tail_pad must be finite numbers"
        );
    }

    #[test]
    fn chunk_text_and_plan_narration_scenes_split_sentences_and_refuse_unsafe_or_duplicate_ids() {
        let chunks = chunk_text("第一句结束。第二句也很重要！第三句收尾。", 10);
        assert_eq!(
            chunks,
            vec!["第一句结束。", "第二句也很重要！", "第三句收尾。"]
        );
        assert!(chunk_text("   ", 10).is_empty());

        let plan = plan_narration_scenes(
            &[
                json!({"id": "scene-1", "start": 0.0, "end": 4.0, "text": "Hello world."}),
                json!({"id": "scene-2", "start": 4.0, "end": 7.0, "text": "   "}),
            ],
            40,
        );
        assert_eq!(plan["ok"], json!(true));
        assert_eq!(plan["silent_indexes"], json!([1]));
        assert_eq!(plan["voiced_plans"].as_array().unwrap().len(), 1);
        assert_eq!(plan["entries"][0]["srt_duration"], json!(4.0));

        // Path traversal scene ID is refused.
        let unsafe_id = plan_narration_scenes(
            &[json!({"id": "../escape", "start": 0.0, "end": 2.0, "text": "hi"})],
            40,
        );
        assert_eq!(unsafe_id["ok"], json!(false));
        assert!(
            unsafe_id["detail"]
                .as_str()
                .unwrap()
                .contains("unsafe narration scene id"),
            "{unsafe_id}"
        );

        // Duplicate scene ID is refused.
        let dup = plan_narration_scenes(
            &[
                json!({"id": "s1", "start": 0.0, "end": 2.0, "text": "a"}),
                json!({"id": "s1", "start": 2.0, "end": 4.0, "text": "b"}),
            ],
            40,
        );
        assert_eq!(dup["ok"], json!(false));
        assert!(dup["detail"]
            .as_str()
            .unwrap()
            .contains("duplicate narration scene id"));

        // Over-limit scene duration (>60s) is refused.
        let too_long = plan_narration_scenes(
            &[json!({"id": "s1", "start": 0.0, "end": 65.0, "text": "long"})],
            40,
        );
        assert_eq!(too_long["ok"], json!(false));
        assert!(too_long["detail"]
            .as_str()
            .unwrap()
            .contains("outside 0..60s"));
    }
}
