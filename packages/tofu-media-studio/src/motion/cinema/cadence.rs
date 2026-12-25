//! Video frame decoding, AI-generated clip cadence/judder detection, and anchor
//! crest drift contact-sheet generation (pure-Rust port of `analysis/cadence`
//! + `gen/clipcheck`, with unified phase indexing so callers never hit the
//!   `(q - 1) % 4` off-by-one bug).

use std::io;
use std::path::Path;
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::anchor_lock::{detect_anchor, AnchorHint, AnchorMode};
use super::flow::compute_dense_flow;
use super::image_ops::{
    compose_grid, decode_image, draw_label, draw_line, load_rgb_f32, median_f64, percentile,
    resize_rgb, save_rgb_f32, RgbF32,
};
use super::{
    run_command_bounded, run_command_bounded_with_stdout, MEDIA_PROBE_TIMEOUT,
    PIPE_CAPTURE_MAX_BYTES, RAW_VIDEO_CAPTURE_MAX_BYTES,
};

const CADENCE_W: usize = 480;
const CADENCE_H: usize = 270;
/// 30->24 fps pulldown drops 1 of every 5 frames, yielding a 4-frame period
/// whose doubled step exceeds 1.35x its 4 immediate neighbors.
pub const JUDDER_RATIO_THRESHOLD: f64 = 1.35;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CadenceStatus {
    Even,
    DropFrameJudder,
    SpeedDrift,
    TooShort,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CadenceReport {
    pub frame_count: usize,
    pub median_step_px: f64,
    /// Per-phase (`n % 4`, where step `n -> n+1` is indexed by `n`) median
    /// neighbor-normalized displacement ratios.
    pub phase_ratios_by_src_mod4: [f64; 4],
    pub max_phase_ratio: f64,
    pub min_phase_ratio: f64,
    pub status: CadenceStatus,
    /// Exact `n % 4` source frame index whose step `n -> n+1` is the doubled
    /// jump step. Pass directly to `retime::retime_drop_frame` / `fill_gaps`
    /// without subtracting 1.
    pub jump_frame_mod4: Option<usize>,
    /// Per-pair step magnitudes (length `frame_count - 1`) in 480x270 pixels.
    pub pair_steps_px: Vec<f64>,
    pub recommendation: String,
}

/// Decode all frames of a video file via `ffmpeg` at `(dst_w, dst_h)` (or source
/// size when `dst_size` is `None`).
pub fn decode_video_frames(
    ffmpeg: &Path,
    video_path: &Path,
    dst_size: Option<(usize, usize)>,
) -> io::Result<Vec<RgbF32>> {
    decode_selected_video_frames(ffmpeg, video_path, dst_size, VideoFrames::All)
}

#[derive(Clone, Copy)]
pub(super) enum VideoFrames {
    All,
    One(usize),
    ValidateOnly,
}

#[derive(Clone, Copy)]
struct Rgb24Capture {
    width: usize,
    height: usize,
    frame_bytes: usize,
    selection: VideoFrames,
}

impl Rgb24Capture {
    fn new(width: usize, height: usize, selection: VideoFrames) -> io::Result<Self> {
        let frame_bytes = width
            .checked_mul(height)
            .and_then(|n| n.checked_mul(3))
            .filter(|&n| n > 0)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "invalid RGB24 frame size")
            })?;
        Ok(Self {
            width,
            height,
            frame_bytes,
            selection,
        })
    }

    fn collect(self, out: &mut Vec<u8>, mut offset: usize, mut chunk: &[u8]) {
        match self.selection {
            VideoFrames::All => out.extend_from_slice(chunk),
            VideoFrames::ValidateOnly => {}
            VideoFrames::One(index) => {
                // Reuse one buffer until the requested frame. Short clips hold
                // their final frame. Pipe reads can split or span frames.
                while !chunk.is_empty() && offset / self.frame_bytes <= index {
                    let within = offset % self.frame_bytes;
                    if within == 0 {
                        out.clear();
                    }
                    let take = chunk.len().min(self.frame_bytes - within);
                    out.extend_from_slice(&chunk[..take]);
                    offset += take;
                    chunk = &chunk[take..];
                }
            }
        }
    }

    fn decode(self, retained: &[u8], stream_bytes: usize) -> io::Result<Vec<RgbF32>> {
        if stream_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decoded video produced zero frames",
            ));
        }
        if stream_bytes % self.frame_bytes != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "decoded video ended with a partial RGB24 frame",
            ));
        }
        retained
            .chunks_exact(self.frame_bytes)
            .map(|chunk| RgbF32::from_raw_rgb24(self.width, self.height, chunk))
            .collect()
    }
}

pub(super) fn decode_selected_video_frames(
    ffmpeg: &Path,
    video_path: &Path,
    dst_size: Option<(usize, usize)>,
    selection: VideoFrames,
) -> io::Result<Vec<RgbF32>> {
    // Probe dimensions first when caller wants native resolution.
    let (w, h) = match dst_size {
        Some((w, h)) => (w, h),
        None => probe_video_dimensions(ffmpeg, video_path)?,
    };
    let capture = Rgb24Capture::new(w, h, selection)?;
    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-v", "error", "-nostdin", "-i"]).arg(video_path);
    if dst_size.is_some() {
        cmd.args(["-vf", &format!("scale={w}:{h}:flags=area")]);
    }
    cmd.args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"]);
    let output = run_command_bounded_with_stdout(
        &mut cmd,
        MEDIA_PROBE_TIMEOUT,
        RAW_VIDEO_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::decode_video_frames",
        move |out, offset, chunk| capture.collect(out, offset, chunk),
    )?;
    if !output.status.success() {
        let suffix = if output.stderr_truncated {
            " [truncated]"
        } else {
            ""
        };
        return Err(io::Error::other(format!(
            "ffmpeg decode failed: {}{suffix}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    if output.stdout_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("ffmpeg decoded video exceeded {RAW_VIDEO_CAPTURE_MAX_BYTES} byte limit"),
        ));
    }
    capture.decode(&output.stdout, output.stdout_bytes)
}

/// Load a sorted directory of PNG/JPG frames (`000.png`, `001.png`, ...).
pub fn load_frame_sequence(dir: &Path) -> io::Result<Vec<RgbF32>> {
    load_selected_frame_sequence(dir, VideoFrames::All)
}

pub(super) fn load_selected_frame_sequence(
    dir: &Path,
    selection: VideoFrames,
) -> io::Result<Vec<RgbF32>> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase);
        if matches!(ext.as_deref(), Some("png" | "jpg" | "jpeg")) && path.metadata()?.is_file() {
            paths.push(path);
        }
    }
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "frame directory '{}' contains no readable frames",
                dir.display()
            ),
        ));
    }
    paths.sort();
    let keep = match selection {
        VideoFrames::All => 0..paths.len(),
        VideoFrames::One(index) => {
            let index = index.min(paths.len() - 1);
            index..index + 1
        }
        VideoFrames::ValidateOnly => 0..0,
    };
    let mut frames = Vec::with_capacity(keep.len());
    for (index, path) in paths.into_iter().enumerate() {
        if keep.contains(&index) {
            frames.push(load_rgb_f32(&path)?);
        } else {
            // Decode past the selected frame to catch corrupt pixels even when
            // the header is valid. Only retained frames need RGB f32 conversion.
            decode_image(&path)?;
        }
    }
    Ok(frames)
}

pub(super) fn probe_video_dimensions(
    ffmpeg: &Path,
    video_path: &Path,
) -> io::Result<(usize, usize)> {
    let ffprobe = ffmpeg
        .parent()
        .map(|d| d.join("ffprobe"))
        .filter(|p| p.is_file())
        .unwrap_or_else(|| Path::new("ffprobe").to_path_buf());
    let mut cmd = Command::new(ffprobe);
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=width,height",
        "-of",
        "csv=p=0:s=x",
    ])
    .arg(video_path);
    let out = run_command_bounded(
        &mut cmd,
        MEDIA_PROBE_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::probe_video_dimensions",
    )?;
    if !out.status.success() {
        return Err(io::Error::other("ffprobe failed to read video dimensions"));
    }
    if out.stdout_truncated {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "ffprobe output exceeded capture limit",
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let trimmed = text.trim();
    let (ws, hs) = trimmed
        .split_once('x')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "unexpected ffprobe output"))?;
    let w = ws
        .parse::<usize>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid video width"))?;
    let h = hs
        .parse::<usize>()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid video height"))?;
    Ok((w, h))
}

/// Analyze frame-to-frame optical flow cadence across an in-memory frame sequence.
/// Phase `q` directly labels source frame `n % 4` whose forward step `n -> n+1`
/// is measured — matching `retime::retime_drop_frame` and `retime::retime_fill_gaps`
/// 1:1 with zero offset arithmetic required.
pub fn analyze_frames_cadence(frames: &[RgbF32]) -> CadenceReport {
    if frames.len() < 6 {
        return CadenceReport {
            frame_count: frames.len(),
            median_step_px: 0.0,
            phase_ratios_by_src_mod4: [1.0; 4],
            max_phase_ratio: 1.0,
            min_phase_ratio: 1.0,
            status: CadenceStatus::TooShort,
            jump_frame_mod4: None,
            pair_steps_px: Vec::new(),
            recommendation: "Clip has fewer than 6 frames; cadence analysis requires >= 6 frames."
                .to_owned(),
        };
    }

    let grays: Vec<_> = frames
        .iter()
        .map(|f| {
            if f.width > CADENCE_W || f.height > CADENCE_H {
                resize_rgb(f, CADENCE_W, CADENCE_H).to_luma()
            } else {
                f.to_luma()
            }
        })
        .collect();

    let mut steps = Vec::with_capacity(grays.len() - 1);
    for k in 0..(grays.len() - 1) {
        let flow = compute_dense_flow(&grays[k], &grays[k + 1]);
        let mags = flow.magnitude_map();
        let p90 = percentile(&mags.data, 90.0);
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for &m in &mags.data {
            if m >= p90 {
                sum += m as f64;
                count += 1;
            }
        }
        steps.push(if count > 0 { sum / count as f64 } else { 0.0 });
    }

    let median_step = median_f64(&steps);
    let mut ratios = Vec::with_capacity(steps.len());
    for i in 0..steps.len() {
        let mut nb_sum = 0.0f64;
        let mut nb_cnt = 0usize;
        for &v in steps.iter().take(i).skip(i.saturating_sub(2)) {
            nb_sum += v;
            nb_cnt += 1;
        }
        for &val in steps.iter().skip(i + 1).take(2) {
            nb_sum += val;
            nb_cnt += 1;
        }
        let nb_mean = if nb_cnt > 0 {
            (nb_sum / nb_cnt as f64).max(1e-3)
        } else {
            1e-3
        };
        ratios.push(steps[i] / nb_mean);
    }

    // Index `i` is the step `i -> i + 1`, so `i % 4` IS directly `jump_frame_mod4`!
    let mut phase_ratios = [1.0f64; 4];
    for (q, slot) in phase_ratios.iter_mut().enumerate() {
        let bucket: Vec<f64> = ratios
            .iter()
            .enumerate()
            .filter(|(i, _)| i % 4 == q)
            .map(|(_, &r)| r)
            .collect();
        if !bucket.is_empty() {
            *slot = median_f64(&bucket);
        }
    }

    let mut best_q = 0usize;
    let mut max_r = f64::NEG_INFINITY;
    let mut min_r = f64::INFINITY;
    for (q, &r) in phase_ratios.iter().enumerate() {
        if r > max_r {
            max_r = r;
            best_q = q;
        }
        if r < min_r {
            min_r = r;
        }
    }

    let high_phases = phase_ratios.iter().filter(|&&r| r > 1.25).count();
    let (status, jump_mod4, recommendation) = if median_step < 0.15 {
        (
            CadenceStatus::Even,
            None,
            "Near-static clip (median step < 0.15 px); no retiming needed.".to_owned(),
        )
    } else if max_r > JUDDER_RATIO_THRESHOLD && high_phases == 1 {
        (
            CadenceStatus::DropFrameJudder,
            Some(best_q),
            format!(
                "Detected 30->24 drop-frame judder at source frame n % 4 == {best_q} (ratio {max_r:.2}x). Run cinema_retime_clip with mode='drop_frame' (rigid) or 'fill_gaps' (non-rigid) and jump_frame_mod4={best_q}."
            ),
        )
    } else if max_r > JUDDER_RATIO_THRESHOLD || (max_r - min_r) > 0.35 {
        (
            CadenceStatus::SpeedDrift,
            Some(best_q),
            format!(
                "Detected uneven speed swing (phase ratios {:.2}..{:.2}). Run cinema_retime_clip with mode='even_speed' on a rigid motion band.",
                min_r, max_r
            ),
        )
    } else {
        (
            CadenceStatus::Even,
            None,
            format!(
                "Smooth cadence (phase ratios {:.2}..{:.2}); safe to use directly.",
                min_r, max_r
            ),
        )
    };

    CadenceReport {
        frame_count: frames.len(),
        median_step_px: (median_step * 1000.0).round() / 1000.0,
        phase_ratios_by_src_mod4: [
            (phase_ratios[0] * 1000.0).round() / 1000.0,
            (phase_ratios[1] * 1000.0).round() / 1000.0,
            (phase_ratios[2] * 1000.0).round() / 1000.0,
            (phase_ratios[3] * 1000.0).round() / 1000.0,
        ],
        max_phase_ratio: (max_r * 1000.0).round() / 1000.0,
        min_phase_ratio: (min_r * 1000.0).round() / 1000.0,
        status,
        jump_frame_mod4: jump_mod4,
        pair_steps_px: steps
            .into_iter()
            .map(|v| (v * 1000.0).round() / 1000.0)
            .collect(),
        recommendation,
    }
}

/// Inspect a clip (video file or frame directory) for BOTH cadence judder AND
/// anchor-line drift, writing an 8-tile annotated contact sheet with cyan anchor line.
pub fn check_clip_full(
    ffmpeg: &Path,
    clip_path: &Path,
    anchor_mode: AnchorMode,
    target_y: f64,
    crest_window: [f64; 2],
    sheet_out: Option<&Path>,
) -> io::Result<Value> {
    let frames = if clip_path.is_dir() {
        load_frame_sequence(clip_path)?
    } else {
        decode_video_frames(ffmpeg, clip_path, Some((CADENCE_W, CADENCE_H)))?
    };
    if frames.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "clip contains no readable frames",
        ));
    }
    let cadence = analyze_frames_cadence(&frames);
    let hint = AnchorHint {
        crest_range: crest_window,
        sag_range: [-0.05, 0.60],
    };

    let mut crest_series = Vec::new();
    let mut max_drift_pct = 0.0f64;
    let mut f0_crest: Option<f64> = None;
    let mut j = 0usize;
    while j < frames.len() {
        let det = detect_anchor(&frames[j], anchor_mode.clone(), Some(&hint));
        let vy = det.vertex_y;
        let base = *f0_crest.get_or_insert(vy);
        let drift_from_target = (vy - target_y).abs() * 100.0;
        let drift_from_f0 = (vy - base).abs() * 100.0;
        max_drift_pct = max_drift_pct.max(drift_from_target);
        crest_series.push(json!({
            "frame": j,
            "vertex_y": (vy * 1000.0).round() / 1000.0,
            "drift_from_target_pct": (drift_from_target * 100.0).round() / 100.0,
            "drift_from_f0_pct": (drift_from_f0 * 100.0).round() / 100.0,
        }));
        j += 4;
    }

    let mut sheet_path_str = String::new();
    if let Some(out) = sheet_out {
        let n = frames.len();
        let tile_count = 8.min(n);
        let mut tiles = Vec::with_capacity(tile_count);
        let stem = clip_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("clip");
        for k in 0..tile_count {
            let idx = if tile_count <= 1 {
                0
            } else {
                ((k as f64 / (tile_count - 1) as f64) * (n - 1) as f64).round() as usize
            };
            let mut tile = resize_rgb(&frames[idx], CADENCE_W, CADENCE_H);
            let ty = (target_y * CADENCE_H as f64).round() as i32;
            draw_line(
                &mut tile,
                0,
                ty,
                CADENCE_W as i32 - 1,
                ty,
                [0.0, 1.0, 1.0],
                1,
            );
            draw_label(
                &mut tile,
                6,
                6,
                &format!("{} F{:03}", stem, idx),
                1,
                [1.0, 0.95, 0.0],
            );
            tiles.push(tile);
        }
        let grid = compose_grid(&tiles, 4.min(tile_count));
        save_rgb_f32(&grid, out, 85)?;
        sheet_path_str = out.to_string_lossy().into_owned();
    }

    Ok(json!({
        "ok": true,
        "clip": clip_path.to_string_lossy(),
        "frames": frames.len(),
        "target_y": target_y,
        "max_anchor_drift_pct": (max_drift_pct * 100.0).round() / 100.0,
        "crest_every_4_frames": crest_series,
        "cadence": cadence,
        "contact_sheet": sheet_path_str,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::{read_pipe_bounded_and_drain, PipeOutput};
    use super::{Rgb24Capture, VideoFrames};
    use std::io::Read;

    fn capture(
        raw: &[u8],
        split: usize,
        limit: usize,
        selection: VideoFrames,
    ) -> (Rgb24Capture, PipeOutput) {
        let mut input = raw[..split].chain(&raw[split..]);
        let capture = Rgb24Capture::new(1, 1, selection).unwrap();
        let output = read_pipe_bounded_and_drain(&mut input, limit, |out, offset, chunk| {
            capture.collect(out, offset, chunk);
        })
        .unwrap();
        assert_eq!(input.read(&mut [0]).unwrap(), 0);
        (capture, output)
    }

    #[test]
    fn video_preview_rejects_partial_rgb24_frame_after_requested_frame() {
        for selection in [
            VideoFrames::One(0),
            VideoFrames::ValidateOnly,
            VideoFrames::All,
        ] {
            let (capture, output) = capture(b"RGBx", 3, 4, selection);
            let err = capture.decode(&output.data, output.bytes).unwrap_err();
            assert!(err.to_string().contains("partial RGB24 frame"));
            assert!(capture.decode(&[], 0).is_err());
        }
    }

    #[test]
    fn video_preview_matches_full_decode_at_every_pipe_split_and_holds_last_frame() {
        let raw = b"ABCDEFGHIJKL";
        let (all, output) = capture(raw, 0, raw.len(), VideoFrames::All);
        let frames = all.decode(&output.data, output.bytes).unwrap();
        assert_eq!(frames.len(), 4);
        for split in 0..=raw.len() {
            for index in [0, 1, 2, 3, 4, usize::MAX] {
                let (one, output) = capture(raw, split, raw.len(), VideoFrames::One(index));
                assert_eq!(output.data.len(), 3);
                let selected = one.decode(&output.data, output.bytes).unwrap();
                assert_eq!(selected.len(), 1);
                assert_eq!(selected[0].data, frames[index.min(3)].data);
            }
        }
    }

    #[test]
    fn video_preview_counts_discarded_bytes_towards_the_decode_limit() {
        let raw = b"AAABBBCCCDDD";
        for (selection, expected) in [
            (VideoFrames::One(1), &b"BBB"[..]),
            (VideoFrames::ValidateOnly, &b""[..]),
        ] {
            for limit in [9, raw.len()] {
                let (_, output) = capture(raw, 5, limit, selection);
                assert_eq!(output.bytes, limit);
                assert_eq!(output.truncated, limit < raw.len());
                assert_eq!(output.data, expected);
            }
        }
    }
}
