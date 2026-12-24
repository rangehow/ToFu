//! Artifact format detection, row decoding, presentation projection, public
//! metadata whitelist sanitization, and create/dedupe validation.

#[cfg(test)]
use serde_json::json;
use serde_json::{Map, Value};
#[cfg(test)]
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::response_files::validate_public_file_info;
#[cfg(test)]
use super::{opt_bool, opt_i64, opt_str, posix_splitext_ext};

#[cfg(test)]
const ALLOWED_FORMATS: &[&str] = &["markdown", "html", "svg", "rich", "file"];

const PUBLIC_META_FIELDS: &[&str] = &[
    "id",
    "conv_id",
    "task_id",
    "msg_id",
    "source",
    "source_ref",
    "format",
    "title",
    "content_sha256",
    "size_bytes",
    "version",
    "parent_id",
    "pinned",
    "created_at",
    "content",
];

#[cfg(test)]
pub(crate) fn detect_format_str(path: &str) -> Option<&'static str> {
    if path.is_empty() {
        return None;
    }
    let lowered = path.to_lowercase();
    match posix_splitext_ext(&lowered) {
        ".md" | ".markdown" => Some("markdown"),
        ".html" | ".htm" => Some("html"),
        ".svg" => Some("svg"),
        _ => None,
    }
}

pub(crate) fn sanitize_public_meta(
    meta: &Map<String, Value>,
    has_external_content: bool,
) -> CoreUtilsResult<(Map<String, Value>, bool)> {
    if meta.is_empty() && !has_external_content {
        return Ok((Map::new(), false));
    }
    let mut result = Map::new();
    for (k, v) in meta {
        if PUBLIC_META_FIELDS.contains(&k.as_str()) {
            result.insert(k.clone(), v.clone());
        }
    }
    let inner_meta = meta.get("meta").and_then(Value::as_object);
    if let Some(rich) = inner_meta
        .filter(|_| meta.get("format").and_then(Value::as_str) == Some("rich"))
        .and_then(|m| m.get("richResponse"))
        .and_then(Value::as_object)
        .filter(|r| r.get("version").and_then(Value::as_i64) == Some(1))
    {
        let mut m = Map::new();
        m.insert("richResponse".into(), Value::Object(rich.clone()));
        result.insert("meta".into(), Value::Object(m));
    }
    let mut keep_content = has_external_content;
    if meta.get("source").and_then(Value::as_str) == Some("response_file") {
        result.remove("content");
        keep_content = false;
        result.insert("source_ref".into(), Value::Object(Map::new()));
        let Some(info_obj) = inner_meta
            .and_then(|m| m.get("responseFile"))
            .and_then(Value::as_object)
        else {
            return Err(CoreUtilsError::new(
                "ArtifactNotFoundError",
                "Response file unavailable",
            ));
        };
        let validated = validate_public_file_info(info_obj).map_err(|_| {
            CoreUtilsError::new("ArtifactNotFoundError", "Response file unavailable")
        })?;
        let mut m = Map::new();
        m.insert("responseFile".into(), Value::Object(validated));
        result.insert("meta".into(), Value::Object(m));
    }
    Ok((result, keep_content))
}

#[cfg(test)]
pub fn op_public_meta(payload: &Value) -> CoreUtilsResult<Value> {
    let has_content = opt_bool(payload, "has_content").unwrap_or(false);
    let Some(meta) = payload.get("meta").and_then(Value::as_object) else {
        return Ok(json!({ "result": {}, "keep_content": false }));
    };
    let (result, keep_content) = sanitize_public_meta(meta, has_content)?;
    Ok(json!({ "result": result, "keep_content": keep_content }))
}

#[cfg(test)]
pub fn op_prepare_create(payload: &Value) -> CoreUtilsResult<Value> {
    let conv_id = opt_str(payload, "conv_id").unwrap_or("");
    if conv_id.is_empty() {
        return Err(CoreUtilsError::value_error("conv_id is required"));
    }
    let format = opt_str(payload, "format").unwrap_or("");
    if !ALLOWED_FORMATS.contains(&format) {
        return Err(CoreUtilsError::value_error(format!(
            "Invalid format: '{format}' (allowed: ('markdown', 'html', 'svg', 'rich', 'file'))"
        )));
    }
    if !opt_bool(payload, "content_is_str").unwrap_or(false) {
        let type_name = opt_str(payload, "content_type_name").unwrap_or("unknown");
        return Err(CoreUtilsError::type_error(format!(
            "content must be str, got {type_name}"
        )));
    }
    if !opt_bool(payload, "source_ref_valid").unwrap_or(true) {
        return Err(CoreUtilsError::type_error("source_ref must be a dict"));
    }
    if !opt_bool(payload, "meta_valid").unwrap_or(true) {
        return Err(CoreUtilsError::type_error("meta must be a dict"));
    }
    let artifact_id = Uuid::new_v4().to_string();
    let storage_format = if format == "rich" || format == "file" {
        "markdown"
    } else {
        format
    };
    let raw_title = opt_str(payload, "title").unwrap_or("");
    let title: String = raw_title.trim().chars().take(300).collect();
    let idempotency_key = format!("artifact.create:{artifact_id}");
    let source = opt_str(payload, "source").unwrap_or("");
    let task_id = opt_str(payload, "task_id").unwrap_or("");
    let msg_id = opt_str(payload, "msg_id").unwrap_or("");
    let parent_id = opt_str(payload, "parent_id").unwrap_or("");
    let created_at = opt_i64(payload, "created_at").unwrap_or(0);
    let source_ref = payload
        .get("source_ref")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let meta = payload
        .get("meta")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));

    Ok(json!({
        "artifact_id": artifact_id,
        "storage_format": storage_format,
        "title": title,
        "idempotency_key": idempotency_key,
        "storage_params": {
            "artifact_id": artifact_id,
            "conv_id": conv_id,
            "task_id": task_id,
            "msg_id": msg_id,
            "source": source,
            "source_ref": source_ref,
            "format": storage_format,
            "title": title,
            "parent_id": parent_id,
            "meta": meta,
            "created_at": created_at,
        },
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_detection_and_renderable_paths() {
        assert_eq!(detect_format_str("report.md"), Some("markdown"));
        assert_eq!(detect_format_str("REPORT.MD"), Some("markdown"));
        assert_eq!(detect_format_str("a/b/c.markdown"), Some("markdown"));
        assert_eq!(detect_format_str("out.html"), Some("html"));
        assert_eq!(detect_format_str("out.htm"), Some("html"));
        assert_eq!(detect_format_str("chart.svg"), Some("svg"));
        assert_eq!(detect_format_str("script.py"), None);
        assert_eq!(detect_format_str("README"), None);
        assert_eq!(detect_format_str(""), None);
    }

    #[test]
    fn public_meta_strips_internal_fields_and_preserves_rich() {
        let row = json!({
            "id": "a1",
            "conv_id": "c1",
            "format": "markdown",
            "title": "r.md",
            "source_ref": {"path": "r.md"},
            "meta": {"word_count": 42},
            "_secret": "nope"
        });
        let out = op_public_meta(&json!({"meta": row, "has_content": false})).unwrap();
        let res = out["result"].as_object().unwrap();
        assert!(!res.contains_key("meta"));
        assert!(!res.contains_key("_secret"));
        assert_eq!(res["id"], "a1");

        let rich_row = json!({
            "id": "r1",
            "format": "rich",
            "meta": {"richResponse": {"version": 1, "blocks": []}}
        });
        let rich_out = op_public_meta(&json!({"meta": rich_row, "has_content": true})).unwrap();
        assert_eq!(rich_out["keep_content"], true);
        assert_eq!(rich_out["result"]["meta"]["richResponse"]["version"], 1);
    }

    #[test]
    fn prepare_create_validates_and_maps_storage_format() {
        let ok = op_prepare_create(&json!({
            "conv_id": "c1",
            "format": "file",
            "source": "response_file",
            "content_is_str": true,
            "source_ref_valid": true,
            "meta_valid": true,
            "title": "  hello  "
        }))
        .unwrap();
        assert_eq!(ok["storage_format"], "markdown");
        assert_eq!(ok["title"], "hello");
        assert!(ok["artifact_id"].as_str().unwrap().len() == 36);

        let missing_conv = op_prepare_create(&json!({
            "conv_id": "",
            "format": "markdown",
            "content_is_str": true
        }))
        .unwrap_err();
        assert_eq!(missing_conv.error_type, "ValueError");
        assert_eq!(missing_conv.message, "conv_id is required");

        let bad_format = op_prepare_create(&json!({
            "conv_id": "c1",
            "format": "pdf",
            "content_is_str": true
        }))
        .unwrap_err();
        assert_eq!(bad_format.error_type, "ValueError");
        assert!(bad_format.message.contains("Invalid format: 'pdf'"));
    }
}
