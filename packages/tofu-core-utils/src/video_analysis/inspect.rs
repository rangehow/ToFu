//! On-demand read-only video/audio inspection: preflight validation, scratch
//! staging, probe/window planning, ffmpeg window-cut argv construction, text
//! rendering, and JPEG batch base64 assembly.

use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::video_analysis::config::{
    write_scratch_owner_file, AUDIO_EXTS, FRAME_LONG_SIDE_PX, VIDEO_EXTS,
};
use crate::video_analysis::frames::scale_filter;
use crate::video_analysis::{fmt_g, fmt_video_ts, json_as_i64_loose, round2};

const WINDOW_NEXT_ACTION: &str =
    "Pass start/end as seconds from the beginning of the file (e.g. start=90 \
     for 1:30) with 0 <= start < end; omit both to inspect the whole file.";

fn inspect_err(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
    retryable: bool,
) -> CoreUtilsError {
    CoreUtilsError::new("VideoInspectError", message)
        .with_code(code)
        .with_extra("next_action", Value::String(next_action.into()))
        .with_extra("retryable", Value::Bool(retryable))
}

fn invalid_window(message: impl Into<String>) -> CoreUtilsError {
    inspect_err("video_invalid_window", message, WINDOW_NEXT_ACTION, false)
}

fn parse_window_seconds(arg: Option<&Value>, name: &str) -> CoreUtilsResult<Option<f64>> {
    let Some(val) = arg else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let (inner, repr_str) = match val.as_object() {
        Some(obj) if obj.contains_key("v") && obj.contains_key("repr") => (
            obj.get("v").unwrap_or(&Value::Null),
            obj.get("repr").and_then(Value::as_str).unwrap_or(""),
        ),
        _ => (val, ""),
    };
    let display_repr = |fallback: &Value| -> String {
        if !repr_str.is_empty() {
            repr_str.to_string()
        } else {
            fallback.to_string()
        }
    };

    if inner.is_boolean() {
        return Err(invalid_window(format!(
            "{name} must be a number of seconds, got {}.",
            display_repr(inner)
        )));
    }
    if inner
        .as_object()
        .and_then(|o| o.get("__nonfinite__"))
        .and_then(Value::as_bool)
        == Some(true)
    {
        return Err(invalid_window(format!(
            "{name} must be a finite number of seconds >= 0, got {}.",
            display_repr(inner)
        )));
    }

    let seconds = if let Some(n) = inner.as_f64() {
        n
    } else if let Some(s) = inner.as_str() {
        let trimmed = s.trim();
        let lower = trimmed.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "nan"
                | "+nan"
                | "-nan"
                | "inf"
                | "+inf"
                | "-inf"
                | "infinity"
                | "+infinity"
                | "-infinity"
        ) {
            return Err(invalid_window(format!(
                "{name} must be a finite number of seconds >= 0, got {}.",
                display_repr(inner)
            )));
        }
        trimmed.parse::<f64>().map_err(|_| {
            invalid_window(format!(
                "{name} must be a number of seconds, got {}.",
                display_repr(inner)
            ))
        })?
    } else {
        return Err(invalid_window(format!(
            "{name} must be a number of seconds, got {}.",
            display_repr(inner)
        )));
    };

    if !seconds.is_finite() || seconds < 0.0 {
        return Err(invalid_window(format!(
            "{name} must be a finite number of seconds >= 0, got {}.",
            display_repr(inner)
        )));
    }
    Ok(Some(seconds))
}

fn span_text(start: f64, end: f64) -> String {
    format!(
        "{}\u{2013}{} ({start:.2}s\u{2013}{end:.2}s)",
        fmt_video_ts(start),
        fmt_video_ts(end)
    )
}

fn file_ext_lower(name: &str) -> String {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn claimed_media(name: &str, guessed_mime: &str) -> &'static str {
    let ext = file_ext_lower(name);
    if VIDEO_EXTS.contains(&ext.as_str()) || guessed_mime.starts_with("video/") {
        return "video";
    }
    if AUDIO_EXTS.contains(&ext.as_str()) || guessed_mime.starts_with("audio/") {
        return "audio";
    }
    ""
}

fn undecodable_error(name: &str, guessed_mime: &str) -> CoreUtilsError {
    match claimed_media(name, guessed_mime) {
        "video" => inspect_err(
            "video_unreadable",
            format!(
                "{name} could not be decoded as video (corrupt, truncated, or an \
                 unsupported codec)."
            ),
            "Verify the file is a complete video \u{2014} a failed download often saves \
             an HTML error page under a video name. Re-download or re-stage it, \
             then retry.",
            false,
        ),
        "audio" => inspect_err(
            "video_unreadable",
            format!(
                "{name} could not be decoded as audio (corrupt, truncated, or an \
                 unsupported codec)."
            ),
            "Verify the file is a complete audio file \u{2014} a failed download often \
             saves an HTML error page under an audio name. Re-download or \
             re-stage it, then retry.",
            false,
        ),
        _ => inspect_err(
            "video_not_a_video",
            format!(
                "{name} is not a video or audio file: no decodable video or audio stream \
                 with a duration."
            ),
            "Pass a video (mp4/mov/webm/mkv/avi\u{2026}) or audio file (mp3/m4a/wav/ogg/\
             flac\u{2026}). Use read_files for documents and inspect_image for still images.",
            false,
        ),
    }
}

fn probe_facts_line(probe: &serde_json::Map<String, Value>, duration: f64) -> String {
    let mut facts = vec![format!(
        "duration {duration:.2}s ({})",
        fmt_video_ts(duration)
    )];
    let codec = probe.get("codec").and_then(Value::as_str).unwrap_or("");
    if !codec.is_empty() {
        let width = json_as_i64_loose(probe.get("width"));
        let height = json_as_i64_loose(probe.get("height"));
        if width > 0 && height > 0 {
            facts.push(format!("{width}x{height}"));
        }
        let fps = probe.get("fps").and_then(Value::as_f64).unwrap_or(0.0);
        if fps > 0.0 {
            facts.push(format!("{} fps", fmt_g(fps)));
        }
        facts.push(format!("video codec {codec}"));
    } else {
        facts.push("video no".into());
    }
    let has_audio = probe
        .get("has_audio")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if has_audio {
        let audio_codec = probe
            .get("audio_codec")
            .and_then(Value::as_str)
            .unwrap_or("");
        if !audio_codec.is_empty() {
            facts.push(format!("audio yes ({audio_codec})"));
        } else {
            facts.push("audio yes".into());
        }
    } else {
        facts.push("audio no".into());
    }
    format!("Probe: {}", facts.join(" \u{00b7} "))
}

fn create_job_dir(scratch_root: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(scratch_root)?;
    for _ in 0..16 {
        let suffix = &Uuid::new_v4().simple().to_string()[..12];
        let dir = scratch_root.join(format!("job_{suffix}"));
        #[cfg(unix)]
        let created = {
            use std::os::unix::fs::DirBuilderExt as _;
            fs::DirBuilder::new().mode(0o700).create(&dir)
        };
        #[cfg(not(unix))]
        let created = fs::create_dir(&dir);
        match created {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "could not allocate unique scratch job directory",
    ))
}

pub fn op_preflight(payload: &Value) -> CoreUtilsResult<Value> {
    let enabled = payload
        .get("enabled")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if !enabled {
        return Err(inspect_err(
            "video_analysis_disabled",
            "Video analysis is disabled on this server (TOFU_VIDEO_ANALYSIS=0).",
            "Tell the user video inspection is disabled; an operator can unset \
             TOFU_VIDEO_ANALYSIS to enable it. Continue with other evidence.",
            false,
        ));
    }

    let start_s = parse_window_seconds(payload.get("start"), "start")?;
    let end_s = parse_window_seconds(payload.get("end"), "end")?;
    if let Some((s, e)) = start_s.zip(end_s).filter(|(s, e)| e <= s) {
        return Err(invalid_window(format!(
            "end ({}s) must be greater than start ({}s).",
            fmt_g(e),
            fmt_g(s)
        )));
    }

    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let source_name = payload
        .get("source_name")
        .and_then(Value::as_str)
        .unwrap_or("");
    let basename = Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let name = if !source_name.is_empty() {
        source_name
    } else if !basename.is_empty() {
        basename
    } else {
        "video"
    };

    if !Path::new(path).is_file() {
        return Err(inspect_err(
            "video_file_not_found",
            format!("Video or audio file not found: {path}"),
            "Pass an existing video or audio file: a project-relative path, an \
             absolute path (e.g. a data/fetched/server-download-* file returned \
             by browser_download_url_to_server), or an att_media_ video reference. \
             Use find_files to locate it.",
            false,
        ));
    }

    Ok(json!({
        "name": name,
        "start_s": start_s,
        "end_s": end_s,
        "ext": file_ext_lower(path),
    }))
}

pub fn op_stage(payload: &Value) -> CoreUtilsResult<Value> {
    let ffmpeg = payload.get("ffmpeg").and_then(Value::as_str).unwrap_or("");
    if ffmpeg.is_empty() {
        return Err(inspect_err(
            "video_ffmpeg_unavailable",
            "ffmpeg is not available on this server, so the file cannot be decoded.",
            "Tell the user the server lacks ffmpeg; an operator can install \
             imageio-ffmpeg into the server environment or set TOFU_FFMPEG to \
             an ffmpeg binary, then retry.",
            false,
        ));
    }

    let path = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("video");
    let ext = payload.get("ext").and_then(Value::as_str).unwrap_or("");
    let scratch_root = payload
        .get("scratch_root")
        .and_then(Value::as_str)
        .unwrap_or("");
    let owner = payload.get("owner").unwrap_or(&Value::Null);

    let scratch_dir = create_job_dir(Path::new(scratch_root)).map_err(|error| {
        inspect_err(
            "video_read_failed",
            format!("Could not stage {name} for decoding: {error}"),
            "Check that the file is readable and the server has local \
             scratch space, then retry.",
            true,
        )
    })?;

    if let Err(error) = write_scratch_owner_file(&scratch_dir, owner) {
        let _ = fs::remove_dir_all(scratch_dir);
        return Err(inspect_err(
            "video_read_failed",
            format!("Could not stage {name} for decoding: {error}"),
            "Check that the file is readable and the server has local \
             scratch space, then retry.",
            true,
        ));
    }

    let local_copy = scratch_dir.join(format!("source{ext}"));
    if let Err(error) = fs::copy(path, &local_copy) {
        let _ = fs::remove_dir_all(scratch_dir);
        return Err(inspect_err(
            "video_read_failed",
            format!("Could not stage {name} for decoding: {error}"),
            "Check that the file is readable and the server has local \
             scratch space, then retry.",
            true,
        ));
    }

    Ok(json!({
        "scratch_dir": scratch_dir.to_string_lossy(),
        "local_copy": local_copy.to_string_lossy(),
    }))
}

pub fn op_plan_window(payload: &Value) -> CoreUtilsResult<Value> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("video");
    let guessed_mime = payload
        .get("guessed_mime")
        .and_then(Value::as_str)
        .unwrap_or("");
    let Some(probe) = payload.get("probe").and_then(Value::as_object) else {
        return Err(undecodable_error(name, guessed_mime));
    };
    let codec = probe.get("codec").and_then(Value::as_str).unwrap_or("");
    if codec == "ansi" {
        return Err(undecodable_error(name, guessed_mime));
    }
    let audio_only = codec.is_empty();
    let media = if audio_only { "audio" } else { "video" };
    let duration = probe.get("duration").and_then(Value::as_f64).unwrap_or(0.0);
    if !duration.is_finite() || duration <= 0.0 {
        return Err(undecodable_error(name, guessed_mime));
    }

    let start_s = payload.get("start_s").and_then(Value::as_f64);
    let end_s = payload.get("end_s").and_then(Value::as_f64);
    let window_start = start_s.unwrap_or(0.0);
    if window_start >= duration {
        return Err(invalid_window(format!(
            "start ({window_start:.2}s) is at or past the end of the {media} ({duration:.2}s)."
        )));
    }
    let clamped = end_s.is_some_and(|e| e > duration);
    let window_end = match end_s {
        Some(e) => e.min(duration),
        None => duration,
    };
    let windowed = window_start > 0.0 || window_end < duration;
    let window_duration = window_end - window_start;

    let mut window_line = format!(
        "Window: {} of {}",
        span_text(window_start, window_end),
        fmt_video_ts(duration)
    );
    if !windowed {
        let _ = write!(window_line, " (whole {media})");
    }
    if clamped {
        let _ = write!(window_line, "; end clamped to the {media} duration");
    }

    let header_lines = vec![
        format!("inspect_video: {name}"),
        probe_facts_line(probe, duration),
        window_line,
    ];

    let cut = if windowed {
        let ffmpeg = payload.get("ffmpeg").and_then(Value::as_str).unwrap_or("");
        let local_copy = payload
            .get("local_copy")
            .and_then(Value::as_str)
            .unwrap_or("");
        let scratch_dir = payload
            .get("scratch_dir")
            .and_then(Value::as_str)
            .unwrap_or("");
        let segment = Path::new(scratch_dir)
            .join("window.mkv")
            .to_string_lossy()
            .into_owned();
        let mut cmd = vec![
            ffmpeg.to_string(),
            "-hide_banner".into(),
            "-ss".into(),
            format!("{window_start:.3}"),
            "-i".into(),
            local_copy.to_string(),
            "-t".into(),
            format!("{window_duration:.3}"),
        ];
        if audio_only {
            cmd.extend(["-map".into(), "0:a:0".into()]);
        } else {
            cmd.extend([
                "-map".into(),
                "0:v:0".into(),
                "-map".into(),
                "0:a:0?".into(),
                "-vf".into(),
                scale_filter(),
                "-c:v".into(),
                "mpeg4".into(),
                "-q:v".into(),
                "2".into(),
            ]);
        }
        cmd.extend([
            "-c:a".into(),
            "pcm_s16le".into(),
            "-y".into(),
            segment.clone(),
        ]);
        json!({
            "cmd": cmd,
            "timeout": (window_duration * 2.0).max(180.0),
            "segment": segment,
            "next_action": format!("Retry without start/end, or re-encode the source {media}."),
        })
    } else {
        Value::Null
    };

    Ok(json!({
        "audio_only": audio_only,
        "duration": duration,
        "source_fps": probe.get("fps").and_then(Value::as_f64).unwrap_or(0.0),
        "has_audio": probe.get("has_audio").and_then(Value::as_bool).unwrap_or(false),
        "width": json_as_i64_loose(probe.get("width")),
        "height": json_as_i64_loose(probe.get("height")),
        "window_start": window_start,
        "window_end": window_end,
        "window_duration": window_duration,
        "cut": cut,
        "header_lines": header_lines,
    }))
}

pub fn op_check_frames(payload: &Value) -> CoreUtilsResult<Value> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("video");
    if let Some(error) = payload.get("error").and_then(Value::as_str) {
        return Err(inspect_err(
            "video_unreadable",
            format!("Frame extraction failed for {name}: {error}"),
            "Retry with a narrower start/end window, or re-encode the source video.",
            false,
        ));
    }
    let count = payload
        .get("frame_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if count == 0 {
        return Err(inspect_err(
            "video_unreadable",
            format!("Frame extraction produced no frames for {name}."),
            "Re-encode or re-download the source video, then retry.",
            false,
        ));
    }
    Ok(Value::Bool(true))
}

pub fn op_render_result(payload: &Value) -> CoreUtilsResult<Value> {
    let name = payload
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("video");
    let mut lines: Vec<String> = payload
        .get("header_lines")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();

    let audio_only = payload
        .get("audio_only")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = payload.get("model").and_then(Value::as_str).unwrap_or("");
    let budget = payload.get("budget").and_then(Value::as_i64);
    let chosen = payload
        .get("chosen")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let extracted_count = payload
        .get("extracted_count")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let duration = payload
        .get("duration")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let width = json_as_i64_loose(payload.get("width"));
    let height = json_as_i64_loose(payload.get("height"));
    let window_start = payload
        .get("window_start")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let window_end = payload
        .get("window_end")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let has_audio = payload
        .get("has_audio")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut moments: Vec<f64> = Vec::with_capacity(chosen.len());
    if audio_only {
        lines.push("Frames: none (audio-only file: no video stream).".into());
    } else if budget == Some(0) {
        lines.push(format!(
            "Frames: not extracted \u{2014} the current model ({model}) has no \
             vision support; rely on the probe facts and transcript."
        ));
    } else {
        if chosen.len() < extracted_count {
            lines.push(format!(
                "Frames: {} of {extracted_count} extracted key frames (thinned \
                 uniformly to this model's video frame budget; inspect a narrower \
                 start/end window for denser frames), shown above in this order:",
                chosen.len()
            ));
        } else {
            lines.push(format!(
                "Frames: {} key frames (uniform cadence plus scene cuts; JPEG, \
                 long side \u{2264}{FRAME_LONG_SIDE_PX}px), shown above in this order:",
                chosen.len()
            ));
        }
        for (idx, frame) in chosen.iter().enumerate() {
            let t = frame.get("t").and_then(Value::as_f64).unwrap_or(0.0);
            let moment = window_start + t;
            moments.push(moment);
            lines.push(format!(
                "  {}. {} ({moment:.2}s)",
                idx + 1,
                fmt_video_ts(moment)
            ));
        }
    }

    let transcript_status: String = if !has_audio {
        lines.push("Transcript: unavailable (no audio track)".into());
        "no_audio".into()
    } else {
        let track = payload.get("track").and_then(Value::as_object);
        let status = track
            .and_then(|t| t.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let text_body = track
            .and_then(|t| t.get("text"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        if status == "ok" && !text_body.is_empty() {
            let tr_model = track
                .and_then(|t| t.get("model"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let via = if !tr_model.is_empty() {
                format!(" (via {tr_model})")
            } else {
                String::new()
            };
            lines.push(format!("Transcript{via}:"));
            lines.push(format!(
                "[{}] {text_body}",
                span_text(window_start, window_end)
            ));
            "ok".into()
        } else if status == "ok" {
            lines.push("Transcript: unavailable (no speech detected)".into());
            "empty".into()
        } else {
            let detail = track
                .and_then(|t| t.get("detail"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let reason = if status == "unavailable" {
                if detail.is_empty() {
                    "no transcription model is configured".to_string()
                } else {
                    detail.to_string()
                }
            } else {
                let d = if detail.is_empty() {
                    "see the server log"
                } else {
                    detail
                };
                format!("transcription failed: {d}")
            };
            lines.push(format!("Transcript: unavailable ({reason})"));
            if status.is_empty() {
                "failed".into()
            } else {
                status.into()
            }
        }
    };

    let text = lines.join("\n");
    if chosen.is_empty() {
        return Ok(json!({
            "is_batch": false,
            "text": text,
            "transcript_status": transcript_status,
        }));
    }

    let mut images_list: Vec<Value> = Vec::with_capacity(chosen.len());
    for (idx, frame) in chosen.iter().enumerate() {
        let frame_path = frame.get("path").and_then(Value::as_str).unwrap_or("");
        let data = fs::read(frame_path).map_err(|e| {
            CoreUtilsError::os_error(format!("failed to read inspected frame {frame_path}: {e}"))
        })?;
        let data_url = format!(
            "data:image/jpeg;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(&data)
        );
        let moment = moments.get(idx).copied().unwrap_or(window_start);
        images_list.push(json!({
            "__screenshot__": true,
            "dataUrl": data_url,
            "format": "jpeg",
            "originalSize": data.len(),
            "compressedSize": data.len(),
            "compressionApplied": false,
            "filename": format!("{name} @ {moment:.2}s"),
        }));
    }

    let no_vision_fallback = format!(
        "{text}\n[The frames listed above are not shown: the current model has no vision support.]"
    );
    let result_payload = json!({
        "_text_content": text,
        "_no_vision_fallback": no_vision_fallback,
        "videoInspect": {
            "name": name,
            "durationS": round2(duration),
            "width": width,
            "height": height,
            "frames": chosen.len(),
            "extractedFrames": extracted_count,
            "window": [round2(window_start), round2(window_end)],
            "transcript": transcript_status,
        },
    });

    Ok(json!({
        "is_batch": true,
        "payload": result_payload,
        "images_list": images_list,
        "transcript_status": transcript_status,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_window_validation_errors() {
        assert!(parse_window_seconds(None, "start").unwrap().is_none());
        assert_eq!(
            parse_window_seconds(Some(&json!(1.5)), "start").unwrap(),
            Some(1.5)
        );
        assert!(parse_window_seconds(Some(&json!(-1)), "start").is_err());
        assert!(parse_window_seconds(Some(&json!(true)), "end").is_err());
        assert!(parse_window_seconds(Some(&json!("soon")), "start").is_err());
        assert!(parse_window_seconds(
            Some(&json!({"v": {"__nonfinite__": true}, "repr": "nan"})),
            "end"
        )
        .is_err());
    }

    #[test]
    fn test_probe_facts_and_window_clamping() {
        let plan = op_plan_window(&json!({
            "name": "clip.mp4",
            "guessed_mime": "video/mp4",
            "probe": {
                "codec": "h264",
                "duration": 3.0,
                "width": 1920,
                "height": 1080,
                "fps": 10.0,
                "has_audio": true,
                "audio_codec": "aac",
            },
            "start_s": 2.0,
            "end_s": 60.0,
            "ffmpeg": "ffmpeg",
            "local_copy": "/tmp/src.mp4",
            "scratch_dir": "/tmp/s",
        }))
        .unwrap();
        assert_eq!(plan["audio_only"], false);
        assert_eq!(plan["window_end"], 3.0);
        let headers = plan["header_lines"].as_array().unwrap();
        assert_eq!(
            headers[1],
            "Probe: duration 3.00s (00:03) \u{00b7} 1920x1080 \u{00b7} 10 fps \u{00b7} video codec h264 \u{00b7} audio yes (aac)"
        );
        assert!(headers[2]
            .as_str()
            .unwrap()
            .contains("end clamped to the video duration"));
    }

    #[test]
    fn test_undecodable_classification() {
        let txt = op_plan_window(&json!({
            "name": "notes.txt",
            "guessed_mime": "text/plain",
            "probe": null,
        }))
        .unwrap_err();
        assert_eq!(txt.code.as_deref(), Some("video_not_a_video"));

        let mp4 = op_plan_window(&json!({
            "name": "broken.mp4",
            "guessed_mime": "video/mp4",
            "probe": null,
        }))
        .unwrap_err();
        assert_eq!(mp4.code.as_deref(), Some("video_unreadable"));
        assert!(mp4.message.contains("decoded as video"));

        let mp3 = op_plan_window(&json!({
            "name": "broken.mp3",
            "guessed_mime": "audio/mpeg",
            "probe": null,
        }))
        .unwrap_err();
        assert_eq!(mp3.code.as_deref(), Some("video_unreadable"));
        assert!(mp3.message.contains("decoded as audio"));
    }

    #[test]
    fn test_render_result_audio_only() {
        let res = op_render_result(&json!({
            "name": "talk.mp3",
            "header_lines": [
                "inspect_video: talk.mp3",
                "Probe: duration 3.00s (00:03) \u{00b7} video no \u{00b7} audio yes (mp3)",
                "Window: 00:00\u{2013}00:03 (0.00s\u{2013}3.00s) of 00:03 (whole audio)",
            ],
            "audio_only": true,
            "model": "vision-test",
            "budget": null,
            "chosen": [],
            "extracted_count": 0,
            "duration": 3.0,
            "width": 0,
            "height": 0,
            "window_start": 0.0,
            "window_end": 3.0,
            "has_audio": true,
            "track": {"status": "ok", "text": "hello", "model": "stt-test"},
        }))
        .unwrap();
        assert_eq!(res["is_batch"], false);
        let text = res["text"].as_str().unwrap();
        assert!(text.contains("Frames: none (audio-only file: no video stream)."));
        assert!(text.contains("Transcript (via stt-test):"));
        assert!(text.contains("[00:00\u{2013}00:03 (0.00s\u{2013}3.00s)] hello"));
    }
}
