//! Native read-only visual inspection tools (`inspect_image`, `inspect_video`)
//! that return structured facts AND stage verified PNG/JPEG bytes onto
//! `ProductionToolPort::pending_tool_images` so the session injects them as a
//! vision-provider-compatible meta user message on the very next model round.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tofu_contracts::image_attachments::ImageReference;
use tofu_media_studio::motion::cinema::{
    cadence::{analyze_frames_cadence, decode_video_frames, load_frame_sequence},
    image_ops::{
        compose_grid, draw_label, draw_line, encode_jpeg_bytes, resize_rgb,
        transform_for_inspection, RgbF32,
    },
    resolve_binary,
};

use super::fs_ops::resolve_confined_path;
use crate::engine::types::MessageImage;

/// Wrap verified PNG/JPEG bytes produced by a workspace inspection tool into an
/// ephemeral tool `MessageImage::Verified` carrying a valid `ImageReference`
/// (so it survives both `provider_wire::prepare` and context-ledger
/// serialization, and passes through `OwnedAttachmentProvider` without querying
/// Knowledge storage).
pub fn build_verified_tool_image(mime: &'static str, bytes: Vec<u8>) -> MessageImage {
    let digest = hex::encode(Sha256::digest(&bytes));
    let attachment_id = format!("tool_img_{}", &digest[..16]);
    let reference = ImageReference::from_projection(&json!({
        "kind": "image",
        "attachmentId": attachment_id,
        "imageDigest": digest,
    }))
    .expect("tool-generated image reference matches contract format");
    MessageImage::verified_ephemeral_tool(reference, mime, bytes)
}

/// Normalize a vision-supported image MIME type into its canonical static slice.
pub(crate) fn canonical_vision_image_mime(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "image/png" | "png" => Some("image/png"),
        "image/jpeg" | "image/jpg" | "jpeg" | "jpg" => Some("image/jpeg"),
        "image/webp" | "webp" => Some("image/webp"),
        "image/gif" | "gif" => Some("image/gif"),
        _ => None,
    }
}

/// Decode base64 image bytes of any size into a verified [`MessageImage`] for
/// staging into `ProductionToolPort::stage_tool_image`.
pub(crate) fn decode_staged_image(mime: &str, base64_data: &str) -> Option<(MessageImage, usize)> {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    let static_mime = canonical_vision_image_mime(mime)?;
    let trimmed = base64_data.trim();
    if trimmed.is_empty() {
        return None;
    }
    let decoded = STANDARD.decode(trimmed).or_else(|_| {
        let compact: String = trimmed
            .chars()
            .filter(|c| !c.is_ascii_whitespace())
            .collect();
        STANDARD.decode(compact)
    });
    let bytes = decoded.ok().filter(|b| !b.is_empty())?;
    let byte_len = bytes.len();
    Some((build_verified_tool_image(static_mime, bytes), byte_len))
}

/// Decode a `data:<mime>;base64,<payload>` URL (or raw base64 payload with a
/// fallback format hint such as `"png"`/`"jpeg"`/`"webp"`) into a verified
/// [`MessageImage`].
pub(crate) fn decode_data_url_image(
    data_url: &str,
    fallback_format: &str,
) -> Option<(MessageImage, &'static str, usize)> {
    let trimmed = data_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (mime_hint, b64) = if let Some(rest) = trimmed
        .strip_prefix("data:")
        .or_else(|| trimmed.strip_prefix("DATA:"))
    {
        let (meta, payload) = rest.split_once(',')?;
        let mime = meta.split(';').next().unwrap_or(fallback_format).trim();
        (mime, payload)
    } else {
        (fallback_format, trimmed)
    };
    let static_mime = canonical_vision_image_mime(mime_hint)
        .or_else(|| canonical_vision_image_mime(fallback_format))?;
    let (image, byte_len) = decode_staged_image(static_mime, b64)?;
    Some((image, static_mime, byte_len))
}

fn resolve_read_path(
    workspace: &Path,
    extra_roots: &[PathBuf],
    read_only_roots: &[PathBuf],
    raw: &str,
) -> Result<PathBuf, String> {
    if let Ok(p) = resolve_confined_path(workspace, raw) {
        if p.exists() {
            return Ok(p);
        }
    }
    for root in extra_roots.iter().chain(read_only_roots.iter()) {
        if let Ok(p) = resolve_confined_path(root, raw) {
            if p.exists() {
                return Ok(p);
            }
        }
    }
    // Fall back to workspace confinement error if missing
    resolve_confined_path(workspace, raw)
}

/// Inspect a local workspace image (PNG/JPEG/WebP), optionally applying crop,
/// zoom, rotation, coordinate grid, and horizontal anchor line overlay, and
/// returning `(json_output, verified_png_message_image, caption)`.
pub fn run_inspect_image(
    workspace: &Path,
    extra_roots: &[PathBuf],
    read_only_roots: &[PathBuf],
    args: &Value,
) -> Result<(String, MessageImage, String), String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "inspect_image requires a non-empty 'path'".to_string())?;
    let path = resolve_read_path(workspace, extra_roots, read_only_roots, raw_path)?;
    if !path.is_file() {
        return Err(format!("image file not found: {}", path.display()));
    }

    let crop: Option<[f64; 4]> = args
        .get("crop")
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let zoom = args.get("zoom").and_then(Value::as_f64);
    let rotate_deg = args.get("rotate_deg").and_then(Value::as_i64);
    let grid = args.get("grid").and_then(Value::as_bool).unwrap_or(false);
    let anchor_y = args.get("anchor_y").and_then(Value::as_f64);

    let (png_bytes, mut meta) =
        transform_for_inspection(&path, crop, zoom, rotate_deg, grid, anchor_y)
            .map_err(|e| format!("inspect_image failed: {e}"))?;

    if let Some(obj) = meta.as_object_mut() {
        obj.insert("ok".into(), json!(true));
        obj.insert("path".into(), json!(raw_path));
        obj.insert("attached_for_vision".into(), json!(true));
    }

    let img = build_verified_tool_image("image/png", png_bytes);
    let caption = format!(
        "inspect_image({raw_path}) {}x{}{}{}",
        meta["output_width"],
        meta["output_height"],
        if grid { " [grid]" } else { "" },
        anchor_y
            .map(|y| format!(" [anchor_y={:.1}%]", y * 100.0))
            .unwrap_or_default()
    );
    Ok((meta.to_string(), img, caption))
}

/// Inspect a local workspace video (MP4/MOV/WebM) or frame directory by sampling
/// evenly spaced frames into an annotated 4-column JPEG contact sheet + cadence
/// summary, and staging the sheet into the vision loop.
pub fn run_inspect_video(
    workspace: &Path,
    extra_roots: &[PathBuf],
    read_only_roots: &[PathBuf],
    args: &Value,
) -> Result<(String, MessageImage, String), String> {
    let raw_path = args
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "inspect_video requires a non-empty 'path'".to_string())?;
    let path = resolve_read_path(workspace, extra_roots, read_only_roots, raw_path)?;
    if !path.exists() {
        return Err(format!(
            "video or frames path not found: {}",
            path.display()
        ));
    }

    let max_tiles = args
        .get("samples")
        .or_else(|| args.get("frames"))
        .and_then(Value::as_u64)
        .unwrap_or(8)
        .clamp(1, 24) as usize;
    let fps = args.get("fps").and_then(Value::as_f64).unwrap_or(24.0);
    let anchor_y = args.get("anchor_y").and_then(Value::as_f64);

    let decoded: Vec<RgbF32> = if path.is_dir() {
        load_frame_sequence(&path).map_err(|e| format!("failed to load frame directory: {e}"))?
    } else {
        let ffmpeg = resolve_binary(
            args.get("ffmpeg_path").and_then(Value::as_str),
            "TOFU_FFMPEG_PATH",
            "ffmpeg",
        )
        .ok_or_else(|| {
            "ffmpeg binary not found on PATH or TOFU_FFMPEG_PATH; cannot decode video file"
                .to_string()
        })?;
        decode_video_frames(&ffmpeg, &path, Some((480, 270)))
            .map_err(|e| format!("ffmpeg decode failed: {e}"))?
    };

    if decoded.is_empty() {
        return Err(format!("no readable frames found in '{}'", path.display()));
    }

    let cadence = analyze_frames_cadence(&decoded);
    let total = decoded.len();
    let start_frame = args
        .get("start_s")
        .and_then(Value::as_f64)
        .map(|s| ((s.max(0.0) * fps).round() as usize).min(total - 1))
        .unwrap_or(0);
    let end_frame = args
        .get("end_s")
        .and_then(Value::as_f64)
        .map(|s| ((s.max(0.0) * fps).round() as usize).clamp(start_frame + 1, total))
        .unwrap_or(total);
    let span = (end_frame - start_frame).max(1);
    let tile_count = max_tiles.min(span);

    let tile_w = 384usize;
    let src_w = decoded[0].width.max(1);
    let src_h = decoded[0].height.max(1);
    let tile_h = ((tile_w as f64 * src_h as f64 / src_w as f64).round() as usize).max(96);

    let mut tiles = Vec::with_capacity(tile_count);
    let mut sampled_indices = Vec::with_capacity(tile_count);
    for k in 0..tile_count {
        let offset = if tile_count == 1 {
            0
        } else {
            (k * (span - 1)) / (tile_count - 1)
        };
        let fi = (start_frame + offset).min(total - 1);
        sampled_indices.push(fi);
        let mut tile = resize_rgb(&decoded[fi], tile_w, tile_h);
        if let Some(ay) = anchor_y.filter(|v| v.is_finite() && (0.0..=1.0).contains(v)) {
            let y = (ay * tile_h as f64).round() as i32;
            draw_line(&mut tile, 0, y, tile_w as i32 - 1, y, [1.0, 0.92, 0.0], 2);
        }
        let t_s = fi as f64 / fps.max(1.0);
        draw_label(
            &mut tile,
            6,
            6,
            &format!("f={fi:03} t={t_s:.2}s"),
            1,
            [1.0, 1.0, 1.0],
        );
        tiles.push(tile);
    }

    let cols = tile_count.min(4);
    let grid = compose_grid(&tiles, cols);
    let jpg_bytes =
        encode_jpeg_bytes(&grid, 86).map_err(|e| format!("failed to encode contact sheet: {e}"))?;
    let bytes_len = jpg_bytes.len();
    let img = build_verified_tool_image("image/jpeg", jpg_bytes);

    let meta = json!({
        "ok": true,
        "path": raw_path,
        "total_frames": total,
        "fps": fps,
        "duration_s": (total as f64 / fps.max(1.0) * 1000.0).round() / 1000.0,
        "sampled_frames": sampled_indices,
        "sheet_width": grid.width,
        "sheet_height": grid.height,
        "sheet_bytes": bytes_len,
        "cadence": cadence,
        "attached_for_vision": true,
    });
    let caption = format!(
        "inspect_video({raw_path}) {total}f ({tile_count}-tile sheet, cadence={:?})",
        cadence.status
    );
    Ok((meta.to_string(), img, caption))
}

/// Stage an existing workspace JPEG/PNG contact sheet generated by a cinema tool
/// (e.g. `lock_sheet.jpg`, `clip_sheet.jpg`, `lines_sheet.jpg`, `cut_sheet.jpg`)
/// into the vision inspection loop.
pub fn load_sheet_as_verified_image(path: &Path) -> Option<MessageImage> {
    let bytes = std::fs::read(path).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let mime = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "image/png",
    };
    Some(build_verified_tool_image(mime, bytes))
}

#[cfg(test)]
mod tests {
    use base64::{engine::general_purpose::STANDARD, Engine as _};

    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

    #[test]
    fn tool_image_helpers_tag_ephemeral_origin_while_default_verified_stays_retained() {
        let built = build_verified_tool_image("image/png", PNG.to_vec());
        assert!(built.is_ephemeral_tool());
        let expected_digest = hex::encode(Sha256::digest(PNG));
        assert_eq!(built.reference().digest(), expected_digest);
        assert_eq!(
            built.reference().attachment_id(),
            format!("tool_img_{}", &expected_digest[..16])
        );

        let b64 = STANDARD.encode(PNG);
        let (staged, staged_len) =
            decode_staged_image("image/png", &b64).expect("valid staged png");
        assert_eq!(staged_len, PNG.len());
        assert!(staged.is_ephemeral_tool());
        assert_eq!(staged, built);

        let (from_url, mime, url_len) =
            decode_data_url_image(&format!("data:image/png;base64,{b64}"), "png")
                .expect("valid data url");
        assert_eq!(mime, "image/png");
        assert_eq!(url_len, PNG.len());
        assert!(from_url.is_ephemeral_tool());
        assert_eq!(from_url, built);

        let retained = MessageImage::verified(built.reference().clone(), "image/png", PNG.to_vec());
        assert!(!retained.is_ephemeral_tool());
        assert_ne!(
            retained, built,
            "Retained and EphemeralTool origins must remain distinct under PartialEq"
        );
        assert_eq!(built.clone(), built);
    }
}
