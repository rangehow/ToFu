//! Stock-media request validation, Pexels response parsing, URL trust check,
//! and download header/metadata shaping.

use serde_json::{json, Map, Value};
use url::Url;

const PEXELS_PHOTO_SEARCH: &str = "https://api.pexels.com/v1/search";
const PEXELS_VIDEO_SEARCH: &str = "https://api.pexels.com/v1/videos/search";
const MAX_IMAGE_BYTES: i64 = 16 * 1024 * 1024;
const MAX_VIDEO_BYTES: i64 = 32 * 1024 * 1024;
const MAX_SEARCH_RESPONSE_BYTES: i64 = 2 * 1024 * 1024;
const ALLOWED_MEDIA_HOST_SUFFIXES: &[&str] = &[".pexels.com", ".pexelsusercontent.com"];

fn py_truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                i != 0
            } else if let Some(u) = n.as_u64() {
                u != 0
            } else if let Some(f) = n.as_f64() {
                f != 0.0
            } else {
                false
            }
        }
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".to_string(),
        Value::Bool(true) => "True".to_string(),
        Value::Bool(false) => "False".to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.clone(),
        Value::Array(_) | Value::Object(_) => serde_json::to_string(v).unwrap_or_default(),
    }
}

fn py_str_or_empty(v: Option<&Value>) -> String {
    match v {
        Some(val) if py_truthy(val) => py_str(val),
        _ => String::new(),
    }
}

fn py_int(v: Option<&Value>, default: i64) -> i64 {
    match v {
        Some(Value::Bool(b)) => i64::from(*b),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(u) = n.as_u64() {
                i64::try_from(u).unwrap_or(default)
            } else if let Some(f) = n.as_f64() {
                if f.is_finite() {
                    f.trunc() as i64
                } else {
                    default
                }
            } else {
                default
            }
        }
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(default),
        _ => default,
    }
}

fn payload_obj(payload: &Value) -> Result<&Map<String, Value>, String> {
    payload
        .as_object()
        .ok_or_else(|| "payload must be a JSON object".to_owned())
}

fn py_single_quote_repr(s: &str) -> String {
    if s.contains('\'') && !s.contains('"') {
        format!("\"{s}\"")
    } else {
        let escaped = s.replace('\\', "\\\\").replace('\'', "\\'");
        format!("'{escaped}'")
    }
}

pub(super) fn dispatch(op: &str, payload: &Value) -> Result<Value, String> {
    match op {
        "production.stock_media.prepare_search" => op_prepare_search(payload),
        "production.stock_media.trusted_media_url" => op_trusted_media_url(payload),
        "production.stock_media.parse_search" => op_parse_search(payload),
        "production.stock_media.validate_download_headers" => op_validate_download_headers(payload),
        _ => Err(format!("unknown production op: {op}")),
    }
}

fn trusted_media_url(raw: &str) -> Result<String, String> {
    let url = raw.trim();
    let parsed = Url::parse(url)
        .map_err(|_| "stock provider returned an untrusted media URL".to_owned())?;
    let host = parsed.host_str().unwrap_or_default().to_ascii_lowercase();
    let trusted = parsed.scheme() == "https"
        && !host.is_empty()
        && ALLOWED_MEDIA_HOST_SUFFIXES
            .iter()
            .any(|suffix| host == suffix[1..] || host.ends_with(suffix));
    if !trusted {
        return Err("stock provider returned an untrusted media URL".to_owned());
    }
    Ok(url.to_string())
}

fn op_trusted_media_url(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let url = py_str_or_empty(obj.get("url"));
    Ok(Value::String(trusted_media_url(&url)?))
}

fn op_prepare_search(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let has_key = obj.get("has_key").and_then(Value::as_bool).unwrap_or(false);
    if !has_key {
        return Ok(json!({"ok": false, "reason": "PEXELS_API_KEY is not configured"}));
    }
    let req = obj.get("request").and_then(Value::as_object);
    let raw_kind = py_str_or_empty(req.and_then(|r| r.get("kind")));
    let kind = if raw_kind.is_empty() {
        "image".to_string()
    } else {
        raw_kind.trim().to_lowercase()
    };
    let query = py_str_or_empty(req.and_then(|r| r.get("query")))
        .trim()
        .to_string();
    if query.is_empty() {
        return Ok(json!({"ok": false, "reason": "stock media query is empty"}));
    }
    if kind == "webpage" {
        return Ok(json!({
            "ok": false,
            "reason": "webpage capture requires a browser-capture adapter",
        }));
    }
    let orientation = obj
        .get("orientation")
        .and_then(Value::as_str)
        .unwrap_or("portrait");
    let search_kind = if matches!(kind.as_str(), "video" | "gif") {
        "video"
    } else {
        "image"
    };
    let (endpoint, maximum, expected_prefix) = if search_kind == "video" {
        (PEXELS_VIDEO_SEARCH, MAX_VIDEO_BYTES, "video/")
    } else {
        (PEXELS_PHOTO_SEARCH, MAX_IMAGE_BYTES, "image/")
    };
    Ok(json!({
        "ok": true,
        "endpoint": endpoint,
        "search_kind": search_kind,
        "requested_kind": kind,
        "query": query,
        "params": {
            "query": query,
            "orientation": orientation,
            "per_page": 3,
            "page": 1,
        },
        "maximum": maximum,
        "expected_prefix": expected_prefix,
    }))
}

fn select_video_file(video: &Map<String, Value>) -> String {
    let Some(files) = video.get("video_files").and_then(Value::as_array) else {
        return String::new();
    };
    let mut best: Option<((u8, i64), String)> = None;
    for item in files {
        let Some(map) = item.as_object() else {
            continue;
        };
        let ftype = py_str_or_empty(map.get("file_type")).to_lowercase();
        if ftype != "video/mp4" {
            continue;
        }
        let link = py_str_or_empty(map.get("link"));
        if link.is_empty() {
            continue;
        }
        let width = py_int(map.get("width"), 0);
        let score = (
            if (960..=1920).contains(&width) { 0 } else { 1 },
            (width - 1280).abs(),
        );
        if best
            .as_ref()
            .is_none_or(|(best_score, _)| score < *best_score)
        {
            best = Some((score, link));
        }
    }
    best.map(|(_, link)| link).unwrap_or_default()
}

fn op_parse_search(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let search_kind = obj
        .get("search_kind")
        .and_then(Value::as_str)
        .unwrap_or("image");
    let raw_len = py_int(obj.get("raw_len"), 0);
    if raw_len > MAX_SEARCH_RESPONSE_BYTES {
        return Err("Pexels search response exceeds 2 MiB".to_owned());
    }
    let raw_text = obj
        .get("raw_text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let parsed: Value = serde_json::from_str(raw_text).map_err(|e| e.to_string())?;

    if search_kind == "video" {
        let items = parsed
            .as_object()
            .and_then(|m| m.get("videos"))
            .and_then(Value::as_array);
        let chosen = items.and_then(|arr| {
            arr.iter().find_map(|v| {
                let map = v.as_object()?;
                let link = select_video_file(map);
                if link.is_empty() {
                    None
                } else {
                    Some((map, link))
                }
            })
        });
        let Some((item, raw_url)) = chosen else {
            return Err("Pexels returned no usable MP4 result".to_owned());
        };
        let remote_url = trusted_media_url(&raw_url)?;
        let creator = item.get("user").and_then(Value::as_object);
        Ok(json!({
            "remote_url": remote_url,
            "page_url": py_str_or_empty(item.get("url")),
            "creator": py_str_or_empty(creator.and_then(|c| c.get("name"))),
            "creator_url": py_str_or_empty(creator.and_then(|c| c.get("url"))),
        }))
    } else {
        let items = parsed
            .as_object()
            .and_then(|m| m.get("photos"))
            .and_then(Value::as_array);
        let chosen = items.and_then(|arr| {
            arr.iter().find_map(|v| {
                let map = v.as_object()?;
                let src = map.get("src").and_then(Value::as_object)?;
                let large2x = src.get("large2x").filter(|val| py_truthy(val))?;
                Some((map, py_str_or_empty(Some(large2x))))
            })
        });
        let Some((item, raw_url)) = chosen else {
            return Err("Pexels returned no usable photo result".to_owned());
        };
        let remote_url = trusted_media_url(&raw_url)?;
        Ok(json!({
            "remote_url": remote_url,
            "page_url": py_str_or_empty(item.get("url")),
            "creator": py_str_or_empty(item.get("photographer")),
            "creator_url": py_str_or_empty(item.get("photographer_url")),
        }))
    }
}

fn op_validate_download_headers(payload: &Value) -> Result<Value, String> {
    let obj = payload_obj(payload)?;
    let raw_ct = py_str_or_empty(obj.get("content_type"));
    let content_type = raw_ct
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_lowercase();
    let expected_prefix = obj
        .get("expected_prefix")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !content_type.starts_with(expected_prefix) {
        return Err(format!(
            "stock media has unexpected content type {}",
            py_single_quote_repr(&content_type)
        ));
    }
    let maximum = py_int(obj.get("maximum"), 0);
    let declared = py_int(obj.get("content_length"), 0);
    if declared > maximum {
        return Err(format!("stock media exceeds {maximum} bytes"));
    }
    let search_kind = obj
        .get("search_kind")
        .and_then(Value::as_str)
        .unwrap_or("image");
    let suffix = if search_kind == "video" {
        ".mp4"
    } else {
        match content_type.as_str() {
            "image/png" => ".png",
            "image/webp" => ".webp",
            "image/avif" => ".avif",
            _ => ".jpg",
        }
    };
    Ok(json!({
        "ok": true,
        "suffix": suffix,
        "provider": "Pexels",
        "requested_kind": py_str_or_empty(obj.get("requested_kind")),
        "media_kind": search_kind,
        "query": py_str_or_empty(obj.get("query")),
        "page_url": py_str_or_empty(obj.get("page_url")),
        "creator": py_str_or_empty(obj.get("creator")),
        "creator_url": py_str_or_empty(obj.get("creator_url")),
        "provider_url": "https://www.pexels.com",
        "license_hint": "Pexels API terms",
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_hd_scoring_prefers_1280_in_band() {
        let raw = json!({
            "videos": [{
                "url": "https://www.pexels.com/video/1/",
                "user": {"name": "C", "url": "https://www.pexels.com/@c"},
                "video_files": [
                    {"file_type": "video/mp4", "width": 3840, "link": "https://videos.pexels.com/4k.mp4"},
                    {"file_type": "video/mp4", "width": 1280, "link": "https://videos.pexels.com/hd.mp4"}
                ]
            }]
        })
        .to_string();
        let res = dispatch(
            "production.stock_media.parse_search",
            &json!({"search_kind": "video", "raw_len": raw.len(), "raw_text": raw}),
        )
        .unwrap();
        assert_eq!(res["remote_url"], "https://videos.pexels.com/hd.mp4");
    }

    #[test]
    fn rejects_untrusted_host() {
        assert!(dispatch(
            "production.stock_media.trusted_media_url",
            &json!({"url": "https://evil.example/video.mp4"}),
        )
        .is_err());
    }
}
