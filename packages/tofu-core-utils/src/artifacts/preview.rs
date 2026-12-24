//! Presentation preview manifest building, MIME/page-index validation, and
//! safe hyperlink bounding-box sanitization.

use std::sync::OnceLock;

use regex::Regex;
#[cfg(test)]
use serde_json::Map;
use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

use super::{opt_i64, opt_str};

#[cfg(test)]
pub const PPTX_MIME: &str =
    "application/vnd.openxmlformats-officedocument.presentationml.presentation";

fn safe_link_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r#"(?i)^(?:https?://|mailto:)[^\s<>"]+$"#).expect("valid safe link regex")
    })
}

fn clamp_unit(v: Option<&Value>) -> CoreUtilsResult<f64> {
    let raw = match v {
        Some(Value::Number(n)) => n
            .as_f64()
            .ok_or_else(|| CoreUtilsError::value_error("invalid coordinate"))?,
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| CoreUtilsError::value_error("invalid coordinate"))?,
        Some(Value::Bool(b)) => {
            if *b {
                1.0
            } else {
                0.0
            }
        }
        _ => return Err(CoreUtilsError::value_error("invalid coordinate")),
    };
    if raw.is_nan() {
        return Ok(0.0);
    }
    Ok(raw.clamp(0.0, 1.0))
}

#[cfg(test)]
pub fn op_check_mime(payload: &Value) -> CoreUtilsResult<Value> {
    let mime = opt_str(payload, "mime").unwrap_or("");
    if mime != PPTX_MIME {
        return Err(CoreUtilsError::new(
            "PreviewUnsupported",
            "Only .pptx attachments have a page preview",
        ));
    }
    Ok(Value::Bool(true))
}

#[cfg(test)]
pub fn op_pages_manifest(payload: &Value) -> CoreUtilsResult<Value> {
    let artifact_id = opt_str(payload, "artifact_id").unwrap_or("");
    let sha256 = opt_str(payload, "sha256").unwrap_or("");
    let geometry = payload
        .get("geometry")
        .and_then(Value::as_object)
        .ok_or_else(|| {
            CoreUtilsError::new("PreviewRenderError", "Presentation could not be read")
        })?;
    let page_count = geometry
        .get("pageCount")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if page_count < 1 {
        return Err(CoreUtilsError::new(
            "PreviewUnsupported",
            "Presentation has no pages",
        ));
    }
    let mut out = Map::new();
    out.insert("version".into(), Value::from(1));
    out.insert("artifactId".into(), Value::String(artifact_id.to_owned()));
    out.insert("sha256".into(), Value::String(sha256.to_owned()));
    for (k, v) in geometry {
        out.insert(k.clone(), v.clone());
    }
    Ok(Value::Object(out))
}

#[cfg(test)]
pub fn op_check_index(payload: &Value) -> CoreUtilsResult<Value> {
    let index_val = payload.get("index");
    let Some(index) = index_val.and_then(Value::as_i64) else {
        return Err(CoreUtilsError::new(
            "PreviewPageNotFound",
            "page index must be a non-negative integer",
        ));
    };
    if index < 0 {
        return Err(CoreUtilsError::new(
            "PreviewPageNotFound",
            "page index must be a non-negative integer",
        ));
    }
    if opt_i64(payload, "page_count").is_some_and(|page_count| index >= page_count) {
        return Err(CoreUtilsError::new(
            "PreviewPageNotFound",
            "page index outside the presentation",
        ));
    }
    Ok(Value::from(index))
}

pub fn op_page_payload(payload: &Value) -> CoreUtilsResult<Value> {
    let index = opt_i64(payload, "index").unwrap_or(0);
    let page_count = opt_i64(payload, "page_count").unwrap_or(0);
    let width = payload.get("width").cloned().unwrap_or(Value::from(0.0));
    let height = payload.get("height").cloned().unwrap_or(Value::from(0.0));
    let png_b64 = opt_str(payload, "png_b64").unwrap_or("");
    let raw_links = payload
        .get("links")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    let rx = safe_link_re();
    let mut links = Vec::with_capacity(raw_links.len());
    for item in raw_links {
        let Some(box_obj) = item.as_object() else {
            continue;
        };
        let Some(href) = box_obj.get("href").and_then(Value::as_str) else {
            continue;
        };
        if !rx.is_match(href) {
            continue;
        }
        links.push(json!({
            "href": href,
            "x": clamp_unit(box_obj.get("x"))?,
            "y": clamp_unit(box_obj.get("y"))?,
            "w": clamp_unit(box_obj.get("w"))?,
            "h": clamp_unit(box_obj.get("h"))?,
        }));
    }

    Ok(json!({
        "version": 1,
        "index": index,
        "pageCount": page_count,
        "width": width,
        "height": height,
        "image": format!("data:image/png;base64,{png_b64}"),
        "links": links,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_unsafe_links_and_clamps_boxes() {
        let res = op_page_payload(&json!({
            "index": 2,
            "page_count": 3,
            "width": 960.0,
            "height": 540.0,
            "png_b64": "AAAA",
            "links": [
                {"href": "https://jobs.example.com/1", "x": 0.1, "y": 0.2, "w": 0.3, "h": 0.05},
                {"href": "javascript:alert(1)", "x": 0.1, "y": 0.3, "w": 0.3, "h": 0.05},
                {"href": "mailto:hr@example.com", "x": -0.5, "y": 0.9, "w": 2.0, "h": 0.05}
            ]
        }))
        .unwrap();
        assert_eq!(res["image"], "data:image/png;base64,AAAA");
        let links = res["links"].as_array().unwrap();
        assert_eq!(links.len(), 2);
        assert_eq!(links[0]["href"], "https://jobs.example.com/1");
        assert_eq!(links[1]["href"], "mailto:hr@example.com");
        assert_eq!(links[1]["x"], 0.0);
        assert_eq!(links[1]["w"], 1.0);
    }

    #[test]
    fn validates_mime_manifest_and_indices() {
        assert_eq!(
            op_check_mime(&json!({"mime": PPTX_MIME})).unwrap(),
            Value::Bool(true)
        );
        assert_eq!(
            op_check_mime(&json!({"mime": "application/pdf"}))
                .unwrap_err()
                .error_type,
            "PreviewUnsupported"
        );
        assert_eq!(
            op_check_index(&json!({"index": -1}))
                .unwrap_err()
                .error_type,
            "PreviewPageNotFound"
        );
        assert_eq!(
            op_check_index(&json!({"index": 2, "page_count": 2}))
                .unwrap_err()
                .error_type,
            "PreviewPageNotFound"
        );
        assert_eq!(
            op_check_index(&json!({"index": true}))
                .unwrap_err()
                .error_type,
            "PreviewPageNotFound"
        );
        let m = op_pages_manifest(&json!({
            "artifact_id": "a1",
            "sha256": "deadbeef",
            "geometry": {"pageCount": 3, "width": 960.0, "height": 540.0}
        }))
        .unwrap();
        assert_eq!(m["pageCount"], 3);
        assert_eq!(m["version"], 1);
    }
}
