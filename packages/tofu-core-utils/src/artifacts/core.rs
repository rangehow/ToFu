//! Artifact format detection, row decoding, presentation projection, public
//! metadata whitelist sanitization, and create/dedupe validation.

use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::response_files::validate_public_file_info;
use super::{opt_bool, opt_i64, opt_str, parse_positive_user_id, posix_splitext_ext};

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

pub fn op_is_renderable_path(payload: &Value) -> CoreUtilsResult<Value> {
    let path = opt_str(payload, "path").unwrap_or("");
    Ok(Value::Bool(detect_format_str(path).is_some()))
}

pub fn op_detect_format(payload: &Value) -> CoreUtilsResult<Value> {
    let path = opt_str(payload, "path").unwrap_or("");
    Ok(match detect_format_str(path) {
        Some(fmt) => Value::String(fmt.to_owned()),
        None => Value::Null,
    })
}

fn is_truthy(v: Option<&Value>) -> bool {
    match v {
        None | Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n
            .as_i64()
            .map(|i| i != 0)
            .or_else(|| n.as_f64().map(|f| f != 0.0))
            .unwrap_or(false),
        Some(Value::String(s)) => !s.is_empty(),
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(m)) => !m.is_empty(),
    }
}

fn truthy_or_empty_str(v: Option<&Value>) -> Value {
    match v {
        Some(val) if is_truthy(Some(val)) => val.clone(),
        _ => Value::String(String::new()),
    }
}

fn int_or_default(v: Option<&Value>, default: i64) -> i64 {
    if !is_truthy(v) {
        return default;
    }
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(default),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn maybe_json(v: Option<&Value>) -> (Value, Option<String>) {
    match v {
        None | Some(Value::Null) => (Value::Object(Map::new()), None),
        Some(Value::String(s)) if s.is_empty() => (Value::Object(Map::new()), None),
        Some(val @ (Value::Object(_) | Value::Array(_))) => (val.clone(), None),
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s) {
            Ok(parsed) => (parsed, None),
            Err(err) => (Value::Object(Map::new()), Some(err.to_string())),
        },
        Some(other) => (
            Value::Object(Map::new()),
            Some(format!("unsupported JSON value: {other}")),
        ),
    }
}

pub fn op_row_to_meta(payload: &Value) -> CoreUtilsResult<Value> {
    let Some(row) = payload.get("row").and_then(Value::as_object) else {
        return Ok(json!({ "meta": {}, "decode_errors": [] }));
    };
    let with_content = opt_bool(payload, "with_content").unwrap_or(false);
    let mut decode_errors: Vec<String> = Vec::new();
    let (source_ref, err1) = maybe_json(row.get("source_ref"));
    if let Some(e) = err1 {
        decode_errors.push(e);
    }
    let (meta_val, err2) = maybe_json(row.get("meta"));
    if let Some(e) = err2 {
        decode_errors.push(e);
    }

    let mut result = Map::new();
    result.insert("id".into(), row.get("id").cloned().unwrap_or(Value::Null));
    result.insert(
        "conv_id".into(),
        row.get("conv_id").cloned().unwrap_or(Value::Null),
    );
    result.insert("task_id".into(), truthy_or_empty_str(row.get("task_id")));
    result.insert("msg_id".into(), truthy_or_empty_str(row.get("msg_id")));
    result.insert(
        "source".into(),
        row.get("source").cloned().unwrap_or(Value::Null),
    );
    result.insert("source_ref".into(), source_ref);
    result.insert(
        "format".into(),
        row.get("format").cloned().unwrap_or(Value::Null),
    );
    result.insert("title".into(), truthy_or_empty_str(row.get("title")));
    result.insert(
        "content_sha256".into(),
        row.get("content_sha256").cloned().unwrap_or(Value::Null),
    );
    result.insert(
        "size_bytes".into(),
        Value::from(int_or_default(row.get("size_bytes"), 0)),
    );
    result.insert(
        "version".into(),
        Value::from(int_or_default(row.get("version"), 1)),
    );
    result.insert(
        "parent_id".into(),
        truthy_or_empty_str(row.get("parent_id")),
    );
    result.insert("pinned".into(), Value::Bool(is_truthy(row.get("pinned"))));
    result.insert("meta".into(), meta_val);
    result.insert(
        "created_at".into(),
        Value::from(int_or_default(row.get("created_at"), 0)),
    );
    if with_content {
        result.insert("content".into(), truthy_or_empty_str(row.get("content")));
    }
    Ok(json!({ "meta": result, "decode_errors": decode_errors }))
}

pub(crate) fn compute_presentation_format(
    source: Option<&str>,
    format: Option<&Value>,
    meta: Option<&Value>,
) -> CoreUtilsResult<Value> {
    let meta_obj = meta.and_then(Value::as_object);
    if source == Some("rich_response")
        && meta_obj
            .and_then(|m| m.get("richResponse"))
            .and_then(Value::as_object)
            .is_some()
    {
        return Ok(Value::String("rich".into()));
    }
    if source == Some("response_file") {
        let info_val = meta_obj.and_then(|m| m.get("responseFile"));
        let Some(info_obj) = info_val.and_then(Value::as_object) else {
            return Err(CoreUtilsError::new(
                "ArtifactNotFoundError",
                "Response file unavailable",
            ));
        };
        validate_public_file_info(info_obj).map_err(|_| {
            CoreUtilsError::new("ArtifactNotFoundError", "Response file unavailable")
        })?;
        if parse_positive_user_id(info_obj.get("ownerUserId")).is_none() {
            return Err(CoreUtilsError::new(
                "ArtifactNotFoundError",
                "Response file unavailable",
            ));
        }
        if info_obj.get("kind").and_then(Value::as_str) == Some("attachment") {
            return Ok(Value::String("file".into()));
        }
    }
    Ok(format.cloned().unwrap_or(Value::Null))
}

pub fn op_presentation_format(payload: &Value) -> CoreUtilsResult<Value> {
    compute_presentation_format(
        opt_str(payload, "source"),
        payload.get("format"),
        payload.get("meta"),
    )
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

pub fn op_public_meta(payload: &Value) -> CoreUtilsResult<Value> {
    let has_content = opt_bool(payload, "has_content").unwrap_or(false);
    let Some(meta) = payload.get("meta").and_then(Value::as_object) else {
        return Ok(json!({ "result": {}, "keep_content": false }));
    };
    let (result, keep_content) = sanitize_public_meta(meta, has_content)?;
    Ok(json!({ "result": result, "keep_content": keep_content }))
}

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

pub fn op_finalize_create(payload: &Value) -> CoreUtilsResult<Value> {
    let mut artifact = payload
        .get("artifact")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| CoreUtilsError::value_error("artifact object is required"))?;
    let created = opt_bool(payload, "created").unwrap_or(false);
    let source = opt_str(payload, "source").unwrap_or("");
    let format = opt_str(payload, "format").unwrap_or("");

    let pres_fmt = compute_presentation_format(
        artifact.get("source").and_then(Value::as_str),
        artifact.get("format"),
        artifact.get("meta"),
    )?;
    artifact.insert("format".into(), pres_fmt);

    if !created {
        const PROTECTED: &[&str] = &["response_file", "response_asset", "rich_response"];
        let art_source = artifact.get("source").and_then(Value::as_str).unwrap_or("");
        let art_format = artifact.get("format").and_then(Value::as_str).unwrap_or("");
        if PROTECTED.contains(&source) || PROTECTED.contains(&art_source) {
            let expected = payload.get("meta").and_then(Value::as_object);
            let stored = artifact.get("meta").and_then(Value::as_object);
            let mut compatible = art_source == source && art_format == format;
            if compatible && source == "response_file" {
                let s_rf = stored
                    .and_then(|m| m.get("responseFile"))
                    .and_then(Value::as_object);
                let e_rf = expected
                    .and_then(|m| m.get("responseFile"))
                    .and_then(Value::as_object);
                let fields = [
                    "version",
                    "kind",
                    "mime",
                    "sizeBytes",
                    "sha256",
                    "scriptRisk",
                    "ownerUserId",
                ];
                compatible = fields
                    .iter()
                    .all(|k| s_rf.and_then(|m| m.get(*k)) == e_rf.and_then(|m| m.get(*k)));
            } else if compatible && source == "response_asset" {
                let s_ra = stored
                    .and_then(|m| m.get("responseAsset"))
                    .and_then(Value::as_object);
                let e_ra = expected
                    .and_then(|m| m.get("responseAsset"))
                    .and_then(Value::as_object);
                compatible = s_ra.and_then(|m| m.get("ownerUserId"))
                    == e_ra.and_then(|m| m.get("ownerUserId"));
            }
            if !compatible {
                return Err(CoreUtilsError::value_error(
                    "Publication collided with incompatible artifact evidence",
                ));
            }
        }
    }
    Ok(Value::Object(artifact))
}

pub fn op_clamp_library_limit(payload: &Value) -> CoreUtilsResult<Value> {
    let limit = opt_i64(payload, "limit").unwrap_or(50);
    if limit <= 0 {
        return Ok(Value::from(0));
    }
    Ok(Value::from(limit.min(200)))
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

        assert!(op_prepare_create(&json!({
            "conv_id": "",
            "format": "markdown",
            "content_is_str": true
        }))
        .is_err());
        assert!(op_prepare_create(&json!({
            "conv_id": "c1",
            "format": "pdf",
            "content_is_str": true
        }))
        .is_err());
    }
}
