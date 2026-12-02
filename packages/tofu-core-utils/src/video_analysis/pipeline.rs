//! Upload-time pipeline probe validation, directory resolution, and completion
//! projection helpers.

use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::video_analysis::json_as_i64_loose;

pub fn op_videos_dir(payload: &Value) -> CoreUtilsResult<Value> {
    let uploads_root = payload
        .get("uploads_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = Path::new(uploads_root).join("videos");
    fs::create_dir_all(&path)
        .map_err(|e| CoreUtilsError::os_error(format!("failed to create videos dir: {e}")))?;
    Ok(Value::String(path.to_string_lossy().into_owned()))
}

pub fn op_validate_probe(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(probe) = payload.get("probe").and_then(Value::as_object) else {
        return Ok(json!({
            "ok": false,
            "error": "not a readable video file",
        }));
    };
    let codec = probe.get("codec").and_then(Value::as_str).unwrap_or("");
    if codec.is_empty() {
        return Ok(json!({
            "ok": false,
            "error": "not a readable video file",
        }));
    }
    let duration_s = probe.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    if !duration_s.is_finite() || duration_s <= 0.0 {
        return Ok(json!({
            "ok": false,
            "error": "could not determine video duration",
        }));
    }
    let source_fps = probe.get("fps").and_then(Value::as_f64).unwrap_or(0.0);
    let has_audio = probe
        .get("has_audio")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    Ok(json!({
        "ok": true,
        "duration_s": duration_s,
        "source_fps": source_fps,
        "has_audio": has_audio,
    }))
}

pub fn op_project_completion(payload: &Value) -> CoreUtilsResult<Value> {
    let attachment = payload
        .get("attachment")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();

    let mut record_projection = Map::new();
    for (k, v) in &attachment {
        if k != "status" && k != "phase" {
            record_projection.insert(k.clone(), v.clone());
        }
    }
    let avg_frame_bytes = json_as_i64_loose(attachment.get("avgFrameBytes"));

    Ok(json!({
        "record_projection": Value::Object(record_projection),
        "avg_frame_bytes": avg_frame_bytes,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_probe() {
        let missing = op_validate_probe(&json!({"probe": null})).unwrap();
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["error"], "not a readable video file");

        let bad_dur =
            op_validate_probe(&json!({"probe": {"codec": "h264", "duration": -1.0}})).unwrap();
        assert_eq!(bad_dur["ok"], false);
        assert_eq!(bad_dur["error"], "could not determine video duration");

        let null_dur =
            op_validate_probe(&json!({"probe": {"codec": "h264", "duration": null}})).unwrap();
        assert_eq!(null_dur["ok"], false);
        assert_eq!(null_dur["error"], "could not determine video duration");

        let ok = op_validate_probe(&json!({
            "probe": {"codec": "h264", "duration": 12.5, "fps": 30.0, "has_audio": true}
        }))
        .unwrap();
        assert_eq!(ok["ok"], true);
        assert_eq!(ok["duration_s"], 12.5);
        assert_eq!(ok["source_fps"], 30.0);
        assert_eq!(ok["has_audio"], true);
    }

    #[test]
    fn test_project_completion_strips_status_and_phase() {
        let res = op_project_completion(&json!({
            "attachment": {
                "attachmentId": "v1",
                "status": "ready",
                "phase": "done",
                "avgFrameBytes": 4200,
                "frameCount": 16,
            }
        }))
        .unwrap();
        let proj = res["record_projection"].as_object().unwrap();
        assert!(!proj.contains_key("status"));
        assert!(!proj.contains_key("phase"));
        assert_eq!(proj["attachmentId"], "v1");
        assert_eq!(res["avg_frame_bytes"], 4200);
    }
}
