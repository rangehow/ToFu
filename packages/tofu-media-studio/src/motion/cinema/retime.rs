//! 3-mode optical-flow clip retimer (`drop_frame`, `even_speed`, `fill_gaps`)
//! with built-in automatic post-retime cadence self-verification.
//!
//! Pure-Rust port of `zahT3/china/gen/{retime, evenspeed, fillgaps}`:
//! - `drop_frame`: removes 30->24 fps periodic drop-frame judder via virtual 30fps
//!   timestamps and bidirectional optical flow resampling at uniform 1.25 steps.
//! - `even_speed`: measures motion inside a rigid ROI band `[y0, y1, x0, x1]` and
//!   resamples at constant cumulative displacement (cures drifting speed swings).
//! - `fill_gaps`: keeps EVERY real frame at 0.8x speed and rebuilds ONLY the
//!   dropped midpoint frames using a forward-backward flow consistency trust mask
//!   so non-rigid motion (galloping legs, waving hands) never ghosts.

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cadence::{analyze_frames_cadence, decode_video_frames, CadenceReport, CadenceStatus};
use super::flow::{compute_dense_flow, forward_backward_error, warp_rgb_by_flow, FlowField};
use super::image_ops::{
    apply_print_grade, gaussian_blur_gray, median_f64, resize_rgb, save_rgb_f32, GrayF32, RgbF32,
};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RetimeMode {
    DropFrame,
    EvenSpeed,
    FillGaps,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetimeConfig {
    pub mode: RetimeMode,
    pub first_frame: usize,
    pub count: usize,
    /// Required for `drop_frame` / `fill_gaps` when not auto-detected: the exact
    /// source frame index `n % 4` whose step `n -> n+1` is doubled.
    pub jump_frame_mod4: Option<usize>,
    /// Required for `even_speed`: `[y0, y1, x0, x1]` in source-clip pixel coordinates
    /// (or normalized `[0..1]` when all values <= 1.0).
    pub band: Option<[f64; 4]>,
    /// Optional target displacement (px/frame) for `even_speed`; defaults to clip mean.
    pub speed_px_per_frame: Option<f64>,
    pub output_width: usize,
    pub output_height: usize,
    pub apply_grade: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RetimeOutcome {
    pub mode: RetimeMode,
    pub jump_frame_mod4_used: Option<usize>,
    pub frames_written: usize,
    pub verified_even: bool,
    pub post_cadence: CadenceReport,
    pub warning: Option<String>,
}

fn cached_flow<'a>(
    cache: &'a mut BTreeMap<(usize, usize), FlowField>,
    grays: &[GrayF32],
    a: usize,
    b: usize,
) -> &'a FlowField {
    cache
        .entry((a, b))
        .or_insert_with(|| compute_dense_flow(&grays[a], &grays[b]))
}

/// Retime an in-memory frame sequence and run mandatory post-retime cadence verification.
pub fn retime_frames(
    source_frames: &[RgbF32],
    cfg: &RetimeConfig,
) -> io::Result<(Vec<RgbF32>, RetimeOutcome)> {
    if source_frames.len() < 4 || cfg.count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "retime requires at least 4 source frames and count >= 1",
        ));
    }
    if cfg.first_frame >= source_frames.len() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "first_frame {} out of range (clip has {} frames)",
                cfg.first_frame,
                source_frames.len()
            ),
        ));
    }

    // Auto-detect jump_frame_mod4 if caller omitted it for drop_frame / fill_gaps.
    let jump_mod4 = match cfg.mode {
        RetimeMode::DropFrame | RetimeMode::FillGaps => match cfg.jump_frame_mod4 {
            Some(jp) => Some(jp % 4),
            None => {
                let diag = analyze_frames_cadence(source_frames);
                Some(diag.jump_frame_mod4.unwrap_or(1) % 4)
            }
        },
        RetimeMode::EvenSpeed => None,
    };

    let grays: Vec<GrayF32> = source_frames.iter().map(RgbF32::to_luma).collect();
    let mut flow_cache: BTreeMap<(usize, usize), FlowField> = BTreeMap::new();
    let mut rebuilt = Vec::with_capacity(cfg.count);

    match cfg.mode {
        RetimeMode::DropFrame => {
            let jp = jump_mod4.unwrap_or(1);
            let mut source_time: BTreeMap<usize, f64> = BTreeMap::new();
            source_time.insert(cfg.first_frame, 0.0);
            let mut n = cfg.first_frame;
            let needed = (cfg.count.saturating_sub(1) as f64) * 1.25 + 1e-6;
            while source_time[&n] < needed && n + 1 < source_frames.len() {
                let step = if n % 4 == jp { 2.0 } else { 1.0 };
                source_time.insert(n + 1, source_time[&n] + step);
                n += 1;
            }
            for t in 0..cfg.count {
                let u = t as f64 * 1.25;
                let (&src_idx, &src_t) = source_time
                    .iter()
                    .rev()
                    .find(|(_, &st)| st <= u + 1e-9)
                    .unwrap_or((&cfg.first_frame, &0.0));
                let frame = if (src_t - u).abs() < 1e-6 || !source_time.contains_key(&(src_idx + 1))
                {
                    source_frames[src_idx].clone()
                } else {
                    let next_t = source_time[&(src_idx + 1)];
                    let alpha = ((u - src_t) / (next_t - src_t).max(1e-6)).clamp(0.0, 1.0) as f32;
                    let fab = cached_flow(&mut flow_cache, &grays, src_idx, src_idx + 1).clone();
                    let fba = cached_flow(&mut flow_cache, &grays, src_idx + 1, src_idx).clone();
                    let wa = warp_rgb_by_flow(&source_frames[src_idx], &fab, alpha);
                    let wb = warp_rgb_by_flow(&source_frames[src_idx + 1], &fba, 1.0 - alpha);
                    blend_rgb(&wa, &wb, alpha)
                };
                rebuilt.push(finish_retimed_frame(
                    &frame,
                    cfg.output_width,
                    cfg.output_height,
                    cfg.apply_grade,
                ));
            }
        }
        RetimeMode::EvenSpeed => {
            let h = source_frames[0].height;
            let w = source_frames[0].width;
            let [ry0, ry1, rx0, rx1] = resolve_band(cfg.band, w, h);
            let mut steps = Vec::with_capacity(source_frames.len() - 1);
            for k in 0..(source_frames.len() - 1) {
                let fl = cached_flow(&mut flow_cache, &grays, k, k + 1);
                let mut band_u = Vec::new();
                for y in ry0..ry1 {
                    for x in rx0..rx1 {
                        let (u, v) = fl.get(x, y);
                        band_u.push(u.hypot(v) as f64);
                    }
                }
                steps.push(median_f64(&band_u));
            }
            let mut cum = Vec::with_capacity(source_frames.len());
            let mut acc = 0.0f64;
            cum.push(acc);
            for &s in &steps {
                acc += s.abs();
                cum.push(acc);
            }
            let total_d = *cum.last().unwrap_or(&0.0);
            let speed = cfg.speed_px_per_frame.unwrap_or_else(|| {
                if source_frames.len() > 1 {
                    total_d / (source_frames.len() - 1) as f64
                } else {
                    1.0
                }
            });
            for t in 0..cfg.count {
                let target = cum[cfg.first_frame] + (t as f64) * speed;
                let mut idx = cum.partition_point(|&v| v <= target).saturating_sub(1);
                idx = idx.min(source_frames.len() - 2);
                let span = (cum[idx + 1] - cum[idx]).max(1e-6);
                let alpha = ((target - cum[idx]) / span).clamp(0.0, 1.0) as f32;
                let frame = if alpha < 0.02 {
                    source_frames[idx].clone()
                } else if alpha > 0.98 {
                    source_frames[idx + 1].clone()
                } else {
                    let fab = cached_flow(&mut flow_cache, &grays, idx, idx + 1).clone();
                    let fba = cached_flow(&mut flow_cache, &grays, idx + 1, idx).clone();
                    let wa = warp_rgb_by_flow(&source_frames[idx], &fab, alpha);
                    let wb = warp_rgb_by_flow(&source_frames[idx + 1], &fba, 1.0 - alpha);
                    blend_rgb(&wa, &wb, alpha)
                };
                rebuilt.push(finish_retimed_frame(
                    &frame,
                    cfg.output_width,
                    cfg.output_height,
                    cfg.apply_grade,
                ));
            }
        }
        RetimeMode::FillGaps => {
            let jp = jump_mod4.unwrap_or(1);
            let mut source_tick: BTreeMap<usize, usize> = BTreeMap::new();
            let mut at_tick: BTreeMap<usize, usize> = BTreeMap::new();
            source_tick.insert(cfg.first_frame, 0);
            at_tick.insert(0, cfg.first_frame);
            let mut n = cfg.first_frame;
            while source_tick[&n] < cfg.count && n + 1 < source_frames.len() {
                let step = if n % 4 == jp { 2 } else { 1 };
                let tick = source_tick[&n] + step;
                source_tick.insert(n + 1, tick);
                at_tick.insert(tick, n + 1);
                n += 1;
            }
            for t in 0..cfg.count {
                let frame = if let Some(&real_idx) = at_tick.get(&t) {
                    source_frames[real_idx].clone()
                } else if let (Some(&a), Some(&b)) = (
                    t.checked_sub(1).and_then(|p| at_tick.get(&p)),
                    at_tick.get(&(t + 1)),
                ) {
                    let fab = cached_flow(&mut flow_cache, &grays, a, b).clone();
                    let fba = cached_flow(&mut flow_cache, &grays, b, a).clone();
                    let wa = warp_rgb_by_flow(&source_frames[a], &fab, 0.5);
                    let wb = warp_rgb_by_flow(&source_frames[b], &fba, 0.5);
                    // Forward-backward flow consistency trust map prevents limb ghosting.
                    let fb_err = forward_backward_error(&fab, &fba);
                    let mut trust = GrayF32::zeros(fb_err.width, fb_err.height);
                    for y in 0..fb_err.height {
                        for x in 0..fb_err.width {
                            let (u, v) = fab.get(x, y);
                            let e = fb_err.sample_reflect(x as f32 - 0.5 * u, y as f32 - 0.5 * v);
                            trust.set(x, y, (1.0 - (e - 1.5) / 3.0).clamp(0.0, 1.0));
                        }
                    }
                    let trust = gaussian_blur_gray(&trust, 2.0);
                    blend_rgb_with_trust(&wa, &wb, &trust)
                } else {
                    source_frames[cfg.first_frame].clone()
                };
                rebuilt.push(finish_retimed_frame(
                    &frame,
                    cfg.output_width,
                    cfg.output_height,
                    cfg.apply_grade,
                ));
            }
        }
    }

    // Mandatory post-retime cadence self-verification!
    let post_cadence = analyze_frames_cadence(&rebuilt);
    let verified_even = match post_cadence.status {
        CadenceStatus::Even | CadenceStatus::TooShort => true,
        CadenceStatus::DropFrameJudder | CadenceStatus::SpeedDrift => {
            post_cadence.max_phase_ratio <= 1.20 && post_cadence.min_phase_ratio >= 0.80
        }
    };
    let warning = if verified_even {
        None
    } else {
        Some(format!(
            "Post-retime cadence check did not converge cleanly (phase ratios {:?}). Inspect frames or switch to mode='even_speed'.",
            post_cadence.phase_ratios_by_src_mod4
        ))
    };

    let outcome = RetimeOutcome {
        mode: cfg.mode.clone(),
        jump_frame_mod4_used: jump_mod4,
        frames_written: rebuilt.len(),
        verified_even,
        post_cadence,
        warning,
    };
    Ok((rebuilt, outcome))
}

/// Retime a video file on disk into `out_dir/000.png ...`, returning the verified JSON receipt.
pub fn retime_clip_to_dir(
    ffmpeg: &Path,
    video_path: &Path,
    out_dir: &Path,
    cfg: &RetimeConfig,
) -> io::Result<Value> {
    let source = decode_video_frames(ffmpeg, video_path, None)?;
    let (frames, outcome) = retime_frames(&source, cfg)?;
    std::fs::create_dir_all(out_dir)?;
    for (idx, frame) in frames.iter().enumerate() {
        let path = out_dir.join(format!("{idx:03}.png"));
        save_rgb_f32(frame, &path, 92)?;
    }
    Ok(json!({
        "ok": outcome.verified_even,
        "output_dir": out_dir.to_string_lossy(),
        "outcome": outcome,
    }))
}

fn finish_retimed_frame(frame: &RgbF32, out_w: usize, out_h: usize, grade: bool) -> RgbF32 {
    let resized = if out_w > 0 && out_h > 0 && (frame.width != out_w || frame.height != out_h) {
        resize_rgb(frame, out_w, out_h)
    } else {
        frame.clone()
    };
    if grade {
        apply_print_grade(&resized, false, 1.0)
    } else {
        resized
    }
}

fn blend_rgb(a: &RgbF32, b: &RgbF32, alpha: f32) -> RgbF32 {
    let mut out = RgbF32::zeros(a.width, a.height);
    let inv = 1.0 - alpha;
    for i in 0..out.data.len() {
        out.data[i] = (inv * a.data[i] + alpha * b.data[i]).clamp(0.0, 1.0);
    }
    out
}

fn blend_rgb_with_trust(wa: &RgbF32, wb: &RgbF32, trust: &GrayF32) -> RgbF32 {
    let mut out = RgbF32::zeros(wa.width, wa.height);
    for y in 0..wa.height {
        for x in 0..wa.width {
            let t = trust.get(x, y);
            let pa = wa.get(x, y);
            let pb = wb.get(x, y);
            out.set(
                x,
                y,
                [
                    (t * (0.5 * pa[0] + 0.5 * pb[0]) + (1.0 - t) * pa[0]).clamp(0.0, 1.0),
                    (t * (0.5 * pa[1] + 0.5 * pb[1]) + (1.0 - t) * pa[1]).clamp(0.0, 1.0),
                    (t * (0.5 * pa[2] + 0.5 * pb[2]) + (1.0 - t) * pa[2]).clamp(0.0, 1.0),
                ],
            );
        }
    }
    out
}

fn resolve_band(band: Option<[f64; 4]>, w: usize, h: usize) -> [usize; 4] {
    let Some([y0, y1, x0, x1]) = band else {
        return [h / 4, (h * 3) / 4, w / 4, (w * 3) / 4];
    };
    let normalized = y0 <= 1.0 && y1 <= 1.0 && x0 <= 1.0 && x1 <= 1.0;
    let (py0, py1, px0, px1) = if normalized {
        (
            (y0.clamp(0.0, 1.0) * h as f64).round() as usize,
            (y1.clamp(0.0, 1.0) * h as f64).round() as usize,
            (x0.clamp(0.0, 1.0) * w as f64).round() as usize,
            (x1.clamp(0.0, 1.0) * w as f64).round() as usize,
        )
    } else {
        (
            (y0.max(0.0) as usize).min(h.saturating_sub(1)),
            (y1.max(0.0) as usize).min(h),
            (x0.max(0.0) as usize).min(w.saturating_sub(1)),
            (x1.max(0.0) as usize).min(w),
        )
    };
    [
        py0.min(h.saturating_sub(1)),
        py1.max(py0 + 1).min(h),
        px0.min(w.saturating_sub(1)),
        px1.max(px0 + 1).min(w),
    ]
}
