//! Temporal QA bounds validation, HTML geometry/duration extraction,
//! contact-sheet layout, JS capture scripts, and readiness checks (pure Rust).

use regex::Regex;
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;
use std::path::Path;

use crate::error::{CoreUtilsError, CoreUtilsResult};

pub const DEFAULT_PROGRESS_POINTS: &[f64] = &[0.08, 0.5, 0.8, 0.94];
pub const MAX_SAMPLES: usize = 12;
pub const MAX_FRAME_PIXELS: i64 = 9_000_000;
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
const MAX_HTML_BYTES: u64 = 1024 * 1024;
const LABEL_HEIGHT: i64 = 42;
const GUTTER: i64 = 12;
const SHEET_BG: &str = "#151515";

pub const SEEK_JS: &str = r#"async ({seconds, duration, timeout}) => {
  const roots = [...document.querySelectorAll('body > [data-composition-id]')];
  if (roots.length !== 1) throw new Error('Expected exactly one composition root');
  const root = roots[0];
  const declared = Number(root.dataset.duration);
  if (!Number.isFinite(declared) || declared <= 0)
    throw new Error('Invalid composition duration');
  if (Math.abs(declared - duration) > 0.001)
    throw new Error('QA duration differs from composition render duration');
  const timeline = (window.__timelines || {})[root.dataset.compositionId];
  if (!timeline || typeof timeline.totalTime !== 'function')
    throw new Error('Composition timeline is not registered or seekable');
  // GSAP progress is relative to animation length, not rendered scene length.
  // totalTime also handles finite repeats; callbacks must run for counters.
  timeline.pause();
  timeline.totalTime(seconds, false);
  if (root.querySelectorAll('video').length > 8)
    throw new Error('Composition exceeds the QA video asset limit');
  const deadline = Date.now() + timeout;
  for (const media of root.querySelectorAll('audio, video')) media.pause();
  const waitEvent = (media, event, action) => new Promise((resolve, reject) => {
    const finish = error => {
      clearTimeout(timer);
      media.removeEventListener(event, ready);
      media.removeEventListener('error', failed);
      error ? reject(error) : resolve();
    };
    const ready = () => finish();
    const failed = () => finish(new Error('Video asset could not be decoded'));
    const timer = setTimeout(() => finish(new Error('Video seek timed out')),
                             Math.max(1, deadline - Date.now()));
    media.addEventListener(event, ready, {once: true});
    media.addEventListener('error', failed, {once: true});
    try { action(); } catch (error) { finish(error); }
  });
  // Background footage must be sampled at the same time as its overlays.
  // Waiting for metadata/seeked prevents QA from repeatedly seeing frame 0.
  for (const video of root.querySelectorAll('video')) {
    if (video.readyState < 1) await waitEvent(video, 'loadedmetadata', () => video.load());
    if (!Number.isFinite(video.duration) || video.duration <= 0)
      throw new Error('Video asset has no finite duration');
    const clip = video.closest('[data-start]');
    const start = Number(video.dataset.start ?? clip?.dataset.start ?? 0);
    const offset = Number(video.dataset.mediaStart ?? video.dataset.playbackStart ?? 0);
    if (!Number.isFinite(start) || !Number.isFinite(offset))
      throw new Error('Video clip has invalid timing');
    const target = Math.max(0, Math.min(video.duration - 0.001, offset + seconds - start));
    if (Math.abs(video.currentTime - target) > 0.001)
      await waitEvent(video, 'seeked', () => { video.currentTime = target; });
  }
}"#;

pub const READINESS_JS: &str = r#"async () => {
  await document.fonts.ready;
  const fontFailures = Array.from(document.fonts)
    .filter((font) => font.status === 'error')
    .map((font) => font.family || 'unknown-font');
  const imageFailures = [];
  await Promise.all(Array.from(document.images).map(async (img) => {
    try {
      if (typeof img.decode === 'function') await img.decode();
      if (!img.complete || img.naturalWidth <= 0 || img.naturalHeight <= 0) {
        imageFailures.push(img.currentSrc || img.src || 'unknown-image');
      }
    } catch (error) {
      imageFailures.push(img.currentSrc || img.src || 'unknown-image');
    }
  }));
  return {fontFailures, imageFailures, images: document.images.length};
}"#;

fn readiness_race_js() -> String {
    format!(
        "limit => Promise.race([({READINESS_JS})(), new Promise((_, reject) => setTimeout(() => reject(new Error(\"timeline assets readiness timed out\")), limit))])"
    )
}

/// Format a positive finite float like Python's `{value:g}` (6 significant digits).
pub fn fmt_py_g(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let abs = value.abs();
    let exp = abs.log10().floor() as i32;
    if (-4..6).contains(&exp) {
        let dec = (5 - exp).max(0) as usize;
        let s = format!("{value:.dec$}");
        if s.contains('.') {
            s.trim_end_matches('0').trim_end_matches('.').to_string()
        } else {
            s
        }
    } else {
        let s = format!("{value:.5e}");
        if let Some((mantissa, exponent)) = s.split_once('e') {
            let trimmed = if mantissa.contains('.') {
                mantissa.trim_end_matches('0').trim_end_matches('.')
            } else {
                mantissa
            };
            let exp_val: i32 = exponent.parse().unwrap_or(0);
            format!("{trimmed}e{exp_val:+03}")
        } else {
            s
        }
    }
}

pub fn op_constants() -> CoreUtilsResult<Value> {
    Ok(json!({
        "default_progress_points": DEFAULT_PROGRESS_POINTS,
        "max_samples": MAX_SAMPLES,
        "max_frame_pixels": MAX_FRAME_PIXELS,
        "max_frame_bytes": MAX_FRAME_BYTES,
        "seek_js": SEEK_JS,
        "readiness_js": READINESS_JS,
        "readiness_race_js": readiness_race_js(),
    }))
}

pub fn op_prepare_plan(payload: &Value) -> CoreUtilsResult<Value> {
    let index_path = payload
        .get("index_path")
        .and_then(Value::as_str)
        .unwrap_or("");
    let path = Path::new(index_path);
    if !path.is_file() {
        return Err(CoreUtilsError::file_not_found(format!(
            "no composition at {index_path}"
        )));
    }
    let meta = std::fs::metadata(path)
        .map_err(|e| CoreUtilsError::os_error(format!("stat failed for {index_path}: {e}")))?;
    if meta.len() > MAX_HTML_BYTES {
        return Err(CoreUtilsError::value_error(
            "timeline QA composition exceeds HTML byte limit",
        ));
    }

    let mut fh = File::open(path)
        .map_err(|e| CoreUtilsError::os_error(format!("open failed for {index_path}: {e}")))?;
    let mut buf = Vec::new();
    fh.by_ref()
        .take(64 * 1024)
        .read_to_end(&mut buf)
        .map_err(|e| CoreUtilsError::os_error(format!("read failed for {index_path}: {e}")))?;
    let head = String::from_utf8_lossy(&buf);

    let mut width = payload.get("width").and_then(Value::as_i64).unwrap_or(0);
    let mut height = payload.get("height").and_then(Value::as_i64).unwrap_or(0);
    if width == 0 || height == 0 {
        let re_w = Regex::new(r#"data-width="(\d+)""#)
            .map_err(|e| CoreUtilsError::runtime_error(e.to_string()))?;
        let re_h = Regex::new(r#"data-height="(\d+)""#)
            .map_err(|e| CoreUtilsError::runtime_error(e.to_string()))?;
        if width == 0 {
            width = re_w
                .captures(&head)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(1080);
        }
        if height == 0 {
            height = re_h
                .captures(&head)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<i64>().ok())
                .unwrap_or(1440);
        }
    }

    let duration_provided = payload
        .get("duration_s_provided")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let duration_s: f64 = if !duration_provided {
        let re_d = Regex::new(r#"data-duration=["']([^"']+)["']"#)
            .map_err(|e| CoreUtilsError::runtime_error(e.to_string()))?;
        let raw_d = re_d
            .captures(&head)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str())
            .ok_or_else(|| CoreUtilsError::value_error("composition has no render duration"))?;
        raw_d.trim().parse::<f64>().map_err(|_| {
            CoreUtilsError::value_error("timeline QA requires samples and a finite render duration")
        })?
    } else {
        match payload.get("duration_s").and_then(Value::as_f64) {
            Some(v) => v,
            None => {
                // NaN/Inf sanitized to null or non-numeric duration
                return Err(CoreUtilsError::value_error(
                    "timeline QA requires samples and a finite render duration",
                ));
            }
        }
    };

    let raw_points = payload
        .get("progresses")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            CoreUtilsError::value_error("timeline QA requires samples and a finite render duration")
        })?;
    let mut points: Vec<f64> = Vec::with_capacity(raw_points.len());
    for item in raw_points {
        if points.len() >= MAX_SAMPLES {
            return Err(CoreUtilsError::value_error(format!(
                "timeline QA exceeds {MAX_SAMPLES} samples"
            )));
        }
        let point = match item.as_f64() {
            Some(v) if v.is_finite() && (0.0..=1.0).contains(&v) => v,
            _ => {
                return Err(CoreUtilsError::value_error(
                    "timeline progress must be finite and within 0..1",
                ));
            }
        };
        points.push(point);
    }

    if points.is_empty() || !duration_s.is_finite() || duration_s <= 0.0 || duration_s > 3600.0 {
        return Err(CoreUtilsError::value_error(
            "timeline QA requires samples and a finite render duration",
        ));
    }
    if !(1..=4096).contains(&width)
        || !(1..=4096).contains(&height)
        || width.saturating_mul(height) > MAX_FRAME_PIXELS
    {
        return Err(CoreUtilsError::value_error(
            "timeline QA frame exceeds the finite geometry limit",
        ));
    }

    let timeout_ms = payload
        .get("timeout_ms")
        .and_then(Value::as_i64)
        .unwrap_or(20_000)
        .clamp(1000, 120_000);
    let settle_ms = payload
        .get("settle_ms")
        .and_then(Value::as_i64)
        .unwrap_or(120)
        .clamp(0, 1000);

    let mut tile_w = width.min(540);
    let mut tile_h = ((height as f64) * (tile_w as f64) / (width as f64))
        .round_ties_even()
        .max(1.0) as i64;
    let n = points.len() as i64;
    let sheet_pixels = (n * tile_w + (n - 1) * GUTTER) * (tile_h + LABEL_HEIGHT);
    if sheet_pixels > MAX_FRAME_PIXELS {
        let scale = ((MAX_FRAME_PIXELS as f64) / (sheet_pixels as f64)).sqrt() * 0.95;
        tile_w = (((tile_w as f64) * scale) as i64).max(1);
        tile_h = ((height as f64) * (tile_w as f64) / (width as f64))
            .round_ties_even()
            .max(1.0) as i64;
    }

    let sheet_width = n * tile_w + (n - 1) * GUTTER;
    let sheet_height = tile_h + LABEL_HEIGHT;
    let dur_label = fmt_py_g(duration_s);

    let tiles: Vec<Value> = points
        .iter()
        .enumerate()
        .map(|(i, &point)| {
            let seconds = point * duration_s;
            let x = (i as i64) * (tile_w + GUTTER);
            json!({
                "point": point,
                "seconds": seconds,
                "x": x,
                "label_x": x + 12,
                "label_y": 13,
                "paste_y": LABEL_HEIGHT,
                "label": format!("{seconds:.2}s / {dur_label}s"),
            })
        })
        .collect();

    Ok(json!({
        "index_path": index_path,
        "width": width,
        "height": height,
        "duration_s": duration_s,
        "timeout_ms": timeout_ms,
        "settle_ms": settle_ms,
        "tile_w": tile_w,
        "tile_h": tile_h,
        "label_h": LABEL_HEIGHT,
        "gutter": GUTTER,
        "sheet_width": sheet_width,
        "sheet_height": sheet_height,
        "background": SHEET_BG,
        "max_frame_bytes": MAX_FRAME_BYTES,
        "seek_js": SEEK_JS,
        "readiness_race_js": readiness_race_js(),
        "tiles": tiles,
    }))
}

pub fn op_check_readiness(payload: &Value) -> CoreUtilsResult<Value> {
    let readiness = payload.get("readiness").and_then(Value::as_object);
    let extract_list = |key: &str| -> Vec<String> {
        readiness
            .and_then(|m| m.get(key))
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .take(4)
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let font_failures = extract_list("fontFailures");
    let image_failures = extract_list("imageFailures");
    if !font_failures.is_empty() || !image_failures.is_empty() {
        let mut details: Vec<String> = Vec::new();
        if !font_failures.is_empty() {
            details.push(format!("fonts={}", font_failures.join(", ")));
        }
        if !image_failures.is_empty() {
            details.push(format!("images={}", image_failures.join(", ")));
        }
        return Err(CoreUtilsError::runtime_error(format!(
            "timeline assets not render-ready: {}",
            details.join("; ")
        )));
    }
    let images = readiness
        .and_then(|m| m.get("images"))
        .and_then(Value::as_i64)
        .unwrap_or(0);
    Ok(json!({"images": images}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fmt_py_g() {
        assert_eq!(fmt_py_g(10.0), "10");
        assert_eq!(fmt_py_g(5.0), "5");
        assert_eq!(fmt_py_g(2.5), "2.5");
        assert_eq!(fmt_py_g(3600.0), "3600");
        assert_eq!(fmt_py_g(0.125), "0.125");
    }

    #[test]
    fn test_prepare_plan_bounds_and_geometry() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-ds-tqa-test-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let index = dir.join("index.html");
        std::fs::write(
            &index,
            r#"<div data-composition-id="main" data-duration="10" data-width="320" data-height="180"></div>"#,
        )
        .unwrap();

        let plan = op_prepare_plan(&json!({
            "index_path": index.to_str().unwrap(),
            "width": 0,
            "height": 0,
            "progresses": [0.4, 0.6],
            "settle_ms": 0,
            "timeout_ms": 20000,
            "duration_s_provided": false,
            "duration_s": null,
        }))
        .unwrap();
        assert_eq!(plan["width"], 320);
        assert_eq!(plan["height"], 180);
        assert_eq!(plan["sheet_width"], 2 * 320 + 12);
        assert_eq!(plan["sheet_height"], 180 + 42);
        assert_eq!(plan["tiles"][0]["label"], "4.00s / 10s");

        // Reject invalid progresses & duration
        assert!(op_prepare_plan(&json!({
            "index_path": index.to_str().unwrap(),
            "width": 100, "height": 100,
            "progresses": [null],
            "duration_s_provided": false,
        }))
        .is_err());

        assert!(op_prepare_plan(&json!({
            "index_path": index.to_str().unwrap(),
            "width": 100, "height": 100,
            "progresses": [0.5],
            "duration_s_provided": true,
            "duration_s": 3601.0,
        }))
        .is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_check_readiness_failures() {
        let err = op_check_readiness(&json!({
            "readiness": {"fontFailures": ["MiSans"], "imageFailures": [], "images": 1}
        }))
        .unwrap_err();
        assert_eq!(err.error_type, "RuntimeError");
        assert!(err.message.contains("fonts=MiSans"));
    }
}
