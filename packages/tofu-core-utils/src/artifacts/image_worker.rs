//! Image validation worker metadata validation and JSON envelope formatting.

use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::{opt_bool, opt_i64, opt_str};

fn mime_for_format(fmt: &str) -> Option<&'static str> {
    match fmt {
        "PNG" => Some("image/png"),
        "JPEG" => Some("image/jpeg"),
        "WEBP" => Some("image/webp"),
        "GIF" => Some("image/gif"),
        _ => None,
    }
}

pub fn op_build_info(payload: &Value) -> CoreUtilsResult<Value> {
    let fmt = opt_str(payload, "format").unwrap_or("");
    let mime = mime_for_format(fmt);
    let width = opt_i64(payload, "width").unwrap_or(0);
    let height = opt_i64(payload, "height").unwrap_or(0);
    let frames = opt_i64(payload, "frames").unwrap_or(0);
    let size_bytes = opt_i64(payload, "size_bytes").unwrap_or(0);
    let sha256 = opt_str(payload, "sha256").unwrap_or("");

    let Some(mime) = mime else {
        return Err(CoreUtilsError::value_error(
            "Unsupported image format or geometry",
        ));
    };
    if width <= 0 || height <= 0 || frames <= 0 || size_bytes <= 0 {
        return Err(CoreUtilsError::value_error(
            "Unsupported image format or geometry",
        ));
    }
    Ok(json!({
        "mime": mime,
        "width": width,
        "height": height,
        "sizeBytes": size_bytes,
        "sha256": sha256,
    }))
}

pub fn op_worker_envelope(payload: &Value) -> CoreUtilsResult<Value> {
    let ok = opt_bool(payload, "ok").unwrap_or(false);
    let envelope = if ok {
        json!({
            "ok": true,
            "info": payload.get("info").cloned().unwrap_or(Value::Null),
        })
    } else {
        let error = opt_str(payload, "error")
            .filter(|s| !s.is_empty())
            .unwrap_or("Invalid or undecodable PNG/JPEG/WebP/GIF");
        json!({
            "ok": false,
            "error": error,
        })
    };
    let encoded = serde_json::to_string(&envelope)
        .map_err(|e| CoreUtilsError::runtime_error(e.to_string()))?;
    Ok(json!({
        "json": encoded,
        "exit_code": if ok { 0 } else { 1 },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_and_rejects_image_info() {
        let info = op_build_info(&json!({
            "format": "PNG",
            "width": 8,
            "height": 10,
            "frames": 1,
            "size_bytes": 128,
            "sha256": "deadbeef"
        }))
        .unwrap();
        assert_eq!(info["mime"], "image/png");
        assert_eq!(info["width"], 8);

        assert!(op_build_info(&json!({
            "format": "BMP",
            "width": 8,
            "height": 10,
            "frames": 1,
            "size_bytes": 128
        }))
        .is_err());
        assert!(op_build_info(&json!({
            "format": "PNG",
            "width": 0,
            "height": 10,
            "frames": 1,
            "size_bytes": 128
        }))
        .is_err());
    }

    #[test]
    fn formats_worker_envelopes() {
        let ok = op_worker_envelope(&json!({"ok": true, "info": {"width": 4}})).unwrap();
        assert_eq!(ok["exit_code"], 0);
        assert_eq!(ok["json"], r#"{"ok":true,"info":{"width":4}}"#);

        let fail = op_worker_envelope(&json!({"ok": false})).unwrap();
        assert_eq!(fail["exit_code"], 1);
        assert_eq!(
            fail["json"],
            r#"{"ok":false,"error":"Invalid or undecodable PNG/JPEG/WebP/GIF"}"#
        );
    }
}
