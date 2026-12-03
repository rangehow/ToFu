//! Config normalization, magic-byte container sniffing, duration sampling
//! targets, and bounded stale-scratch reclamation.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const FRAME_LONG_SIDE_PX: u32 = 1568;
pub const FRAME_JPEG_Q: u32 = 4;
pub const RECORD_TTL_S: f64 = 7.0 * 86400.0;
pub const SCRATCH_RECLAIM_SCAN_CAP: usize = 512;

pub const VIDEO_EXTS: &[&str] = &[".mp4", ".m4v", ".mov", ".webm", ".mkv", ".avi"];
pub const AUDIO_EXTS: &[&str] = &[
    ".mp3", ".m4a", ".aac", ".wav", ".ogg", ".oga", ".opus", ".flac", ".weba",
];

fn decode_head_bytes(payload: &Value) -> CoreUtilsResult<Vec<u8>> {
    let b64 = payload
        .get("head_b64")
        .and_then(Value::as_str)
        .unwrap_or("");
    if b64.is_empty() {
        return Ok(Vec::new());
    }
    base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| CoreUtilsError::value_error(format!("invalid head_b64: {e}")))
}

pub fn sniff_video_container(head: &[u8]) -> Option<&'static str> {
    if head.len() >= 12 && &head[4..8] == b"ftyp" {
        return Some("mp4");
    }
    if head.starts_with(b"\x1a\x45\xdf\xa3") {
        return Some("webm");
    }
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"AVI " {
        return Some("avi");
    }
    None
}

pub fn sniff_audio_container(head: &[u8]) -> Option<&'static str> {
    if head.starts_with(b"ID3") {
        return Some("mpeg");
    }
    if head.len() >= 2 && head[0] == 0xFF && (head[1] & 0xE0) == 0xE0 && head[1] != 0xFE {
        return Some("mpeg");
    }
    if head.len() >= 12 && head.starts_with(b"RIFF") && &head[8..12] == b"WAVE" {
        return Some("wav");
    }
    if head.starts_with(b"OggS") {
        return Some("ogg");
    }
    if head.starts_with(b"fLaC") {
        return Some("flac");
    }
    None
}

pub fn parse_bool_flag(raw: &str, default: bool) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return default;
    }
    !matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "0" | "false" | "no" | "off"
    )
}

pub fn parse_scratch_ttl(raw: &str) -> (f64, bool) {
    let minimum = 3600.0_f64;
    let default_val = (6.0 * 3600.0_f64).max(minimum);
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (default_val, false);
    }
    match trimmed.parse::<f64>() {
        Ok(configured) => {
            if configured > 0.0 {
                (configured.clamp(minimum, 7.0 * 86400.0), false)
            } else {
                (default_val, false)
            }
        }
        Err(_) => (default_val, true),
    }
}

pub fn parse_scene_threshold(raw: &str) -> (f64, bool) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (0.3, false);
    }
    match trimmed.parse::<f64>() {
        Ok(value) if value.is_finite() && value >= 0.0 => (value, false),
        _ => (0.3, true),
    }
}

pub fn frame_target_for_duration(duration_s: f64, source_fps: f64) -> i64 {
    let mut target = ((duration_s / 10.0).ceil() as i64).max(16);
    if source_fps > 0.0 {
        let existing = ((source_fps * duration_s).trunc() as i64).max(1);
        target = target.min(existing);
    }
    target
}

fn system_time_to_epoch_secs(t: SystemTime) -> f64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs_f64(),
        Err(e) => -e.duration().as_secs_f64(),
    }
}

pub fn write_scratch_owner_file(dir: &Path, owner: &Value) -> io::Result<()> {
    let dest = dir.join(".process-owner.json");
    let body =
        serde_json::to_string(owner).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    fs::write(dest, body)
}

pub fn op_sniff_video_container(payload: &Value) -> CoreUtilsResult<Value> {
    let head = decode_head_bytes(payload)?;
    Ok(match sniff_video_container(&head) {
        Some(kind) => Value::String(kind.into()),
        None => Value::Null,
    })
}

pub fn op_sniff_audio_container(payload: &Value) -> CoreUtilsResult<Value> {
    let head = decode_head_bytes(payload)?;
    Ok(match sniff_audio_container(&head) {
        Some(kind) => Value::String(kind.into()),
        None => Value::Null,
    })
}

pub fn op_parse_bool_flag(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let default = payload
        .get("default")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    Ok(Value::Bool(parse_bool_flag(raw, default)))
}

pub fn op_parse_scratch_ttl(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let (value, bad) = parse_scratch_ttl(raw);
    Ok(json!({ "value": value, "bad": bad }))
}

pub fn op_parse_scene_threshold(payload: &Value) -> CoreUtilsResult<Value> {
    let raw = payload.get("raw").and_then(Value::as_str).unwrap_or("");
    let (value, bad) = parse_scene_threshold(raw);
    Ok(json!({ "value": value, "bad": bad }))
}

pub fn op_frame_target_for_duration(payload: &Value) -> CoreUtilsResult<Value> {
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .ok_or_else(|| CoreUtilsError::value_error("duration_s must be a number"))?;
    let source_fps = payload
        .get("source_fps")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok(json!(frame_target_for_duration(duration_s, source_fps)))
}

pub fn op_write_scratch_owner(payload: &Value) -> CoreUtilsResult<Value> {
    let dir = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("path is required"))?;
    let owner = payload.get("owner").unwrap_or(&Value::Null);
    write_scratch_owner_file(Path::new(dir), owner).map_err(|e| {
        CoreUtilsError::os_error(format!("failed to write .process-owner.json: {e}"))
    })?;
    Ok(Value::Bool(true))
}

pub fn op_read_scratch_owner(payload: &Value) -> CoreUtilsResult<Value> {
    let dir = payload
        .get("path")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("path is required"))?;
    let owner_path = Path::new(dir).join(".process-owner.json");
    match fs::read_to_string(owner_path) {
        Ok(raw) => match serde_json::from_str::<Value>(&raw) {
            Ok(owner) => Ok(json!({ "state": "present", "owner": owner })),
            Err(_) => Ok(json!({ "state": "error", "owner": Value::Null })),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            Ok(json!({ "state": "missing", "owner": Value::Null }))
        }
        Err(_) => Ok(json!({ "state": "error", "owner": Value::Null })),
    }
}

pub fn op_scan_stale_scratch(payload: &Value) -> CoreUtilsResult<Value> {
    let path_str = payload.get("path").and_then(Value::as_str).unwrap_or("");
    let now_s = payload
        .get("now_s")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| system_time_to_epoch_secs(SystemTime::now()));
    let ttl_s = payload
        .get("ttl_s")
        .and_then(Value::as_f64)
        .unwrap_or(6.0 * 3600.0);
    let scan_cap = payload
        .get("scan_cap")
        .and_then(Value::as_u64)
        .map_or(SCRATCH_RECLAIM_SCAN_CAP, |n| n as usize);

    let cutoff = now_s - ttl_s;
    let mut removed: usize = 0;
    let mut needs_owner_check: Vec<Value> = Vec::new();
    let mut probe_errors: Vec<String> = Vec::new();

    let entries = match fs::read_dir(path_str) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(json!({
                "removed": 0,
                "needs_owner_check": [],
                "scan_error": Value::Null,
                "probe_errors": [],
            }));
        }
        Err(e) => {
            return Ok(json!({
                "removed": 0,
                "needs_owner_check": [],
                "scan_error": e.to_string(),
                "probe_errors": [],
            }));
        }
    };

    for (index, entry_res) in entries.enumerate() {
        if index >= scan_cap {
            break;
        }
        let entry = match entry_res {
            Ok(e) => e,
            Err(e) => {
                if e.kind() != io::ErrorKind::NotFound {
                    probe_errors.push(e.to_string());
                }
                continue;
            }
        };
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("job_") {
            continue;
        }
        let entry_path: PathBuf = entry.path();
        let meta = match fs::symlink_metadata(&entry_path) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => {
                probe_errors.push(e.to_string());
                continue;
            }
        };
        if !meta.file_type().is_dir() {
            continue;
        }
        let mtime = match meta.modified() {
            Ok(m) => system_time_to_epoch_secs(m),
            Err(e) => {
                probe_errors.push(e.to_string());
                continue;
            }
        };
        if mtime >= cutoff {
            continue;
        }
        let owner_file = entry_path.join(".process-owner.json");
        match fs::read_to_string(owner_file) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Legacy directory without process-owner marker: reclaim directly.
                let _ = fs::remove_dir_all(entry_path);
                removed += 1;
            }
            Ok(raw) => {
                if let Ok(owner) = serde_json::from_str::<Value>(&raw) {
                    needs_owner_check.push(json!({
                        "path": entry_path.to_string_lossy(),
                        "owner": owner,
                    }));
                }
            }
            Err(_) => {
                // Unreadable owner file: treat conservatively as non-reclaimable.
            }
        }
    }

    Ok(json!({
        "removed": removed,
        "needs_owner_check": needs_owner_check,
        "scan_error": Value::Null,
        "probe_errors": probe_errors,
    }))
}

pub fn op_resolve_scratch_root(payload: &Value) -> CoreUtilsResult<Value> {
    let override_dir = payload
        .get("override")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let default_base = payload
        .get("default_base")
        .and_then(Value::as_str)
        .unwrap_or("/tmp");
    let base = if override_dir.is_empty() {
        default_base
    } else {
        override_dir
    };
    let path = Path::new(base).join("tofu-video-analysis");
    fs::create_dir_all(&path)
        .map_err(|e| CoreUtilsError::os_error(format!("failed to create scratch root: {e}")))?;
    Ok(Value::String(path.to_string_lossy().into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sniff_video_and_audio_containers() {
        assert_eq!(
            sniff_video_container(b"\x00\x00\x00\x18ftypisom\x00\x00\x00\x00"),
            Some("mp4")
        );
        assert_eq!(
            sniff_video_container(b"\x1a\x45\xdf\xa3\x00\x00\x00\x00"),
            Some("webm")
        );
        assert_eq!(
            sniff_video_container(b"RIFF\x10\x00\x00\x00AVI \x00\x00"),
            Some("avi")
        );
        assert_eq!(
            sniff_video_container(b"\x89PNG\r\n\x1a\n\x00\x00\x00\x00"),
            None
        );
        assert_eq!(sniff_video_container(b""), None);

        assert_eq!(sniff_audio_container(b"ID3\x04\x00\x00"), Some("mpeg"));
        assert_eq!(sniff_audio_container(b"\xff\xfb\x90\x64"), Some("mpeg"));
        assert_eq!(sniff_audio_container(b"\xff\xf1\x50\x40"), Some("mpeg"));
        assert_eq!(sniff_audio_container(b"\xff\xfehello"), None);
        assert_eq!(sniff_audio_container(b"\xff\xd8\xff\xe0"), None);
        assert_eq!(
            sniff_audio_container(b"RIFF\xde\x09\x04\x00WAVEfmt "),
            Some("wav")
        );
        assert_eq!(sniff_audio_container(b"OggS\x00\x02"), Some("ogg"));
        assert_eq!(sniff_audio_container(b"fLaC\x00\x00"), Some("flac"));
        assert_eq!(sniff_audio_container(b"\xff"), None);
    }

    #[test]
    fn test_frame_target_and_thresholds() {
        assert_eq!(frame_target_for_duration(1.0, 0.0), 16);
        assert_eq!(frame_target_for_duration(60.0, 0.0), 16);
        assert_eq!(frame_target_for_duration(600.0, 0.0), 60);
        assert_eq!(frame_target_for_duration(7200.0, 0.0), 720);
        assert_eq!(frame_target_for_duration(0.53, 25.0), 13);
        assert_eq!(frame_target_for_duration(1.5, 10.0), 15);
        assert_eq!(frame_target_for_duration(0.01, 25.0), 1);

        assert_eq!(parse_scene_threshold(""), (0.3, false));
        assert_eq!(parse_scene_threshold("0"), (0.0, false));
        assert_eq!(parse_scene_threshold("0.5"), (0.5, false));
        assert_eq!(parse_scene_threshold("-1"), (0.3, true));
        assert_eq!(parse_scene_threshold("nan"), (0.3, true));
        assert_eq!(parse_scene_threshold("inf"), (0.3, true));
        assert_eq!(parse_scene_threshold("abc"), (0.3, true));

        assert!(parse_bool_flag("1", true));
        assert!(parse_bool_flag("", true));
        assert!(!parse_bool_flag("0", true));
        assert!(!parse_bool_flag("FALSE", true));
        assert!(!parse_bool_flag("off", true));

        assert_eq!(parse_scratch_ttl(""), (21600.0, false));
        assert_eq!(parse_scratch_ttl("100"), (3600.0, false));
        assert_eq!(parse_scratch_ttl("9999999"), (7.0 * 86400.0, false));
        assert_eq!(parse_scratch_ttl("bad"), (21600.0, true));
    }
}
