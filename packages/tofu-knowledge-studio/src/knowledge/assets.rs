//! Pure-Rust visual asset magic sniffing, proxy text formatting, validation,
//! PDF rect overlap checks, and OOXML media filtering for `packages/tofu-knowledge-studio/src`.

use crate::error::{StudioError, StudioResult};
use crate::knowledge::chunking::py_trim;
use crate::knowledge::ingest::{format_commas, py_splitext_ext};
use base64::Engine as _;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

pub const IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];

fn ooxml_media_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:word/media|ppt/media|xl/media|pictures)/")
            .expect("valid ooxml media regex")
    })
}

/// Detect supported raster image MIME from leading magic bytes.
pub fn detect_image_mime_bytes(raw: &[u8]) -> &'static str {
    if raw.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if raw.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg";
    }
    if raw.starts_with(b"GIF87a") || raw.starts_with(b"GIF89a") {
        return "image/gif";
    }
    if raw.len() >= 12 && raw.starts_with(b"RIFF") && &raw[8..12] == b"WEBP" {
        return "image/webp";
    }
    if raw.starts_with(b"BM") {
        return "image/bmp";
    }
    ""
}

fn mime_suffix(mime: &str) -> &'static str {
    match mime {
        "image/png" => ".png",
        "image/jpeg" => ".jpg",
        "image/gif" => ".gif",
        "image/webp" => ".webp",
        "image/bmp" => ".bmp",
        _ => ".bin",
    }
}

fn decode_head_b64(payload: &Value) -> StudioResult<Vec<u8>> {
    let b64 = payload
        .get("head_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| StudioError::value_error(format!("invalid head_b64: {e}")))
}

/// RPC: `knowledge_detect_image_mime`
pub fn op_detect_image_mime(payload: &Value) -> StudioResult<Value> {
    let head = decode_head_b64(payload)?;
    Ok(Value::String(detect_image_mime_bytes(&head).to_owned()))
}

/// RPC: `knowledge_validate_image_header`
pub fn op_validate_image_header(payload: &Value) -> StudioResult<Value> {
    let head = decode_head_b64(payload)?;
    let mime = detect_image_mime_bytes(&head);
    if mime.is_empty() {
        return Err(StudioError::knowledge_image_error(
            "Unsupported or corrupt image",
        ));
    }
    let expected_mime = payload
        .get("expected_mime")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !expected_mime.is_empty() && mime != expected_mime {
        return Err(StudioError::knowledge_image_error(
            "Image contents do not match their declared type",
        ));
    }
    let size_bytes = payload
        .get("size_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let max_bytes = payload
        .get("max_asset_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(25 * 1024 * 1024);
    if size_bytes > max_bytes {
        return Err(StudioError::knowledge_image_error(format!(
            "Image exceeds the {} MB visual-asset limit",
            max_bytes / 1_048_576
        )));
    }
    Ok(json!({
        "mime_type": mime,
        "suffix": mime_suffix(mime),
    }))
}

/// RPC: `knowledge_validate_image_dimensions`
pub fn op_validate_image_dimensions(payload: &Value) -> StudioResult<Value> {
    let width = payload.get("width").and_then(Value::as_i64).unwrap_or(0);
    let height = payload.get("height").and_then(Value::as_i64).unwrap_or(0);
    let max_pixels = payload
        .get("max_image_pixels")
        .and_then(Value::as_u64)
        .unwrap_or(40_000_000);
    if width <= 0 || height <= 0 || i128::from(width) * i128::from(height) > i128::from(max_pixels)
    {
        return Err(StudioError::knowledge_image_error(format!(
            "Image dimensions exceed the {}-pixel safety limit",
            format_commas(max_pixels)
        )));
    }
    let mime = payload
        .get("mime_type")
        .and_then(Value::as_str)
        .unwrap_or("");
    let suffix = payload
        .get("suffix")
        .and_then(Value::as_str)
        .unwrap_or_else(|| mime_suffix(mime));
    let size_bytes = payload
        .get("size_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let sha256 = payload.get("sha256").and_then(Value::as_str).unwrap_or("");
    Ok(json!({
        "mime_type": mime,
        "suffix": suffix,
        "width": width,
        "height": height,
        "size_bytes": size_bytes,
        "sha256": sha256,
    }))
}

fn asset_str(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(other) => other.to_string(),
    }
}

fn asset_i64(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Number(n)) => n
            .as_i64()
            .or_else(|| n.as_f64().map(|f| f as i64))
            .unwrap_or(0),
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    }
}

/// Build the canonical searchable textual surrogate for one image.
pub fn proxy_text(document_name: &str, asset: &Value) -> String {
    let page = asset_i64(asset.get("page"));
    let kind_raw = asset_str(asset.get("kind"));
    let kind = if kind_raw.is_empty() {
        "image"
    } else {
        kind_raw.as_str()
    };
    let heading = if page != 0 {
        format!("Visual evidence: {kind} on page {page}")
    } else {
        format!("Visual evidence: {kind}")
    };
    let caption = py_trim(&asset_str(asset.get("caption"))).to_owned();
    let ocr_text = py_trim(&asset_str(asset.get("ocr_text"))).to_owned();
    let description = py_trim(&asset_str(asset.get("description"))).to_owned();
    let fields = [
        heading,
        format!("Document: {document_name}"),
        format!("Caption: {caption}"),
        format!("OCR text: {ocr_text}"),
        format!("Visual description: {description}"),
    ];
    let joined: Vec<&str> = fields
        .iter()
        .map(String::as_str)
        .filter(|f| !f.ends_with(": "))
        .collect();
    py_trim(&joined.join("\n")).to_owned()
}

/// RPC: `knowledge_proxy_text`
pub fn op_proxy_text(payload: &Value) -> StudioResult<Value> {
    let doc_name = payload
        .get("document_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let default_asset = json!({});
    let asset = payload.get("asset").unwrap_or(&default_asset);
    Ok(Value::String(proxy_text(doc_name, asset)))
}

fn rect_area(r: &[f64; 4]) -> f64 {
    let w = r[2] - r[0];
    let h = r[3] - r[1];
    if w > 0.0 && h > 0.0 {
        w * h
    } else {
        0.0
    }
}

fn rect_intersect_area(a: &[f64; 4], b: &[f64; 4]) -> f64 {
    let x0 = a[0].max(b[0]);
    let y0 = a[1].max(b[1]);
    let x1 = a[2].min(b[2]);
    let y1 = a[3].min(b[3]);
    rect_area(&[x0, y0, x1, y1])
}

fn parse_rects(v: Option<&Value>) -> Vec<[f64; 4]> {
    let Some(arr) = v.and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(coords) = item.as_array() {
            if coords.len() == 4 {
                if let (Some(x0), Some(y0), Some(x1), Some(y1)) = (
                    coords[0].as_f64(),
                    coords[1].as_f64(),
                    coords[2].as_f64(),
                    coords[3].as_f64(),
                ) {
                    out.push([x0, y0, x1, y1]);
                }
            }
        }
    }
    out
}

/// RPC: `knowledge_pdf_check_embedded_rects`
pub fn op_pdf_check_embedded_rects(payload: &Value) -> StudioResult<Value> {
    let image_rects = parse_rects(payload.get("image_rects"));
    let captioned_boxes = parse_rects(payload.get("captioned_boxes"));
    let covered = image_rects.iter().any(|rect| {
        let area = rect_area(rect);
        area > 0.0
            && captioned_boxes
                .iter()
                .any(|box_r| rect_intersect_area(rect, box_r) >= area * 0.8)
    });
    Ok(Value::Bool(covered))
}

/// RPC: `knowledge_filter_ooxml_media_names`
pub fn op_filter_ooxml_media_names(payload: &Value) -> StudioResult<Value> {
    let names = payload
        .get("names")
        .and_then(Value::as_array)
        .ok_or_else(|| StudioError::type_error("missing array field 'names'"))?;
    let mut matched = Vec::new();
    for (index, item) in names.iter().enumerate() {
        let Some(raw_name) = item.as_str() else {
            continue;
        };
        let norm = raw_name.replace('\\', "/");
        let trimmed = norm.trim_start_matches('/');
        if !ooxml_media_re().is_match(trimmed) {
            continue;
        }
        let ext = py_splitext_ext(trimmed);
        if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            continue;
        }
        let caption = trimmed.rsplit('/').next().unwrap_or(trimmed);
        matched.push(json!({
            "index": index,
            "name": trimmed,
            "caption": caption,
        }));
    }
    Ok(Value::Array(matched))
}

/// RPC: `knowledge_normalize_asset_record`
pub fn op_normalize_asset_record(payload: &Value) -> StudioResult<Value> {
    let mut out = payload
        .get("metadata")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let default_vals = serde_json::Map::new();
    let values = payload
        .get("values")
        .and_then(Value::as_object)
        .unwrap_or(&default_vals);
    let kind = {
        let s = asset_str(values.get("kind"));
        if s.is_empty() {
            "image".to_owned()
        } else {
            s
        }
    };
    let source = {
        let s = asset_str(values.get("source"));
        if s.is_empty() {
            "embedded".to_owned()
        } else {
            s
        }
    };
    let pages = match values.get("pages") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => Value::Array(Vec::new()),
    };
    let bbox = match values.get("bbox") {
        Some(Value::Array(a)) => Value::Array(a.clone()),
        _ => Value::Array(Vec::new()),
    };
    out.insert("kind".into(), Value::String(kind));
    out.insert("page".into(), json!(asset_i64(values.get("page"))));
    out.insert("pages".into(), pages);
    out.insert("bbox".into(), bbox);
    out.insert(
        "caption".into(),
        Value::String(asset_str(values.get("caption"))),
    );
    out.insert(
        "ocr_text".into(),
        Value::String(asset_str(values.get("ocr_text"))),
    );
    out.insert("description".into(), Value::String(String::new()));
    out.insert("source".into(), Value::String(source));
    Ok(Value::Object(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_detect_image_mime_all_formats() {
        assert_eq!(
            detect_image_mime_bytes(b"\x89PNG\r\n\x1a\n1234"),
            "image/png"
        );
        assert_eq!(detect_image_mime_bytes(b"\xff\xd8\xff\xe0"), "image/jpeg");
        assert_eq!(detect_image_mime_bytes(b"GIF89a..."), "image/gif");
        assert_eq!(
            detect_image_mime_bytes(b"RIFF\x00\x00\x00\x00WEBP"),
            "image/webp"
        );
        assert_eq!(detect_image_mime_bytes(b"BM123"), "image/bmp");
        assert_eq!(detect_image_mime_bytes(b"%PDF-1.7"), "");
    }

    #[test]
    fn test_proxy_text_omits_empty_fields() {
        let txt = proxy_text(
            "diagram.png",
            &json!({"kind": "image", "page": 0, "caption": "diagram.png", "ocr_text": "", "description": ""}),
        );
        assert_eq!(
            txt,
            "Visual evidence: image\nDocument: diagram.png\nCaption: diagram.png"
        );
    }

    #[test]
    fn test_pdf_rect_overlap() {
        let covered = op_pdf_check_embedded_rects(&json!({
            "image_rects": [[10.0, 10.0, 110.0, 110.0]],
            "captioned_boxes": [[10.0, 10.0, 105.0, 105.0]],
        }))
        .unwrap();
        assert_eq!(covered, Value::Bool(true));
    }
}
