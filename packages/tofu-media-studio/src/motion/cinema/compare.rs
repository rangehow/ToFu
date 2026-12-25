//! A/B version comparison compositor supporting both stacked (top/bottom) and
//! side-by-side (left/right) layouts, aspect-preserving `contain`/`cover`/`stretch`
//! framing, live motion/cut bars, and optional synchronized audio passthrough.

use std::borrow::Cow;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cadence::{load_selected_frame_sequence, probe_video_dimensions, VideoFrames};
use super::compositor::{probe_av_qa, FrameRate};
use super::image_ops::{blit_rgb, draw_label, resize_rgb, RgbF32};
use super::showcase::Rgb24FramePipe;
use super::{
    format_bounded_stderr, run_command_with_stdin_bounded, MEDIA_RENDER_TIMEOUT,
    PIPE_CAPTURE_MAX_BYTES,
};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonLayout {
    #[default]
    Stacked,
    SideBySide,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonFitMode {
    #[default]
    Stretch,
    Contain,
    Cover,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonAudioSource {
    #[default]
    None,
    Prev,
    Curr,
}

#[derive(Clone, Debug)]
pub struct ComparisonOptions {
    pub layout: ComparisonLayout,
    pub split_ratio: f64,
    pub fit_mode: ComparisonFitMode,
    pub show_motion_bars: bool,
    pub show_labels: bool,
    pub divider_px: usize,
    pub bg_rgb: [f32; 3],
    pub audio_path: Option<PathBuf>,
    pub audio_from: ComparisonAudioSource,
    pub crf: u8,
}

impl Default for ComparisonOptions {
    fn default() -> Self {
        Self {
            layout: ComparisonLayout::Stacked,
            split_ratio: 0.5,
            fit_mode: ComparisonFitMode::Stretch,
            show_motion_bars: true,
            show_labels: true,
            divider_px: 2,
            bg_rgb: [0.04, 0.05, 0.08],
            audio_path: None,
            audio_from: ComparisonAudioSource::None,
            crf: 18,
        }
    }
}

/// Fit `src` into `(box_w, box_h)` using `Stretch`, `Contain` (letterbox/pillarbox
/// on `bg`), or `Cover` (aspect-preserving center crop).
pub(super) fn fit_rgb_into_box(
    src: &RgbF32,
    box_w: usize,
    box_h: usize,
    fit_mode: ComparisonFitMode,
    bg: [f32; 3],
) -> RgbF32 {
    if box_w == 0 || box_h == 0 {
        return RgbF32::zeros(box_w, box_h);
    }
    if src.width == box_w && src.height == box_h {
        return src.clone();
    }
    match fit_mode {
        ComparisonFitMode::Stretch => resize_rgb(src, box_w, box_h),
        ComparisonFitMode::Contain => {
            let sw = src.width.max(1) as f64;
            let sh = src.height.max(1) as f64;
            let s = (box_w as f64 / sw).min(box_h as f64 / sh);
            let rw = ((sw * s).round() as usize).clamp(1, box_w);
            let rh = ((sh * s).round() as usize).clamp(1, box_h);
            let resized = if src.width == rw && src.height == rh {
                Cow::Borrowed(src)
            } else {
                Cow::Owned(resize_rgb(src, rw, rh))
            };
            let mut out = RgbF32::zeros(box_w, box_h);
            for px in out.data.chunks_exact_mut(3) {
                px.copy_from_slice(&bg);
            }
            let ox = (box_w - rw) / 2;
            let oy = (box_h - rh) / 2;
            blit_rgb(&mut out, &resized, ox, oy);
            out
        }
        ComparisonFitMode::Cover => {
            let sw = src.width.max(1) as f64;
            let sh = src.height.max(1) as f64;
            let s = (box_w as f64 / sw).max(box_h as f64 / sh);
            let rw = ((sw * s).round() as usize).max(box_w);
            let rh = ((sh * s).round() as usize).max(box_h);
            let resized = if src.width == rw && src.height == rh {
                Cow::Borrowed(src)
            } else {
                Cow::Owned(resize_rgb(src, rw, rh))
            };
            let crop_x = (rw - box_w) / 2;
            let crop_y = (rh - box_h) / 2;
            let mut out = RgbF32::zeros(box_w, box_h);
            for y in 0..box_h {
                for x in 0..box_w {
                    out.set(x, y, resized.get(crop_x + x, crop_y + y));
                }
            }
            out
        }
    }
}

/// Pure-Rust A/B vertical comparison compositor: stacks `prev` (top) vs `curr` (bottom)
/// with live orange/gray motion activity bars and white cut-boundary markers.
pub fn compose_ab_comparison_frames(
    prev_frames: &[RgbF32],
    curr_frames: &[RgbF32],
    prev_label: &str,
    curr_label: &str,
    out_w: usize,
    out_h: usize,
) -> Vec<RgbF32> {
    compose_ab_comparison_frames_with_options(
        prev_frames,
        curr_frames,
        prev_label,
        curr_label,
        out_w,
        out_h,
        &ComparisonOptions::default(),
    )
}

/// Generalized pure-Rust A/B comparison compositor supporting both stacked
/// (top/bottom) and side-by-side (left/right) layouts with configurable aspect
/// fit, split ratio, divider, labels, and optional live motion/cut bars.
pub fn compose_ab_comparison_frames_with_options(
    prev_frames: &[RgbF32],
    curr_frames: &[RgbF32],
    prev_label: &str,
    curr_label: &str,
    out_w: usize,
    out_h: usize,
    opts: &ComparisonOptions,
) -> Vec<RgbF32> {
    let n = prev_frames.len().max(curr_frames.len());
    if n == 0 {
        return Vec::new();
    }

    let prev_motion = if opts.show_motion_bars {
        compute_frame_diffs(prev_frames)
    } else {
        Vec::new()
    };
    let curr_motion = if opts.show_motion_bars {
        compute_frame_diffs(curr_frames)
    } else {
        Vec::new()
    };
    let prev_cuts = detect_simple_cuts(&prev_motion);
    let curr_cuts = detect_simple_cuts(&curr_motion);
    let bar_h = if opts.show_motion_bars {
        10usize
    } else {
        0usize
    };

    match opts.layout {
        ComparisonLayout::Stacked => {
            let half_h = (out_h / 2).max(64);
            let total_h = half_h * 2;
            let img_h = half_h.saturating_sub(bar_h);
            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let mut canvas = RgbF32::zeros(out_w, total_h);
                for px in canvas.data.chunks_exact_mut(3) {
                    px.copy_from_slice(&opts.bg_rgb);
                }
                if !prev_frames.is_empty() {
                    let p = fit_rgb_into_box(
                        &prev_frames[i.min(prev_frames.len() - 1)],
                        out_w,
                        img_h,
                        opts.fit_mode,
                        opts.bg_rgb,
                    );
                    blit_rgb(&mut canvas, &p, 0, 0);
                    if opts.show_labels && !prev_label.is_empty() {
                        draw_label(&mut canvas, 10, 8, prev_label, 2, [1.0, 0.85, 0.35]);
                    }
                    if bar_h > 0 {
                        draw_motion_bar_span(
                            &mut canvas,
                            0,
                            out_w,
                            img_h,
                            bar_h,
                            &prev_motion,
                            &prev_cuts,
                            i.min(prev_motion.len().saturating_sub(1)),
                        );
                    }
                }
                if !curr_frames.is_empty() {
                    let c = fit_rgb_into_box(
                        &curr_frames[i.min(curr_frames.len() - 1)],
                        out_w,
                        img_h,
                        opts.fit_mode,
                        opts.bg_rgb,
                    );
                    blit_rgb(&mut canvas, &c, 0, half_h);
                    if opts.show_labels && !curr_label.is_empty() {
                        draw_label(
                            &mut canvas,
                            10,
                            half_h as i32 + 8,
                            curr_label,
                            2,
                            [0.45, 0.95, 1.0],
                        );
                    }
                    if bar_h > 0 {
                        draw_motion_bar_span(
                            &mut canvas,
                            0,
                            out_w,
                            half_h + img_h,
                            bar_h,
                            &curr_motion,
                            &curr_cuts,
                            i.min(curr_motion.len().saturating_sub(1)),
                        );
                    }
                }
                out.push(canvas);
            }
            out
        }
        ComparisonLayout::SideBySide => {
            let total_w = (out_w & !1).max(64);
            let total_h = (out_h & !1).max(64);
            let divider = opts.divider_px.min(total_w / 16);
            let ratio = opts.split_ratio.clamp(0.20, 0.80);
            let left_w = (((total_w as f64 * ratio).round() as usize) & !1)
                .clamp(32, total_w.saturating_sub(32 + divider));
            let right_x = left_w + divider;
            let right_w = total_w.saturating_sub(right_x);
            let img_h = total_h.saturating_sub(bar_h);

            let mut out = Vec::with_capacity(n);
            for i in 0..n {
                let mut canvas = RgbF32::zeros(total_w, total_h);
                for px in canvas.data.chunks_exact_mut(3) {
                    px.copy_from_slice(&opts.bg_rgb);
                }
                if !prev_frames.is_empty() {
                    let p = fit_rgb_into_box(
                        &prev_frames[i.min(prev_frames.len() - 1)],
                        left_w,
                        img_h,
                        opts.fit_mode,
                        opts.bg_rgb,
                    );
                    blit_rgb(&mut canvas, &p, 0, 0);
                    if opts.show_labels && !prev_label.is_empty() {
                        draw_label(&mut canvas, 12, 10, prev_label, 2, [1.0, 0.85, 0.35]);
                    }
                    if bar_h > 0 {
                        draw_motion_bar_span(
                            &mut canvas,
                            0,
                            left_w,
                            img_h,
                            bar_h,
                            &prev_motion,
                            &prev_cuts,
                            i.min(prev_motion.len().saturating_sub(1)),
                        );
                    }
                }
                if divider > 0 {
                    for y in 0..total_h {
                        for dx in 0..divider {
                            if left_w + dx < total_w {
                                canvas.set(left_w + dx, y, [0.18, 0.22, 0.30]);
                            }
                        }
                    }
                }
                if !curr_frames.is_empty() {
                    let c = fit_rgb_into_box(
                        &curr_frames[i.min(curr_frames.len() - 1)],
                        right_w,
                        img_h,
                        opts.fit_mode,
                        opts.bg_rgb,
                    );
                    blit_rgb(&mut canvas, &c, right_x, 0);
                    if opts.show_labels && !curr_label.is_empty() {
                        draw_label(
                            &mut canvas,
                            right_x as i32 + 12,
                            10,
                            curr_label,
                            2,
                            [0.45, 0.95, 1.0],
                        );
                    }
                    if bar_h > 0 {
                        draw_motion_bar_span(
                            &mut canvas,
                            right_x,
                            right_w,
                            img_h,
                            bar_h,
                            &curr_motion,
                            &curr_cuts,
                            i.min(curr_motion.len().saturating_sub(1)),
                        );
                    }
                }
                out.push(canvas);
            }
            out
        }
    }
}

fn compute_frame_diffs(frames: &[RgbF32]) -> Vec<f32> {
    if frames.is_empty() {
        return Vec::new();
    }
    let mut diffs = vec![0.0f32; frames.len()];
    for i in 1..frames.len() {
        let a = &frames[i - 1];
        let b = &frames[i];
        let len = a.data.len().min(b.data.len()).max(1);
        let step = (len / 2400).max(1);
        let mut acc = 0.0f64;
        let mut cnt = 0usize;
        for idx in (0..len).step_by(step) {
            acc += (a.data[idx] - b.data[idx]).abs() as f64;
            cnt += 1;
        }
        diffs[i] = (acc / cnt.max(1) as f64) as f32;
    }
    diffs
}

fn detect_simple_cuts(diffs: &[f32]) -> Vec<bool> {
    diffs.iter().map(|&d| d > 0.14).collect()
}

#[allow(clippy::too_many_arguments)]
fn draw_motion_bar_span(
    canvas: &mut RgbF32,
    x0: usize,
    span_w: usize,
    y0: usize,
    bar_h: usize,
    motion: &[f32],
    cuts: &[bool],
    cur_idx: usize,
) {
    if motion.is_empty() || span_w == 0 {
        return;
    }
    let n = motion.len();
    for dx in 0..span_w {
        let x = x0 + dx;
        if x >= canvas.width {
            break;
        }
        let fi = (dx * n / span_w).min(n - 1);
        let is_cut = cuts.get(fi).copied().unwrap_or(false);
        let active = motion[fi] > 0.012;
        let color = if fi == cur_idx {
            [1.0, 0.25, 0.25]
        } else if is_cut {
            [1.0, 1.0, 1.0]
        } else if active {
            [0.95, 0.52, 0.12]
        } else {
            [0.24, 0.25, 0.28]
        };
        for dy in 0..bar_h {
            if y0 + dy < canvas.height {
                canvas.set(x, y0 + dy, color);
            }
        }
    }
}

/// Render a stacked vertical A/B comparison MP4 with live motion/cut bars.
#[allow(clippy::too_many_arguments)]
pub fn render_ab_comparison_video(
    ffmpeg: &Path,
    prev_video: &Path,
    curr_video: &Path,
    prev_label: &str,
    curr_label: &str,
    out_mp4: &Path,
    width: usize,
    height: usize,
    fps: f64,
) -> io::Result<Value> {
    render_ab_comparison_video_with_options(
        ffmpeg,
        None,
        prev_video,
        curr_video,
        prev_label,
        curr_label,
        out_mp4,
        width,
        height,
        fps,
        &ComparisonOptions::default(),
    )
}

/// Render a stacked or side-by-side A/B comparison MP4 with optional synchronized
/// audio passthrough (explicit `audio_path`, or audio taken from `curr`/`prev`),
/// supporting both MP4 files and frame directories via bounded streaming decode.
#[allow(clippy::too_many_arguments)]
pub fn render_ab_comparison_video_with_options(
    ffmpeg: &Path,
    ffprobe: Option<&Path>,
    prev_video: &Path,
    curr_video: &Path,
    prev_label: &str,
    curr_label: &str,
    out_mp4: &Path,
    width: usize,
    height: usize,
    fps: f64,
    opts: &ComparisonOptions,
) -> io::Result<Value> {
    let w = (width & !1).max(64);
    let h = (height & !1).max(64);
    let bar_h = if opts.show_motion_bars {
        10usize
    } else {
        0usize
    };
    let divider = opts.divider_px.min(w / 16);
    let ratio = opts.split_ratio.clamp(0.20, 0.80);
    let (prev_box, curr_box) = match opts.layout {
        ComparisonLayout::Stacked => {
            let half_h = (h / 2).max(64);
            let img_h = half_h.saturating_sub(bar_h);
            ((w, img_h), (w, img_h))
        }
        ComparisonLayout::SideBySide => {
            let left_w = (((w as f64 * ratio).round() as usize) & !1)
                .clamp(32, w.saturating_sub(32 + divider));
            let right_w = w.saturating_sub(left_w + divider);
            let img_h = h.saturating_sub(bar_h);
            ((left_w, img_h), (right_w, img_h))
        }
    };

    let load_side = |path: &Path, box_size: (usize, usize)| -> io::Result<Vec<RgbF32>> {
        if path.is_dir() {
            load_selected_frame_sequence(path, VideoFrames::All)
        } else {
            let (src_w, src_h) = probe_video_dimensions(ffmpeg, path)?;
            let target = match opts.fit_mode {
                ComparisonFitMode::Stretch => box_size,
                ComparisonFitMode::Contain => {
                    let s = (box_size.0 as f64 / src_w.max(1) as f64)
                        .min(box_size.1 as f64 / src_h.max(1) as f64);
                    (
                        ((src_w as f64 * s).round() as usize).clamp(2, box_size.0),
                        ((src_h as f64 * s).round() as usize).clamp(2, box_size.1),
                    )
                }
                ComparisonFitMode::Cover => {
                    let s = (box_size.0 as f64 / src_w.max(1) as f64)
                        .max(box_size.1 as f64 / src_h.max(1) as f64);
                    (
                        ((src_w as f64 * s).round() as usize).max(box_size.0),
                        ((src_h as f64 * s).round() as usize).max(box_size.1),
                    )
                }
            };
            let mut pipe = Rgb24FramePipe::open(
                ffmpeg,
                path,
                Some(target),
                None,
                None,
                "cinema::ab_compare_decode",
            )?;
            let mut out = Vec::new();
            while let Some(frame) = pipe.next_frame()? {
                out.push(frame);
            }
            pipe.finish(false)?;
            Ok(out)
        }
    };

    let prev = load_side(prev_video, prev_box)?;
    let curr = load_side(curr_video, curr_box)?;
    let frames =
        compose_ab_comparison_frames_with_options(&prev, &curr, prev_label, curr_label, w, h, opts);
    if frames.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "comparison inputs contain zero frames",
        ));
    }
    if let Some(parent) = out_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let resolved_audio: Option<PathBuf> = if let Some(ap) = &opts.audio_path {
        Some(ap.clone())
    } else {
        match opts.audio_from {
            ComparisonAudioSource::Curr if curr_video.is_file() => Some(curr_video.to_path_buf()),
            ComparisonAudioSource::Prev if prev_video.is_file() => Some(prev_video.to_path_buf()),
            _ => None,
        }
    };

    let out_w = frames[0].width;
    let out_h = frames[0].height;
    let rate = FrameRate::from_fps(fps);
    let expected_dur_s = frames.len() as f64 / fps.max(1.0);
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-y",
        "-v",
        "error",
        "-f",
        "rawvideo",
        "-pix_fmt",
        "rgb24",
        "-s",
        &format!("{out_w}x{out_h}"),
        "-r",
        &rate.ffmpeg_arg(),
        "-i",
        "pipe:0",
    ]);
    if let Some(ap) = &resolved_audio {
        cmd.args(["-i"]).arg(ap);
    }
    cmd.args([
        "-map",
        "0:v:0",
        "-c:v",
        "libx264",
        "-crf",
        &opts.crf.to_string(),
        "-preset",
        "medium",
        "-pix_fmt",
        "yuv420p",
        "-colorspace",
        "bt709",
        "-color_primaries",
        "bt709",
        "-color_trc",
        "bt709",
        "-movflags",
        "+faststart",
    ]);
    if resolved_audio.is_some() {
        cmd.args([
            "-map",
            "1:a:0?",
            "-t",
            &format!("{expected_dur_s:.4}"),
            "-c:a",
            "aac",
            "-b:a",
            "192k",
        ]);
    }
    cmd.arg(out_mp4);

    let out = run_command_with_stdin_bounded(
        &mut cmd,
        MEDIA_RENDER_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::render_ab_comparison_video",
        |stdin| {
            for f in &frames {
                stdin.write_all(&f.to_raw_rgb24())?;
            }
            Ok(())
        },
    )?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg comparison encode failed: {}",
            format_bounded_stderr(&out.stderr, out.stderr_truncated)
        )));
    }

    let av_qa = probe_av_qa(ffprobe, out_mp4, expected_dur_s, opts.audio_path.is_some());

    Ok(json!({
        "ok": true,
        "output_path": out_mp4.to_string_lossy(),
        "layout": opts.layout,
        "fit_mode": opts.fit_mode,
        "frames": frames.len(),
        "prev_frames": prev.len(),
        "curr_frames": curr.len(),
        "width": out_w,
        "height": out_h,
        "fps": fps,
        "audio_muxed": resolved_audio.is_some(),
        "av_qa": av_qa,
    }))
}
