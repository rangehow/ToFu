//! Frame sampling schedule, timestamp formatting, thinning, scene-cut parsing
//! and merging, ffmpeg argv construction, and frame persistence.

use std::fs;
use std::path::Path;
use std::sync::OnceLock;

use chrono::Utc;
use regex::Regex;
use serde_json::{json, Value};
use uuid::Uuid;

use crate::error::{CoreUtilsError, CoreUtilsResult};
use crate::video_analysis::config::{FRAME_JPEG_Q, FRAME_LONG_SIDE_PX};
use crate::video_analysis::{fmt_video_ts, round2};

pub fn scale_filter() -> String {
    format!(
        "scale=min({FRAME_LONG_SIDE_PX}\\,iw):min({FRAME_LONG_SIDE_PX}\\,ih):\
         force_original_aspect_ratio=decrease:force_divisible_by=2"
    )
}

fn pts_time_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"pts_time:([0-9.]+)").expect("valid pts_time regex"))
}

pub fn thin_indices(total: usize, limit: i64) -> (bool, Vec<usize>) {
    if limit <= 0 {
        return (false, Vec::new());
    }
    let n = limit as usize;
    if total <= n {
        return (true, Vec::new());
    }
    if n == 1 {
        return (false, vec![0]);
    }
    let mut indices: Vec<usize> = (0..n)
        .map(|i| {
            let v = (i as f64) * ((total - 1) as f64) / ((n - 1) as f64);
            v.round_ties_even() as usize
        })
        .collect();
    indices.sort_unstable();
    indices.dedup();
    (false, indices)
}

pub fn merge_scene_extras(uniform_ts: &[f64], cut_times: &[f64]) -> Vec<f64> {
    let mut uniform: Vec<f64> = uniform_ts.to_vec();
    uniform.sort_by(f64::total_cmp);
    let mut cuts: Vec<f64> = cut_times.to_vec();
    cuts.sort_by(f64::total_cmp);

    let mut picked: Vec<f64> = Vec::new();
    for timestamp in cuts {
        let idx = uniform.partition_point(|&v| v < timestamp);
        let lo = idx.saturating_sub(1);
        let hi = (idx + 1).min(uniform.len());
        if uniform[lo..hi].iter().any(|&v| (timestamp - v).abs() < 1.0) {
            continue;
        }
        if picked.last().is_some_and(|&last| timestamp - last < 1.0) {
            continue;
        }
        picked.push(timestamp);
    }
    picked
}

pub fn parse_scene_cuts(stderr: &str) -> Vec<f64> {
    pts_time_re()
        .captures_iter(stderr)
        .filter_map(|cap| cap.get(1)?.as_str().parse::<f64>().ok())
        .collect()
}

pub fn op_fmt_video_ts(payload: &Value) -> CoreUtilsResult<Value> {
    let seconds = payload
        .get("seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok(Value::String(fmt_video_ts(seconds)))
}

pub fn op_thin_indices(payload: &Value) -> CoreUtilsResult<Value> {
    let total = payload.get("total").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = payload.get("limit").and_then(Value::as_i64).unwrap_or(0);
    let (passthrough, indices) = thin_indices(total, limit);
    Ok(json!({ "passthrough": passthrough, "indices": indices }))
}

pub fn op_merge_scene_extras(payload: &Value) -> CoreUtilsResult<Value> {
    let uniform_ts: Vec<f64> = payload
        .get("uniform_ts")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let cut_times: Vec<f64> = payload
        .get("cut_times")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    Ok(json!(merge_scene_extras(&uniform_ts, &cut_times)))
}

pub fn op_build_scene_scan_cmd(payload: &Value) -> CoreUtilsResult<Value> {
    let ffmpeg = payload.get("ffmpeg").and_then(Value::as_str).unwrap_or("");
    let video_path = payload
        .get("video_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let thr = payload
        .get("threshold")
        .and_then(Value::as_f64)
        .unwrap_or(0.3);

    let cmd = vec![
        ffmpeg.to_string(),
        "-hide_banner".into(),
        "-i".into(),
        video_path.to_string(),
        "-vf".into(),
        format!("select=gt(scene\\,{thr}),showinfo"),
        "-fps_mode".into(),
        "vfr".into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ];
    let timeout = (duration_s * 2.0).max(180.0);
    Ok(json!({ "cmd": cmd, "timeout": timeout }))
}

pub fn op_parse_scene_cuts(payload: &Value) -> CoreUtilsResult<Value> {
    let stderr = payload.get("stderr").and_then(Value::as_str).unwrap_or("");
    Ok(json!(parse_scene_cuts(stderr)))
}

pub fn op_build_uniform_extract_cmd(payload: &Value) -> CoreUtilsResult<Value> {
    let ffmpeg = payload.get("ffmpeg").and_then(Value::as_str).unwrap_or("");
    let video_path = payload
        .get("video_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let count = payload.get("count").and_then(Value::as_u64).unwrap_or(16);
    let out_dir = payload.get("out_dir").and_then(Value::as_str).unwrap_or("");

    let fps = (count as f64) / duration_s.max(0.1);
    let pattern = Path::new(out_dir)
        .join("u_%04d.jpg")
        .to_string_lossy()
        .into_owned();
    let vf = format!("fps={fps:.6},{}", scale_filter());
    let cmd = vec![
        ffmpeg.to_string(),
        "-hide_banner".into(),
        "-i".into(),
        video_path.to_string(),
        "-vf".into(),
        vf,
        "-q:v".into(),
        FRAME_JPEG_Q.to_string(),
        "-fps_mode".into(),
        "vfr".into(),
        pattern,
    ];
    let timeout = (duration_s * 2.0).max(180.0);
    Ok(json!({ "cmd": cmd, "timeout": timeout }))
}

pub fn op_collect_uniform_frames(payload: &Value) -> CoreUtilsResult<Value> {
    let out_dir = payload
        .get("out_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| CoreUtilsError::value_error("out_dir is required"))?;
    let duration_s = payload
        .get("duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let mut named: Vec<(u64, String)> = Vec::new();
    let entries = fs::read_dir(out_dir)
        .map_err(|e| CoreUtilsError::os_error(format!("failed to list {out_dir}: {e}")))?;
    for entry_res in entries {
        let entry = entry_res
            .map_err(|e| CoreUtilsError::os_error(format!("directory entry error: {e}")))?;
        let fname = entry.file_name();
        let Some(name) = fname.to_str() else {
            continue;
        };
        if let Some(rest) = name.strip_prefix("u_") {
            let num_part = rest.split('.').next().unwrap_or("");
            if let Ok(num) = num_part.parse::<u64>() {
                named.push((num, name.to_string()));
            }
        }
    }
    named.sort_by_key(|(num, _)| *num);

    let n = named.len().max(1) as f64;
    let out_path = Path::new(out_dir);
    let frames: Vec<Value> = named
        .into_iter()
        .enumerate()
        .map(|(i, (_, fname))| {
            let t = ((i as f64 + 0.5) * duration_s / n).min(duration_s);
            json!({
                "path": out_path.join(fname).to_string_lossy(),
                "t": round2(t),
            })
        })
        .collect();
    Ok(Value::Array(frames))
}

pub fn op_build_single_frame_cmd(payload: &Value) -> CoreUtilsResult<Value> {
    let ffmpeg = payload.get("ffmpeg").and_then(Value::as_str).unwrap_or("");
    let video_path = payload
        .get("video_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let t = payload.get("t").and_then(Value::as_f64).unwrap_or(0.0);
    let out_dir = payload.get("out_dir").and_then(Value::as_str).unwrap_or("");
    let tag = payload.get("tag").and_then(Value::as_str).unwrap_or("000");

    let out_path = Path::new(out_dir)
        .join(format!("s_{tag}.jpg"))
        .to_string_lossy()
        .into_owned();
    let cmd = vec![
        ffmpeg.to_string(),
        "-hide_banner".into(),
        "-ss".into(),
        format!("{t:.3}"),
        "-i".into(),
        video_path.to_string(),
        "-frames:v".into(),
        "1".into(),
        "-vf".into(),
        scale_filter(),
        "-q:v".into(),
        FRAME_JPEG_Q.to_string(),
        "-y".into(),
        out_path.clone(),
    ];
    Ok(json!({
        "cmd": cmd,
        "out_path": out_path,
        "timeout": 60.0,
        "t_rounded": round2(t),
        "what": format!("scene frame @{t:.1}s"),
    }))
}

pub fn op_persist_frames(payload: &Value) -> CoreUtilsResult<Value> {
    let frames = payload
        .get("frames")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let images_dir = payload
        .get("images_dir")
        .and_then(Value::as_str)
        .unwrap_or("");
    let dir_path = Path::new(images_dir);

    let mut persisted: Vec<Value> = Vec::new();
    let mut warnings: Vec<Value> = Vec::new();
    let mut errors: Vec<Value> = Vec::new();

    for (i, fr) in frames.iter().enumerate() {
        let src_path = fr.get("path").and_then(Value::as_str).unwrap_or("");
        let data = match fs::read(src_path) {
            Ok(bytes) => bytes,
            Err(e) => {
                warnings.push(json!({ "path": src_path, "error": e.to_string() }));
                continue;
            }
        };
        let ts_ms = Utc::now().timestamp_millis();
        let rand_hex = &Uuid::new_v4().simple().to_string()[..8];
        let filename = format!("{ts_ms}_{rand_hex}_vf{i:03}.jpg");
        let dest = dir_path.join(&filename);
        if let Err(e) = fs::write(&dest, &data) {
            errors.push(json!({
                "dest": dest.to_string_lossy(),
                "error": e.to_string(),
            }));
            continue;
        }
        persisted.push(json!({
            "url": format!("/api/images/{filename}"),
            "t": fr.get("t").cloned().unwrap_or_else(|| json!(0.0)),
            "bytes": data.len(),
        }));
    }

    Ok(json!({
        "persisted": persisted,
        "warnings": warnings,
        "errors": errors,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_thin_indices_behavior() {
        assert_eq!(thin_indices(64, 0), (false, vec![]));
        assert_eq!(thin_indices(64, 64), (true, vec![]));
        assert_eq!(thin_indices(64, 100), (true, vec![]));
        assert_eq!(thin_indices(64, 1), (false, vec![0]));

        let (passthrough, idx) = thin_indices(64, 40);
        assert!(!passthrough);
        assert!(idx.len() <= 40);
        assert_eq!(idx.first(), Some(&0));
        assert_eq!(idx.last(), Some(&63));
    }

    #[test]
    fn test_merge_scene_extras() {
        let uniform = vec![10.0, 20.0, 30.0, 40.0];
        let cuts = vec![10.4, 25.0, 25.5, 33.0, 50.0];
        assert_eq!(merge_scene_extras(&uniform, &cuts), vec![25.0, 33.0, 50.0]);
        assert_eq!(merge_scene_extras(&uniform, &[]), Vec::<f64>::new());
    }

    #[test]
    fn test_parse_scene_cuts() {
        let stderr = "[Parsed_showinfo_1] n:0 pts:100 pts_time:1.950 fmt:yuv420p\n\
                      [Parsed_showinfo_1] n:1 pts:200 pts_time:4.25 fmt:yuv420p\n";
        assert_eq!(parse_scene_cuts(stderr), vec![1.95, 4.25]);
    }
}
