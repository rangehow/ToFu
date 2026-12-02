//! Pure-Rust OCR helper argument builder and completion envelope validator for `lib/knowledge/ocr.py`.

use crate::error::{StudioError, StudioResult};
use crate::knowledge::open_payload_source;
use serde_json::{json, Value};
use std::io::Read;

/// RPC: `knowledge_ocr_build_args`
pub fn op_build_args(payload: &Value) -> StudioResult<Value> {
    let mode = payload
        .get("mode")
        .and_then(Value::as_str)
        .ok_or_else(|| StudioError::value_error("missing string field 'mode'"))?;
    match mode {
        "image" => {
            let mime = payload
                .get("mime_type")
                .and_then(Value::as_str)
                .unwrap_or("");
            let filetype = match mime {
                "image/png" => "png",
                "image/jpeg" => "jpeg",
                "image/gif" => "gif",
                "image/webp" => "webp",
                "image/bmp" => "bmp",
                _ => return Err(StudioError::key_error(mime)),
            };
            Ok(json!(["image", filetype]))
        }
        "pdf" => {
            let page_arg = match payload.get("page_limit") {
                None | Some(Value::Null) => "-".to_owned(),
                Some(Value::Number(n)) => n
                    .as_i64()
                    .ok_or_else(|| StudioError::value_error("invalid page_limit"))?
                    .to_string(),
                Some(Value::String(s)) => s
                    .trim()
                    .parse::<i64>()
                    .map_err(|_| StudioError::value_error("invalid page_limit"))?
                    .to_string(),
                _ => return Err(StudioError::value_error("invalid page_limit")),
            };
            let max_chars = payload
                .get("max_chars")
                .and_then(Value::as_i64)
                .ok_or_else(|| StudioError::value_error("missing integer field 'max_chars'"))?;
            Ok(json!(["pdf", page_arg, max_chars.to_string()]))
        }
        other => Err(StudioError::value_error(format!(
            "unknown OCR mode: {other}"
        ))),
    }
}

/// RPC: `knowledge_ocr_parse_completion`
pub fn op_parse_completion(payload: &Value) -> StudioResult<Value> {
    let returncode = payload
        .get("returncode")
        .and_then(Value::as_i64)
        .unwrap_or(-1);
    let mut src = open_payload_source(payload, "path", "bytes_b64")?;
    let mut raw = Vec::new();
    src.read_to_end(&mut raw)
        .map_err(|e| StudioError::os_error(format!("failed to read OCR completion: {e}")))?;

    let parsed: Value = serde_json::from_slice(&raw).map_err(|_| {
        StudioError::ocr_worker_error(
            format!("OCR worker returned no valid completion (exit {returncode})"),
            "",
        )
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(StudioError::ocr_worker_error(
            format!("OCR worker returned no valid completion (exit {returncode})"),
            "",
        ));
    };

    let (Some(text), Some(warnings), Some(failures), Some(error)) = (
        obj.get("text"),
        obj.get("warnings"),
        obj.get("failures"),
        obj.get("error"),
    ) else {
        return Err(StudioError::ocr_worker_error(
            format!("OCR worker returned no valid completion (exit {returncode})"),
            "",
        ));
    };

    if !error.is_null() {
        let Some(err_obj) = error.as_object() else {
            return Err(StudioError::ocr_worker_error(
                "OCR worker returned an invalid error",
                "",
            ));
        };
        let error_type = match err_obj.get("type") {
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            Some(Value::Null) | None => "Error".to_owned(),
            Some(other) => {
                let s = other.to_string();
                if s.is_empty() {
                    "Error".to_owned()
                } else {
                    s
                }
            }
        };
        let message = match err_obj.get("message") {
            None => "OCR failed".to_owned(),
            Some(Value::String(s)) => s.clone(),
            Some(Value::Null) => "None".to_owned(),
            Some(other) => other.to_string(),
        };
        return Err(StudioError::ocr_worker_error(
            format!("{error_type}: {message}"),
            error_type,
        ));
    }

    let valid_warnings = warnings
        .as_array()
        .is_some_and(|arr| arr.iter().all(Value::is_string));
    if !text.is_string() || !valid_warnings || !failures.is_object() {
        return Err(StudioError::ocr_worker_error(
            "OCR worker returned an invalid completion",
            "",
        ));
    }
    if returncode != 0 {
        return Err(StudioError::ocr_worker_error(
            format!("OCR worker did not complete (exit {returncode})"),
            "",
        ));
    }

    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine as _;

    #[test]
    fn test_parse_completion_success_and_worker_error() {
        let ok_json = br#"{"text":"hello","warnings":[],"failures":{},"error":null}"#;
        let b64 = base64::engine::general_purpose::STANDARD.encode(ok_json);
        let res = op_parse_completion(&json!({"bytes_b64": b64, "returncode": 0})).unwrap();
        assert_eq!(res["text"], "hello");

        let err_json =
            br#"{"text":"","warnings":[],"failures":{},"error":{"type":"FzErrorFormat","message":"bad"}}"#;
        let err_b64 = base64::engine::general_purpose::STANDARD.encode(err_json);
        let err = op_parse_completion(&json!({"bytes_b64": err_b64, "returncode": 1})).unwrap_err();
        assert_eq!(err.error_type, "OcrWorkerError");
        assert_eq!(err.message, "FzErrorFormat: bad");
    }

    #[test]
    fn test_build_args_image_and_pdf() {
        assert_eq!(
            op_build_args(&json!({"mode": "image", "mime_type": "image/png"})).unwrap(),
            json!(["image", "png"])
        );
        assert!(op_build_args(&json!({"mode": "image", "mime_type": "image/tiff"})).is_err());
        assert_eq!(
            op_build_args(&json!({"mode": "pdf", "page_limit": null, "max_chars": 1000})).unwrap(),
            json!(["pdf", "-", "1000"])
        );
    }
}
