//! Audio-track ffmpeg extraction planning and transcription status envelope
//! construction.

use std::path::Path;

use serde_json::{json, Value};

use crate::error::CoreUtilsResult;

pub fn op_extract_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let ffmpeg = payload.get("ffmpeg").and_then(Value::as_str).unwrap_or("");
    let video_path = payload
        .get("video_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let scratch_dir = payload
        .get("scratch_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let dir = Path::new(scratch_dir);
    let specs = [("mp3", "libmp3lame"), ("ogg", "libopus")];

    let attempts: Vec<Value> = specs
        .iter()
        .map(|(ext, codec)| {
            let out = dir
                .join(format!("audio.{ext}"))
                .to_string_lossy()
                .into_owned();
            let cmd = vec![
                ffmpeg.to_string(),
                "-hide_banner".into(),
                "-i".into(),
                video_path.to_string(),
                "-vn".into(),
                "-ac".into(),
                "1".into(),
                "-ar".into(),
                "16000".into(),
                "-codec:a".into(),
                (*codec).into(),
                "-b:a".into(),
                "48k".into(),
                "-y".into(),
                out.clone(),
            ];
            json!({ "ext": ext, "out": out, "cmd": cmd })
        })
        .collect();

    Ok(json!({
        "timeout": duration_s.max(120.0),
        "attempts": attempts,
    }))
}

pub fn op_build_result(payload: &Value) -> CoreUtilsResult<Value> {
    let outcome = payload
        .get("outcome")
        .and_then(Value::as_str)
        .unwrap_or("failed");

    let result = match outcome {
        "ok" => {
            let text = payload.get("text").and_then(Value::as_str).unwrap_or("");
            let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
            json!({ "text": text, "status": "ok", "model": model })
        }
        "avail_error" => {
            let reason = payload.get("reason").and_then(Value::as_str).unwrap_or("");
            json!({
                "text": "",
                "status": "unavailable",
                "model": "",
                "detail": format!("transcription availability could not be checked: {reason}"),
            })
        }
        "not_available" => json!({
            "text": "",
            "status": "unavailable",
            "model": "",
            "detail": "no transcription model is configured",
        }),
        "extract_failed" => json!({
            "text": "",
            "status": "failed",
            "model": "",
            "detail": "the audio track could not be extracted",
        }),
        "stt_error" => {
            let status_code = payload
                .get("status_code")
                .and_then(Value::as_i64)
                .unwrap_or(0);
            let detail = payload.get("detail").and_then(Value::as_str).unwrap_or("");
            let status = if status_code == 503 {
                "unavailable"
            } else {
                "failed"
            };
            json!({
                "text": "",
                "status": status,
                "model": "",
                "detail": detail,
            })
        }
        _ => json!({
            "text": "",
            "status": "failed",
            "model": "",
            "detail": "unexpected transcription error (see server log)",
        }),
    };

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_plan_order_and_flags() {
        let plan = op_extract_plan(&json!({
            "ffmpeg": "/usr/bin/ffmpeg",
            "video_path": "/tmp/v.mp4",
            "scratch_dir": "/tmp/s",
            "duration_s": 10.0,
        }))
        .unwrap();
        assert_eq!(plan["timeout"], 120.0);
        let attempts = plan["attempts"].as_array().unwrap();
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0]["ext"], "mp3");
        assert_eq!(attempts[1]["ext"], "ogg");
    }

    #[test]
    fn test_build_result_shapes() {
        let ok = op_build_result(&json!({
            "outcome": "ok",
            "text": "hi",
            "model": "whisper-1",
        }))
        .unwrap();
        assert_eq!(
            ok,
            json!({"text": "hi", "status": "ok", "model": "whisper-1"})
        );

        let unavailable = op_build_result(&json!({
            "outcome": "stt_error",
            "status_code": 503,
            "detail": "down",
        }))
        .unwrap();
        assert_eq!(unavailable["status"], "unavailable");
        assert_eq!(unavailable["detail"], "down");
    }
}
