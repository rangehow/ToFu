//! PPTX translation output naming, progress events, and result payload builders
//! (`lib/translate/pptx.py`).

use crate::error::StudioResult;
use crate::translate::text_ratios::value_to_py_str;
use crate::util::{opt_str, py_fmt_fixed, req_str};
use serde_json::{json, Value};
use std::path::Path;

/// Exact POSIX `os.path.splitext(p)[0]`.
pub fn posix_splitext_stem(path: &str) -> &str {
    let sep_idx = path.rfind('/');
    let filename_start = sep_idx.map_or(0, |i| i + 1);
    let filename = &path[filename_start..];
    let Some(dot_rel) = filename.rfind('.') else {
        return path;
    };
    // Leading dots (e.g. ".pptx", "..foo") are not extensions.
    if filename[..dot_rel].bytes().all(|b| b == b'.') {
        return path;
    }
    &path[..filename_start + dot_rel]
}

pub fn op_pptx_output_plan(payload: &Value) -> StudioResult<Value> {
    let filename = req_str(payload, "filename")?;
    let task_id = req_str(payload, "task_id")?;
    let upload_dir = req_str(payload, "upload_dir")?;

    let stem = posix_splitext_stem(filename);
    let output_filename = format!("{stem}_translated_{task_id}.pptx");
    let output_path = Path::new(upload_dir)
        .join(&output_filename)
        .to_string_lossy()
        .into_owned();
    let download_url = format!("/api/translate/pptx/download/{output_filename}");
    let chunk_label = format!(":pptx-{task_id}");

    Ok(json!({
        "output_filename": output_filename,
        "output_path": output_path,
        "download_url": download_url,
        "chunk_label": chunk_label,
    }))
}

pub fn op_pptx_progress_payload(payload: &Value) -> StudioResult<Value> {
    let current = payload
        .get("current")
        .map(value_to_py_str)
        .unwrap_or_else(|| "0".to_string());
    let total = payload
        .get("total")
        .map(value_to_py_str)
        .unwrap_or_else(|| "0".to_string());
    let progress = format!("{current}/{total}");
    Ok(json!({
        "progress": progress,
        "fields": { "progress": progress },
        "event": {
            "type": "running",
            "status": "running",
            "progress": progress,
        },
    }))
}

pub fn op_pptx_result_payload(payload: &Value) -> StudioResult<Value> {
    let output_filename = req_str(payload, "output_filename")?;
    let download_url = req_str(payload, "download_url")?;
    let filename = opt_str(payload, "filename").unwrap_or("");
    let task_tag = opt_str(payload, "task_tag").unwrap_or("");
    let result = payload.get("result").unwrap_or(&Value::Null);

    let ok = result.get("ok").and_then(Value::as_bool).unwrap_or(false);
    if !ok {
        let err_text = result
            .get("error")
            .and_then(|v| {
                if v.is_null() {
                    None
                } else {
                    let s = value_to_py_str(v);
                    if s.is_empty() {
                        None
                    } else {
                        Some(s)
                    }
                }
            })
            .unwrap_or_else(|| "Translation failed".to_string());
        return Ok(json!({
            "ok": false,
            "error_text": err_text,
            "envelope_args": {
                "kind": "generic",
                "detail": err_text,
                "context": "pptx-translate",
                "source": "routes.translate:pptx",
                "raw": err_text,
            },
            "log_message": format!("[PPTX-Translate] Task {task_tag} failed: {err_text}"),
        }));
    }

    let slides = result.get("slides").cloned().unwrap_or_else(|| json!(0));
    let segments = result.get("segments").cloned().unwrap_or_else(|| json!(0));
    let chars_translated = result
        .get("chars_translated")
        .cloned()
        .unwrap_or_else(|| json!(0));
    let errors = result.get("errors").cloned().unwrap_or_else(|| json!(0));
    let elapsed = result.get("elapsed").cloned().unwrap_or_else(|| json!(0));

    let slides_i = slides.as_i64().unwrap_or(0);
    let segments_i = segments.as_i64().unwrap_or(0);
    let chars_i = chars_translated.as_i64().unwrap_or(0);
    let elapsed_f = elapsed
        .as_f64()
        .or_else(|| elapsed.as_i64().map(|n| n as f64))
        .unwrap_or(0.0);

    let log_message = format!(
        "[PPTX-Translate] Task {task_tag} done: {filename} — {slides_i} slides, \
         {segments_i} segments, {chars_i} chars, {}s",
        py_fmt_fixed(elapsed_f, 1)
    );

    Ok(json!({
        "ok": true,
        "task_result": {
            "filename": output_filename,
            "download_url": download_url,
            "slides": slides,
            "segments": segments,
            "chars_translated": chars_translated,
            "errors": errors,
            "elapsed": elapsed,
        },
        "log_message": log_message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pptx_plan_and_payloads() {
        assert_eq!(posix_splitext_stem("deck.pptx"), "deck");
        assert_eq!(posix_splitext_stem(".hidden"), ".hidden");
        assert_eq!(posix_splitext_stem("dir.v1/deck"), "dir.v1/deck");

        let plan = op_pptx_output_plan(&json!({
            "filename": "slides.pptx",
            "task_id": "t123",
            "upload_dir": "/tmp/uploads/pptx",
        }))
        .unwrap();
        assert_eq!(plan["output_filename"], "slides_translated_t123.pptx");
        assert_eq!(
            plan["download_url"],
            "/api/translate/pptx/download/slides_translated_t123.pptx"
        );
        assert_eq!(plan["chunk_label"], ":pptx-t123");

        let prog = op_pptx_progress_payload(&json!({"current": 3, "total": 10})).unwrap();
        assert_eq!(prog["progress"], "3/10");
        assert_eq!(prog["event"]["status"], "running");
    }
}
