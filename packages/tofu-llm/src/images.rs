//! Pure-Rust request-body image projection, validation planning, magic-byte
//! MIME sniffing, local-file data-URI resolution, and Claude dimension/budget
//! calculation (`lib/llm/body/_images.py`).

use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine;
use serde_json::{json, Map, Value};

pub const CLAUDE_STANDARD_IMAGE_MAX_PX: i64 = 1568;
pub const CLAUDE_HIGH_RES_IMAGE_MAX_PX: i64 = 2000;
pub const CLAUDE_IMAGE_MAX_BASE64_BYTES: i64 = 5 * 1024 * 1024;
const CLAUDE_LINES: &[&str] = &["opus", "sonnet", "haiku", "fable", "mythos"];
const MIN_IMAGE_BYTES: usize = 32;

pub fn sniff_image_mime(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"\x89PNG") {
        Some("image/png")
    } else if head.starts_with(&[0xff, 0xd8]) {
        Some("image/jpeg")
    } else if head.starts_with(b"GIF8") {
        Some("image/gif")
    } else if head.len() >= 12 && &head[0..4] == b"RIFF" && &head[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn ext_mime_fallback(filename: &str) -> &'static str {
    let ext = Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| format!(".{}", s.to_ascii_lowercase()))
        .unwrap_or_default();
    match ext.as_str() {
        ".png" => "image/png",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".gif" => "image/gif",
        ".webp" => "image/webp",
        ".bmp" => "image/bmp",
        _ => "image/png",
    }
}

fn is_claude_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("claude") || m.contains("anthropic") || m.contains("fable")
}

fn claude_line_version(model: &str, line: &str) -> Option<(i64, i64)> {
    if !is_claude_model(model) {
        return None;
    }
    let m = model.to_ascii_lowercase();
    let needle = line.to_ascii_lowercase();
    if needle.is_empty() {
        return None;
    }
    let bytes = m.as_bytes();
    let mut start = 0;
    while let Some(pos) = m[start..].find(&needle) {
        let mut idx = start + pos + needle.len();
        if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
            idx += 1;
        }
        let d1_start = idx;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            idx += 1;
        }
        let d1_len = idx - d1_start;
        if (1..=2).contains(&d1_len) {
            let major: i64 = m[d1_start..idx].parse().ok()?;
            let mut minor: i64 = 0;
            if idx < bytes.len() && matches!(bytes[idx], b'-' | b'_' | b'.') {
                let d2_start = idx + 1;
                let mut j = d2_start;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let d2_len = j - d2_start;
                if (1..=2).contains(&d2_len) {
                    minor = m[d2_start..j].parse().unwrap_or(0);
                }
            }
            return Some((major, minor));
        }
        start = start + pos + 1;
    }
    None
}

pub fn images_claude_max_px(model: &str) -> Value {
    let mut max_px = CLAUDE_STANDARD_IMAGE_MAX_PX;
    for line in CLAUDE_LINES {
        if let Some(ver) = claude_line_version(model, line) {
            if ver >= (4, 7) {
                max_px = CLAUDE_HIGH_RES_IMAGE_MAX_PX;
                break;
            }
        }
    }
    json!({
        "max_px": max_px,
        "is_claude": is_claude_model(model),
        "max_base64_bytes": CLAUDE_IMAGE_MAX_BASE64_BYTES,
    })
}

pub fn images_next_downscale_edge(
    width: i64,
    height: i64,
    max_px: i64,
    long_edge: Option<i64>,
    encoded_bytes: Option<i64>,
    max_base64_bytes: i64,
) -> Value {
    let long_side = width.max(height).max(1);
    let cur_edge = long_edge.unwrap_or_else(|| long_side.min(max_px)).max(1);
    if let Some(enc) = encoded_bytes {
        let done = enc <= max_base64_bytes || cur_edge <= 1;
        let next_edge = if done {
            cur_edge
        } else {
            let ratio = (max_base64_bytes.max(1) as f64) / (enc.max(1) as f64);
            let scale = (0.95 * ratio.sqrt()).min(0.9);
            ((cur_edge as f64 * scale) as i64).max(1)
        };
        let next_w = ((width * next_edge) / long_side).max(1);
        let next_h = ((height * next_edge) / long_side).max(1);
        json!({
            "done": done,
            "long_edge": next_edge,
            "size": [next_w, next_h],
        })
    } else {
        let target_w = ((width * cur_edge) / long_side).max(1);
        let target_h = ((height * cur_edge) / long_side).max(1);
        json!({
            "done": false,
            "long_edge": cur_edge,
            "size": [target_w, target_h],
        })
    }
}

pub fn images_project_for_text_model(messages: &[Value], fallback_from: &str) -> Value {
    let mut out = messages.to_vec();
    let mut total_images: usize = 0;

    for msg in &mut out {
        let Some(msg_obj) = msg.as_object_mut() else {
            continue;
        };
        let Some(content) = msg_obj.get("content").and_then(Value::as_array) else {
            continue;
        };
        let image_count = content
            .iter()
            .filter(|b| {
                b.as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(Value::as_str)
                    == Some("image_url")
            })
            .count();
        if image_count == 0 {
            continue;
        }
        total_images += image_count;
        let prefix = if !fallback_from.is_empty() {
            format!(
                "[Vision fallback projection: {image_count} image(s) in this message cannot be sent to the text-only fallback model. "
            )
        } else {
            format!(
                "[Text-only image projection: {image_count} image(s) in this message cannot be sent to the selected text-only model. "
            )
        };
        let notice = format!(
            "{prefix}The original conversation still retains the image data. Treat the pixels as unseen; rely only on adjacent captions or image references, tool results, and prior assistant descriptions.]"
        );
        let marker = json!({"type": "text", "text": notice});

        let has_spans = msg_obj
            .get("_contextLineageSpans")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        let mut positions: HashMap<usize, usize> = HashMap::new();
        let mut projected: Vec<Value> = Vec::with_capacity(content.len());
        let mut marker_inserted = false;

        for (part, block) in content.iter().enumerate() {
            let is_img = block
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("image_url");
            if is_img {
                if !marker_inserted {
                    projected.push(marker.clone());
                    marker_inserted = true;
                }
                continue;
            }
            if has_spans {
                positions.insert(part, projected.len());
            }
            projected.push(block.clone());
        }

        if has_spans {
            if let Some(spans) = msg_obj
                .get_mut("_contextLineageSpans")
                .and_then(Value::as_array_mut)
            {
                for span in spans.iter_mut() {
                    if let Some(sobj) = span.as_object_mut() {
                        let old_part = sobj.get("part").and_then(Value::as_u64).map(|v| v as usize);
                        match old_part.and_then(|p| positions.get(&p).copied()) {
                            Some(new_pos) => {
                                sobj.insert("part".to_owned(), json!(new_pos));
                            }
                            None => {
                                sobj.insert("spanHash".to_owned(), Value::String(String::new()));
                            }
                        }
                    }
                }
            }
        }

        if projected.len() == 1
            && projected[0]
                .as_object()
                .and_then(|o| o.get("type"))
                .and_then(Value::as_str)
                == Some("text")
        {
            let txt = projected[0]
                .as_object()
                .and_then(|o| o.get("text"))
                .cloned()
                .unwrap_or_else(|| Value::String(String::new()));
            msg_obj.insert("content".to_owned(), txt);
        } else {
            msg_obj.insert("content".to_owned(), Value::Array(projected));
        }
    }

    json!({
        "total_images": total_images,
        "messages": out,
    })
}

fn with_image_url(block: &Map<String, Value>, url: String) -> Value {
    let mut next = block.clone();
    let mut img = block
        .get("image_url")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    img.insert("url".to_owned(), Value::String(url));
    next.insert("image_url".to_owned(), Value::Object(img));
    Value::Object(next)
}

fn decode_b64_sample(b64_data: &str) -> Result<Vec<u8>, String> {
    let slice: String = b64_data
        .chars()
        .take(1364)
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    if slice.is_empty() {
        return Err("Empty base64 sample".to_owned());
    }
    let rem = slice.len() % 4;
    let padded = if rem == 0 {
        slice
    } else if rem == 1 {
        return Err("Invalid base64 length".to_owned());
    } else {
        format!("{slice}{}", "=".repeat(4 - rem))
    };
    BASE64_STANDARD
        .decode(padded.as_bytes())
        .map_err(|e| format!("Invalid base64: {e}"))
}

fn extract_basename(path: &str) -> String {
    path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned()
}

pub fn images_validate_blocks_plan(messages: &[Value]) -> Value {
    let mut out_messages = messages.to_vec();
    let mut changed_indices: Vec<usize> = Vec::new();
    let mut fetch_directives: Vec<Value> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let mut dropped: usize = 0;

    for (msg_idx, msg) in messages.iter().enumerate() {
        let Some(msg_obj) = msg.as_object() else {
            continue;
        };
        let Some(content) = msg_obj.get("content").and_then(Value::as_array) else {
            continue;
        };

        let mut new_blocks: Vec<Value> = Vec::with_capacity(content.len());
        let mut msg_changed = false;

        for (block_idx, block) in content.iter().enumerate() {
            let Some(block_obj) = block.as_object() else {
                new_blocks.push(block.clone());
                continue;
            };
            if block_obj.get("type").and_then(Value::as_str) != Some("image_url") {
                new_blocks.push(block.clone());
                continue;
            }
            let url = block_obj
                .get("image_url")
                .and_then(Value::as_object)
                .and_then(|iu| iu.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("");

            if let Some(media_ref) = url.strip_prefix("tofu-media:") {
                fetch_directives.push(json!({
                    "kind": "tofu_media",
                    "msg_index": msg_idx,
                    "block_index": block_idx,
                    "media_ref": media_ref,
                    "url": url,
                }));
                new_blocks.push(block.clone());
                continue;
            }

            if let Some(local_idx) = url.find("/api/images/") {
                let tail = &url[local_idx + "/api/images/".len()..];
                let clean = tail
                    .split('?')
                    .next()
                    .unwrap_or(tail)
                    .split('#')
                    .next()
                    .unwrap_or(tail);
                let filename = extract_basename(clean);
                fetch_directives.push(json!({
                    "kind": "local_file",
                    "msg_index": msg_idx,
                    "block_index": block_idx,
                    "filename": filename,
                    "url": url,
                }));
                new_blocks.push(block.clone());
                continue;
            }

            if url.starts_with("http://") || url.starts_with("https://") {
                new_blocks.push(block.clone());
                continue;
            }

            if url.starts_with("data:") {
                let mut err_reason: Option<String> = None;
                let mut replaced_block: Option<Value> = None;
                match url.split_once(',') {
                    None => {
                        err_reason = Some("Missing base64 data after comma".to_owned());
                    }
                    Some((_, "")) => {
                        err_reason = Some("Missing base64 data after comma".to_owned());
                    }
                    Some((header, b64_data)) => {
                        if b64_data.len() < 50 {
                            err_reason =
                                Some(format!("Base64 data too short ({} chars)", b64_data.len()));
                        } else {
                            match decode_b64_sample(b64_data) {
                                Err(e) => {
                                    err_reason = Some(e);
                                }
                                Ok(sample) => {
                                    if sample.len() < MIN_IMAGE_BYTES {
                                        err_reason = Some(format!(
                                            "Decoded image too small ({} bytes)",
                                            sample.len()
                                        ));
                                    } else {
                                        match sniff_image_mime(&sample) {
                                            None => {
                                                let magic_hex =
                                                    hex::encode(&sample[..sample.len().min(4)]);
                                                err_reason = Some(format!(
                                                    "Unrecognized image format (magic: {magic_hex})"
                                                ));
                                            }
                                            Some(true_mime) => {
                                                let after_data = &header["data:".len()..];
                                                let declared_raw =
                                                    after_data.split(';').next().unwrap_or("");
                                                let declared_mime =
                                                    declared_raw.trim().to_ascii_lowercase();
                                                if declared_mime != true_mime {
                                                    let suffix = if !declared_mime.is_empty() {
                                                        let skip =
                                                            "data:".len() + declared_mime.len();
                                                        header.get(skip..).unwrap_or(";base64")
                                                    } else {
                                                        ";base64"
                                                    };
                                                    let fixed_url = format!(
                                                        "data:{true_mime}{suffix},{b64_data}"
                                                    );
                                                    replaced_block =
                                                        Some(with_image_url(block_obj, fixed_url));
                                                    let disp_decl = if declared_mime.is_empty() {
                                                        "(none)"
                                                    } else {
                                                        declared_mime.as_str()
                                                    };
                                                    warnings.push(format!(
                                                        "[ImageValidation] Corrected mislabeled image media type {disp_decl:?} → {true_mime:?} (bytes sniffed as {true_mime}) to satisfy strict validators (Anthropic Messages API)"
                                                    ));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(err) = err_reason {
                    dropped += 1;
                    msg_changed = true;
                    warnings.push(format!(
                        "[ImageValidation] Dropping invalid base64 image: {err} (data_len={})",
                        url.chars().count()
                    ));
                    new_blocks.push(json!({
                        "type": "text",
                        "text": "[Image removed — invalid or corrupted image data]",
                    }));
                } else if let Some(rb) = replaced_block {
                    msg_changed = true;
                    new_blocks.push(rb);
                } else {
                    new_blocks.push(block.clone());
                }
                continue;
            }

            if !url.is_empty() {
                dropped += 1;
                msg_changed = true;
                let preview: String = url.chars().take(100).collect();
                warnings.push(format!(
                    "[ImageValidation] Dropping unresolvable image URL: {preview}"
                ));
                new_blocks.push(json!({
                    "type": "text",
                    "text": "[Image removed — unresolvable image URL]",
                }));
            } else {
                dropped += 1;
                msg_changed = true;
                new_blocks.push(json!({
                    "type": "text",
                    "text": "[Image removed — empty image URL]",
                }));
            }
        }

        if msg_changed {
            changed_indices.push(msg_idx);
            let mut updated_msg = msg_obj.clone();
            updated_msg.insert("content".to_owned(), Value::Array(new_blocks));
            out_messages[msg_idx] = Value::Object(updated_msg);
        }
    }

    json!({
        "changed": !changed_indices.is_empty(),
        "messages": out_messages,
        "changed_indices": changed_indices,
        "fetch_directives": fetch_directives,
        "dropped": dropped,
        "warnings": warnings,
    })
}

pub fn images_resolve_local_file(
    raw_b64: Option<&str>,
    path: Option<&str>,
    filename: &str,
    max_bytes: usize,
    allow_ext_fallback: bool,
) -> Value {
    let raw: Vec<u8> = if let Some(b64) = raw_b64 {
        match BASE64_STANDARD.decode(b64) {
            Ok(b) => b,
            Err(e) => {
                return json!({
                    "ok": false,
                    "error_kind": "read_error",
                    "error": format!("invalid base64 payload: {e}"),
                });
            }
        }
    } else if let Some(file_path) = path {
        let mut fh = match File::open(file_path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return json!({
                    "ok": false,
                    "error_kind": "not_found",
                    "error": e.to_string(),
                });
            }
            Err(e) => {
                return json!({
                    "ok": false,
                    "error_kind": "read_error",
                    "error": e.to_string(),
                });
            }
        };
        let mut buf = Vec::new();
        let limit = (max_bytes as u64).saturating_add(1);
        if let Err(e) = fh.by_ref().take(limit).read_to_end(&mut buf) {
            return json!({
                "ok": false,
                "error_kind": "read_error",
                "error": e.to_string(),
            });
        }
        buf
    } else {
        return json!({
            "ok": false,
            "error_kind": "read_error",
            "error": "missing raw_b64 or path",
        });
    };

    if max_bytes > 0 && raw.len() > max_bytes {
        return json!({
            "ok": false,
            "error_kind": "exceeds_budget",
            "error": "local image exceeds the byte budget",
        });
    }

    let mime = match sniff_image_mime(&raw) {
        Some(m) => m,
        None if allow_ext_fallback => ext_mime_fallback(filename),
        None => {
            return json!({
                "ok": false,
                "error_kind": "invalid_mime",
                "error": "invalid bounded image source",
            });
        }
    };

    let b64 = BASE64_STANDARD.encode(&raw);
    let data_uri = format!("data:{mime};base64,{b64}");
    json!({
        "ok": true,
        "mime": mime,
        "byte_len": raw.len(),
        "data_uri": data_uri,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_claude_max_px_and_downscale() {
        assert_eq!(images_claude_max_px("claude-opus-4-7")["max_px"], 2000);
        assert_eq!(images_claude_max_px("claude-sonnet-4-6")["max_px"], 1568);
        let init = images_next_downscale_edge(4000, 2000, 2000, None, None, 5_000_000);
        assert_eq!(init["size"], json!([2000, 1000]));
        let shrunk =
            images_next_downscale_edge(4000, 2000, 2000, Some(2000), Some(8_000_000), 5_000_000);
        assert_eq!(shrunk["done"], false);
        assert!(shrunk["long_edge"].as_i64().unwrap() < 2000);
    }

    #[test]
    fn test_project_for_text_model_remaps_spans() {
        let msgs = vec![json!({
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": "https://x/1.png"}},
                {"type": "image_url", "image_url": {"url": "https://x/2.png"}},
                {"type": "text", "text": "caption"}
            ],
            "_contextLineageSpans": [
                {"part": 0, "spanHash": "img_hash"},
                {"part": 2, "spanHash": "cap_hash"}
            ]
        })];
        let res = images_project_for_text_model(&msgs, "gpt-5-vision");
        assert_eq!(res["total_images"], 2);
        let m0 = &res["messages"][0];
        assert_eq!(m0["content"].as_array().unwrap().len(), 2);
        assert_eq!(m0["_contextLineageSpans"][0]["spanHash"], "");
        assert_eq!(m0["_contextLineageSpans"][1]["part"], 1);
    }

    #[test]
    fn test_validate_blocks_plan_mislabeled_mime() {
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.resize(64, 0u8);
        let b64 = BASE64_STANDARD.encode(&png);
        let msgs = vec![json!({
            "role": "user",
            "content": [
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}},
                {"type": "image_url", "image_url": {"url": "/api/images/pic.png?v=1"}},
                {"type": "image_url", "image_url": {"url": "tofu-media:abc"}},
                {"type": "image_url", "image_url": {"url": ""}}
            ]
        })];
        let plan = images_validate_blocks_plan(&msgs);
        assert_eq!(plan["changed"], true);
        assert_eq!(plan["dropped"], 1);
        assert_eq!(plan["fetch_directives"].as_array().unwrap().len(), 2);
        let fixed_url = plan["messages"][0]["content"][0]["image_url"]["url"]
            .as_str()
            .unwrap();
        assert!(fixed_url.starts_with("data:image/png;base64,"));
        assert_eq!(
            plan["messages"][0]["content"][3]["text"],
            "[Image removed — empty image URL]"
        );
    }
}
