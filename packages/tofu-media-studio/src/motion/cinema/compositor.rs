//! Unified multi-modality cinema compositor, curved anchor-following title renderer,
//! contact-sheet generator, and A/B vertical comparison video renderer (pure-Rust
//! generalization of `zahT3/china/v98` + `cut_v915`).
//!
//! Supported shot modalities:
//! - `still` (anchored plate with per-frame zoom about locked anchor vertex)
//! - `video` (decoded frames, optionally pre-locked via `prepare_first_frame`)
//! - `frames` (numbered PNG/JPG frame directory from retimer or Blender render)
//! - `html_motion` (pre-rendered frame sequence or video from HTML/canvas engine)
//! - `procedural_vfx` (anchored plate + stacked deterministic pure-Rust VFX passes)
//!
//! All modalities pass through the identical print-grade color pipeline (`apply_print_grade`),
//! optional curved anchor-following title typography, fade-in credit watermark, and
//! cut-boundary cache eviction so memory stays bounded to one shot at a time.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};

use super::anchor_lock::{
    screen_arc_y, solve_framing, AnchorMode, DetectedAnchor, FramingSolution, PlateLockRecord,
};
use super::cadence::{decode_selected_video_frames, load_selected_frame_sequence, VideoFrames};
pub use super::compare::{
    compose_ab_comparison_frames, compose_ab_comparison_frames_with_options,
    render_ab_comparison_video, render_ab_comparison_video_with_options, ComparisonAudioSource,
    ComparisonFitMode, ComparisonLayout, ComparisonOptions,
};
use super::cutlist::{
    validate_cutlist, CinemaCutList, CreditWatermarkSpec, CurvedTitleSpec, CutShot, LowerThirdSpec,
    ShotModality, ShotTransition, TitleInk,
};
use super::image_ops::{
    apply_print_grade, blend_rgb, compose_grid, draw_label, draw_line, draw_polyline,
    gaussian_blur_gray, glyph_5x7, load_rgb_f32, resize_rgb, save_rgb_f32, scale_rgb_brightness,
    warp_scale_offset, zoom_about, GrayF32, RgbF32,
};
use super::score::{compute_audio_qa, load_audio_file, mix_narration_with_bgm, srt_to_vtt};
use super::typography::{
    build_credit_watermark_html, build_curved_title_html_styled, build_lower_third_html,
    build_subtitle_cue_html, rasterize_html_batch_default, HtmlBatchRasterizer, PreparedLayer,
    RgbaLayer,
};
use super::vfx::apply_vfx;
use super::{
    format_bounded_stderr, run_command_bounded, run_command_with_stdin_bounded,
    MEDIA_PROBE_TIMEOUT, MEDIA_RENDER_TIMEOUT, PIPE_CAPTURE_MAX_BYTES,
};

struct TempFileGuard(PathBuf);

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(path)
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

struct ShotArcModel {
    anchor: DetectedAnchor,
    plate_w: usize,
    plate_h: usize,
    framing: FramingSolution,
    dc_offset: f64,
    canvas_w: usize,
    canvas_h: usize,
    target_y: f64,
    flip_x: bool,
}

impl ShotArcModel {
    fn from_lock(lock: Option<&PlateLockRecord>, cutlist: &CinemaCutList, shot: &CutShot) -> Self {
        let eff_target_x = shot.target_x.unwrap_or(cutlist.target_x);
        let eff_sag = shot.sag_target.unwrap_or(cutlist.sag_target);
        let eff_max_scale = shot.max_scale.unwrap_or(cutlist.max_scale);
        if let Some(rec) = lock {
            let framing = solve_framing(
                &rec.anchor,
                rec.width,
                rec.height,
                cutlist.width,
                cutlist.height,
                eff_target_x,
                cutlist.target_y,
                eff_sag,
                eff_max_scale,
                shot.dc_offset,
            );
            Self {
                anchor: rec.anchor.clone(),
                plate_w: rec.width,
                plate_h: rec.height,
                framing,
                dc_offset: shot.dc_offset,
                canvas_w: cutlist.width,
                canvas_h: cutlist.height,
                target_y: cutlist.target_y,
                flip_x: shot.flip_x,
            }
        } else {
            let flat = DetectedAnchor {
                mode: AnchorMode::HorizonLine,
                c: cutlist.target_y,
                t: 0.0,
                s: 0.0,
                vertex_x: eff_target_x,
                vertex_y: cutlist.target_y,
                score: 1.0,
                inliers: 1,
                low_confidence: false,
            };
            let framing = FramingSolution {
                scale: 1.0,
                offset_x: 0.0,
                offset_y: 0.0,
                sag_screen: 0.0,
                cover_scale: 1.0,
                vertex_x: eff_target_x,
                vertex_y: cutlist.target_y,
            };
            Self {
                anchor: flat,
                plate_w: cutlist.width,
                plate_h: cutlist.height,
                framing,
                dc_offset: shot.dc_offset,
                canvas_w: cutlist.width,
                canvas_h: cutlist.height,
                target_y: cutlist.target_y,
                flip_x: shot.flip_x,
            }
        }
    }

    fn y_at(&self, screen_x: f64, zoom_scale: f64, _target_x: f64) -> f64 {
        let sx = if self.flip_x {
            self.canvas_w.saturating_sub(1) as f64 - screen_x
        } else {
            screen_x
        };
        let base_y = screen_arc_y(
            &self.anchor,
            self.plate_w,
            self.plate_h,
            &self.framing,
            sx,
            self.dc_offset,
        );
        let ay = self.target_y * self.canvas_h as f64;
        if (zoom_scale - 1.0).abs() > 1e-6 {
            ay + (base_y - ay) * zoom_scale
        } else {
            base_y
        }
    }
}

/// Overlay a curved title whose baseline follows the shot's real screen anchor parabola
/// with tangent slope clamped to `spec.max_tilt_slope` (default `0.19` ≈ 11°).
pub fn overlay_curved_title(img: &mut RgbF32, spec: &CurvedTitleSpec, arc_y: &dyn Fn(f64) -> f64) {
    let chars: Vec<char> = spec.text.chars().collect();
    if chars.is_empty() {
        return;
    }
    let scale = spec.scale.max(1);
    let char_adv = 6 * scale;
    let text_w = (chars.len() as i32 * char_adv - scale).max(1) as usize;
    let text_h = (7 * scale).max(1) as usize;
    let pad = (scale * 2).max(4) as usize;

    let mask_w = text_w + pad * 2;
    let mask_h = text_h + pad * 2;
    let mut mask = GrayF32::zeros(mask_w, mask_h);
    let mut cx = pad as i32;
    for ch in &chars {
        let rows = glyph_5x7(*ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = (cx + rx * scale + sx) as usize;
                            let py = (pad as i32 + ry as i32 * scale + sy) as usize;
                            if px < mask_w && py < mask_h {
                                mask.set(px, py, 1.0);
                            }
                        }
                    }
                }
            }
        }
        cx += char_adv;
    }

    // Soft anti-aliased fill & soft drop shadow mask.
    let fill_mask = gaussian_blur_gray(&mask, (scale as f32 * 0.16).max(0.45));
    let shadow_mask = gaussian_blur_gray(&mask, (scale as f32 * 0.55).max(1.2));

    let center_x = img.width as f64 * 0.5;
    let half_w = mask_w as f64 * 0.5;
    let half_h = mask_h as f64 * 0.5;
    let max_slope = spec.max_tilt_slope.clamp(0.0, 0.5) as f64;

    // Integrate clamped curve y_clamped(x) outward from screen center so glyphs stay upright
    // even on steep side slopes.
    let x_start = ((center_x - half_w).floor() as isize).max(0) as usize;
    let x_end = ((center_x + half_w).ceil() as usize).min(img.width);
    if x_end <= x_start {
        return;
    }

    let mut curve_y = vec![0.0f64; img.width];
    let mid_col = (center_x.round() as usize).clamp(x_start, x_end - 1);
    curve_y[mid_col] = arc_y(mid_col as f64);
    for x in (mid_col + 1)..x_end {
        let raw_dy = arc_y(x as f64) - arc_y((x - 1) as f64);
        curve_y[x] = curve_y[x - 1] + raw_dy.clamp(-max_slope, max_slope);
    }
    for x in (x_start..mid_col).rev() {
        let raw_dy = arc_y(x as f64) - arc_y((x + 1) as f64);
        curve_y[x] = curve_y[x + 1] + raw_dy.clamp(-max_slope, max_slope);
    }

    let shadow_dx = (scale as f32 * 0.35).max(1.0);
    let shadow_dy = (scale as f32 * 0.45).max(1.0);
    let color = spec.color_rgb;
    let shadow_a = spec.shadow_alpha.clamp(0.0, 1.0);

    for (x, &cy) in curve_y.iter().enumerate().take(x_end).skip(x_start) {
        let mx = x as f64 - (center_x - half_w);
        if mx < 0.0 || mx >= mask_w as f64 - 1.0 {
            continue;
        }
        let baseline_y = cy + spec.y_offset_px as f64;
        let y_min = ((baseline_y - half_h - 4.0).floor() as isize).max(0) as usize;
        let y_max = ((baseline_y + half_h + 6.0).ceil() as usize).min(img.height);

        let mx0 = mx.floor() as usize;
        let fx = (mx - mx0 as f64) as f32;
        let mx1 = (mx0 + 1).min(mask_w - 1);

        for y in y_min..y_max {
            let my = y as f64 - (baseline_y - half_h);
            // Shadow sample
            let smx = (mx - shadow_dx as f64).clamp(0.0, (mask_w - 1) as f64);
            let smy = (my - shadow_dy as f64).clamp(0.0, (mask_h - 1) as f64);
            let s_alpha = sample_gray_bilinear(&shadow_mask, smx as f32, smy as f32) * shadow_a;

            let f_alpha = if my >= 0.0 && my < (mask_h - 1) as f64 {
                let my0 = my.floor() as usize;
                let fy = (my - my0 as f64) as f32;
                let my1 = (my0 + 1).min(mask_h - 1);
                let v00 = fill_mask.get(mx0, my0);
                let v10 = fill_mask.get(mx1, my0);
                let v01 = fill_mask.get(mx0, my1);
                let v11 = fill_mask.get(mx1, my1);
                let top = v00 + (v10 - v00) * fx;
                let bot = v01 + (v11 - v01) * fx;
                (top + (bot - top) * fy).clamp(0.0, 1.0)
            } else {
                0.0
            };

            if s_alpha > 1e-4 || f_alpha > 1e-4 {
                let mut px = img.get(x, y);
                if s_alpha > 1e-4 {
                    let keep = 1.0 - s_alpha;
                    px = [px[0] * keep, px[1] * keep, px[2] * keep];
                }
                if f_alpha > 1e-4 {
                    let inv = 1.0 - f_alpha;
                    px = [
                        px[0] * inv + color[0] * f_alpha,
                        px[1] * inv + color[1] * f_alpha,
                        px[2] * inv + color[2] * f_alpha,
                    ];
                }
                img.set(x, y, px);
            }
        }
    }
}

fn sample_gray_bilinear(g: &GrayF32, x: f32, y: f32) -> f32 {
    if g.width == 0 || g.height == 0 {
        return 0.0;
    }
    let cx = x.clamp(0.0, (g.width - 1) as f32);
    let cy = y.clamp(0.0, (g.height - 1) as f32);
    let x0 = cx.floor() as usize;
    let y0 = cy.floor() as usize;
    let x1 = (x0 + 1).min(g.width - 1);
    let y1 = (y0 + 1).min(g.height - 1);
    let fx = cx - x0 as f32;
    let fy = cy - y0 as f32;
    let top = g.get(x0, y0) + (g.get(x1, y0) - g.get(x0, y0)) * fx;
    let bot = g.get(x0, y1) + (g.get(x1, y1) - g.get(x0, y1)) * fx;
    top + (bot - top) * fy
}

fn overlay_credit_watermark(img: &mut RgbF32, spec: &CreditWatermarkSpec, global_frame: usize) {
    if global_frame < spec.fade_in_start_frame || spec.text.is_empty() {
        return;
    }
    let elapsed = global_frame - spec.fade_in_start_frame;
    let t = (elapsed as f32 / spec.fade_in_frames.max(1) as f32).clamp(0.0, 1.0);
    let alpha = t * spec.opacity.clamp(0.0, 1.0);
    if alpha <= 1e-3 {
        return;
    }
    let scale = spec.scale.max(1);
    let char_w = 6 * scale;
    let text_w = spec.text.chars().count() as i32 * char_w;
    let x0 = (img.width as i32 - text_w - 18).max(8);
    let y0 = (img.height as i32 - 7 * scale - 16).max(8);

    let mut cx = x0;
    for ch in spec.text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            let py = y0 + ry as i32 * scale + sy;
                            if px >= 0
                                && py >= 0
                                && (px as usize) < img.width
                                && (py as usize) < img.height
                            {
                                let cur = img.get(px as usize, py as usize);
                                let inv = 1.0 - alpha;
                                img.set(
                                    px as usize,
                                    py as usize,
                                    [
                                        cur[0] * inv + 0.94 * alpha,
                                        cur[1] * inv + 0.93 * alpha,
                                        cur[2] * inv + 0.90 * alpha,
                                    ],
                                );
                            }
                        }
                    }
                }
            }
        }
        cx += char_w;
    }
}

enum LoadedShotSource {
    SinglePlate(RgbF32),
    Sequence(Vec<RgbF32>),
}

fn load_shot_source(
    shot: &CutShot,
    base_dir: &Path,
    ffmpeg: Option<&Path>,
    cutlist: &CinemaCutList,
    video_frames: VideoFrames,
) -> io::Result<LoadedShotSource> {
    let raw = Path::new(&shot.source_path);
    let resolved = if raw.is_absolute() {
        raw.to_path_buf()
    } else {
        base_dir.join(raw)
    };
    match shot.modality {
        ShotModality::Still | ShotModality::ProceduralVfx => {
            Ok(LoadedShotSource::SinglePlate(load_rgb_f32(&resolved)?))
        }
        ShotModality::Frames | ShotModality::Video | ShotModality::HtmlMotion => {
            if shot.modality == ShotModality::Frames || resolved.is_dir() {
                Ok(LoadedShotSource::Sequence(load_selected_frame_sequence(
                    &resolved,
                    video_frames,
                )?))
            } else {
                let ff = ffmpeg.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "shot '{}' requires ffmpeg to decode video source '{}'",
                            shot.id,
                            resolved.display()
                        ),
                    )
                })?;
                let target_size = if shot.is_locked_first_frame {
                    Some((cutlist.width, cutlist.height))
                } else {
                    None
                };
                Ok(LoadedShotSource::Sequence(decode_selected_video_frames(
                    ff,
                    &resolved,
                    target_size,
                    video_frames,
                )?))
            }
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct FrameRate {
    num: u64,
    den: u64,
}

impl FrameRate {
    /// Pick the closest rate accepted unchanged by FFmpeg's av_parse_video_rate.
    /// Validated cutlists are at least 1 fps, so bounding the numerator also
    /// bounds the denominator. Keep the full input precision for rates like 30000/1001.
    pub(super) fn from_fps(fps: f64) -> Self {
        const AV_PARSE_VIDEO_RATE_MAX: u64 = 1_001_000;
        let mut prev = Self { num: 0, den: 1 };
        let mut rate = Self { num: 1, den: 0 };
        let mut remaining = fps;
        loop {
            // Continued fractions. At the limit compare the last convergent
            // with the largest intermediate fraction that still fits.
            let whole = remaining.floor() as u64;
            let step = whole.min((AV_PARSE_VIDEO_RATE_MAX - prev.num) / rate.num);
            let next = Self {
                num: prev.num + step * rate.num,
                den: prev.den + step * rate.den,
            };
            if step < whole {
                let error = |r: Self| (r.num as f64 / r.den as f64 - fps).abs();
                return if error(rate) <= error(next) {
                    rate
                } else {
                    next
                };
            }
            if remaining.fract() == 0.0 {
                return next;
            }
            prev = rate;
            rate = next;
            remaining = remaining.fract().recip();
        }
    }

    fn first_frame_at_or_after(self, seconds: f64) -> usize {
        // SRT has at most two hour digits and three fractional digits. Recover
        // its integer milliseconds exactly before converting to the frame grid.
        let millis = (seconds * 1000.0).round() as u64;
        self.first_frame_at_tick(millis, 1000)
    }

    pub(super) fn first_frame_at_tick(self, tick: u64, ticks_per_second: u32) -> usize {
        (u128::from(tick) * u128::from(self.num))
            .div_ceil(u128::from(ticks_per_second) * u128::from(self.den)) as usize
    }

    pub(super) fn ffmpeg_arg(self) -> String {
        format!("{}/{}", self.num, self.den)
    }
}

enum TitleLayerChoice {
    Single(PreparedLayer),
    AutoPair {
        light: PreparedLayer,
        dark: PreparedLayer,
    },
}

struct PreRenderedOverlays {
    engine: &'static str,
    /// Keyed by `(title_idx, shot_idx)` so multi-shot titles conform to each shot's real arc & ink.
    title_layers: BTreeMap<(usize, usize), TitleLayerChoice>,
    credit_layer: Option<PreparedLayer>,
    lower_thirds: Vec<(LowerThirdSpec, PreparedLayer)>,
    subtitle_cues: Vec<(Range<usize>, PreparedLayer)>,
}

impl PreRenderedOverlays {
    fn empty() -> Self {
        Self {
            engine: "none",
            title_layers: BTreeMap::new(),
            credit_layer: None,
            lower_thirds: Vec::new(),
            subtitle_cues: Vec::new(),
        }
    }

    fn has_vector_subtitles(&self) -> bool {
        !self.subtitle_cues.is_empty()
    }
}

const DEFAULT_DARK_INK_RGB: [f32; 3] = [0.10, 0.09, 0.08];

fn sample_crest_band_luma(img: &RgbF32, target_y: f64) -> f32 {
    if img.width == 0 || img.height == 0 {
        return 0.0;
    }
    let cy = (target_y * img.height as f64).round() as usize;
    let y0 = cy.saturating_sub((img.height as f64 * 0.14).round() as usize);
    let y1 = cy
        .saturating_sub((img.height as f64 * 0.02).round() as usize)
        .max(y0 + 1)
        .min(img.height);
    let x0 = ((img.width as f64 * 0.30).round() as usize).min(img.width.saturating_sub(1));
    let x1 = ((img.width as f64 * 0.70).round() as usize)
        .max(x0 + 1)
        .min(img.width);
    let step_x = ((x1 - x0) / 32).max(1);
    let step_y = ((y1 - y0) / 12).max(1);
    let mut sum = 0.0f64;
    let mut cnt = 0usize;
    let mut y = y0;
    while y < y1 {
        let mut x = x0;
        while x < x1 {
            let p = img.get(x, y);
            sum += 0.2126 * p[0] as f64 + 0.7152 * p[1] as f64 + 0.0722 * p[2] as f64;
            cnt += 1;
            x += step_x;
        }
        y += step_y;
    }
    if cnt == 0 {
        0.0
    } else {
        (sum / cnt as f64) as f32
    }
}

fn title_interpolated_scale(spec: &CurvedTitleSpec, frame_idx: usize) -> f64 {
    let s0 = spec.scale.max(1) as f64;
    let Some(end_sc) = spec.scale_end else {
        return s0;
    };
    let span = spec
        .end_frame
        .saturating_sub(spec.start_frame)
        .saturating_sub(1)
        .max(1) as f64;
    let p = (frame_idx.saturating_sub(spec.start_frame) as f64 / span).clamp(0.0, 1.0);
    s0 + (end_sc.max(1) as f64 - s0) * p
}

fn parse_subtitle_cues(raw: &str, rate: FrameRate) -> Vec<(Range<usize>, String)> {
    let normalized = raw
        .lines()
        .filter(|line| !line.trim_start().starts_with("WEBVTT"))
        .map(|line| {
            if line.contains("-->") {
                line.replace('.', ",")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    let (entries, _) = crate::motion::srt::parse_srt(&normalized);
    entries
        .into_iter()
        .filter(|e| !e.text.trim().is_empty() && e.end > e.start)
        .map(|e| {
            let frames = rate.first_frame_at_or_after(e.start)..rate.first_frame_at_or_after(e.end);
            (frames, e.text.trim().to_owned())
        })
        .collect()
}

fn prebuild_typography_overlays(
    cutlist: &CinemaCutList,
    rate: FrameRate,
    locks: &BTreeMap<String, PlateLockRecord>,
    subtitle_path: Option<&Path>,
    rasterizer: Option<HtmlBatchRasterizer<'_>>,
) -> PreRenderedOverlays {
    let titles = cutlist.all_title_overlays();
    let want_titles = titles
        .iter()
        .any(|t| !t.text.trim().is_empty() && t.end_frame > t.start_frame);
    let want_credit = cutlist
        .credit_overlay
        .as_ref()
        .is_some_and(|c| !c.text.trim().is_empty());
    let want_lt = !cutlist.lower_thirds.is_empty();
    let sub_cues = if cutlist.burn_subtitles {
        subtitle_path
            .filter(|p| p.is_file())
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|raw| parse_subtitle_cues(&raw, rate))
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let want_subs = !sub_cues.is_empty();
    if !want_titles && !want_credit && !want_lt && !want_subs {
        return PreRenderedOverlays::empty();
    }

    let w = cutlist.width.max(64);
    let h = cutlist.height.max(64);
    let mut batch: Vec<(String, u32, u32, bool)> = Vec::new();
    enum PendingTitleSlot {
        Single(usize),
        AutoPair(usize, usize),
    }
    let mut title_slots: Vec<((usize, usize), PendingTitleSlot)> = Vec::new();
    let mut credit_idx: Option<usize> = None;
    let mut lt_indices: Vec<(usize, LowerThirdSpec)> = Vec::new();
    let mut sub_indices = Vec::new();

    // Build per-(title, shot) curved SVG layers conforming to every overlapping shot's real arc.
    for (title_idx, title) in titles.iter().enumerate() {
        if title.text.trim().is_empty() || title.end_frame <= title.start_frame {
            continue;
        }
        let mut cursor = 0usize;
        for (shot_idx, shot) in cutlist.shots.iter().enumerate() {
            let shot_start = cursor;
            let shot_end = cursor.saturating_add(shot.frames);
            cursor = shot_end;
            let overlap_start = title.start_frame.max(shot_start);
            let overlap_end = title.end_frame.min(shot_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let lock = shot
                .plate_name
                .as_deref()
                .and_then(|n| locks.get(n))
                .or_else(|| locks.get(&shot.id));
            let am = ShotArcModel::from_lock(lock, cutlist, shot);
            let mid_global = (overlap_start + overlap_end) / 2;
            let local_mid = mid_global.saturating_sub(shot_start);
            let t_mid = local_mid as f64 / shot.frames.saturating_sub(1).max(1) as f64;
            let z_mid = (shot.zoom_start_scale
                + shot.zoom_rate * local_mid as f64
                + shot.push_ease * t_mid * t_mid)
                .max(0.5);
            let eff_tx = shot.target_x.unwrap_or(cutlist.target_x);
            let arc_fn = |x: f64| am.y_at(x, z_mid, eff_tx);
            let sc = title_interpolated_scale(title, mid_global);
            let dark_rgb = title.color_rgb_dark.unwrap_or(DEFAULT_DARK_INK_RGB);

            match shot.title_ink {
                Some(TitleInk::Dark) => {
                    let html = build_curved_title_html_styled(
                        w,
                        h,
                        title,
                        &arc_fn,
                        Some(dark_rgb),
                        Some((title.shadow_alpha * 0.25).min(0.18)),
                        Some(sc),
                    );
                    let idx = batch.len();
                    batch.push((html, w as u32, h as u32, true));
                    title_slots.push(((title_idx, shot_idx), PendingTitleSlot::Single(idx)));
                }
                Some(TitleInk::Light) => {
                    let html = build_curved_title_html_styled(
                        w,
                        h,
                        title,
                        &arc_fn,
                        Some(title.color_rgb),
                        None,
                        Some(sc),
                    );
                    let idx = batch.len();
                    batch.push((html, w as u32, h as u32, true));
                    title_slots.push(((title_idx, shot_idx), PendingTitleSlot::Single(idx)));
                }
                None | Some(TitleInk::Auto) => {
                    let html_light = build_curved_title_html_styled(
                        w,
                        h,
                        title,
                        &arc_fn,
                        Some(title.color_rgb),
                        None,
                        Some(sc),
                    );
                    let light_idx = batch.len();
                    batch.push((html_light, w as u32, h as u32, true));
                    if title.color_rgb_dark.is_some() || shot.title_ink == Some(TitleInk::Auto) {
                        let html_dark = build_curved_title_html_styled(
                            w,
                            h,
                            title,
                            &arc_fn,
                            Some(dark_rgb),
                            Some((title.shadow_alpha * 0.25).min(0.18)),
                            Some(sc),
                        );
                        let dark_idx = batch.len();
                        batch.push((html_dark, w as u32, h as u32, true));
                        title_slots.push((
                            (title_idx, shot_idx),
                            PendingTitleSlot::AutoPair(light_idx, dark_idx),
                        ));
                    } else {
                        title_slots
                            .push(((title_idx, shot_idx), PendingTitleSlot::Single(light_idx)));
                    }
                }
            }
        }
    }

    if let Some(credit) = cutlist.credit_overlay.as_ref().filter(|_| want_credit) {
        let html = build_credit_watermark_html(w, h, credit);
        credit_idx = Some(batch.len());
        batch.push((html, w as u32, h as u32, true));
    }

    for lt in &cutlist.lower_thirds {
        if lt.title.trim().is_empty() {
            continue;
        }
        let html = build_lower_third_html(w, h, lt);
        lt_indices.push((batch.len(), lt.clone()));
        batch.push((html, w as u32, h as u32, true));
    }

    for (frames, text) in sub_cues {
        let html = build_subtitle_cue_html(w, h, &text);
        sub_indices.push((batch.len(), frames));
        batch.push((html, w as u32, h as u32, true));
    }

    let rendered = match rasterizer {
        Some(f) => f(&batch),
        None => rasterize_html_batch_default(&batch),
    };
    let Ok(pngs) = rendered else {
        return PreRenderedOverlays {
            engine: "fallback_ascii_bitmap",
            title_layers: BTreeMap::new(),
            credit_layer: None,
            lower_thirds: Vec::new(),
            subtitle_cues: Vec::new(),
        };
    };

    let prepare = |i: usize| {
        RgbaLayer::from_png_bytes(pngs.get(i)?)
            .ok()
            .map(|layer| layer.prepare(cutlist.width, cutlist.height))
    };
    let mut title_layers = BTreeMap::new();
    for (key, slot) in title_slots {
        match slot {
            PendingTitleSlot::Single(i) => {
                if let Some(layer) = prepare(i) {
                    title_layers.insert(key, TitleLayerChoice::Single(layer));
                }
            }
            PendingTitleSlot::AutoPair(li, di) => {
                if let (Some(light), Some(dark)) = (prepare(li), prepare(di)) {
                    title_layers.insert(key, TitleLayerChoice::AutoPair { light, dark });
                } else if let Some(light) = prepare(li) {
                    title_layers.insert(key, TitleLayerChoice::Single(light));
                }
            }
        }
    }
    let credit_layer = credit_idx.and_then(prepare);
    let mut lower_thirds = Vec::new();
    for (i, spec) in lt_indices {
        if let Some(layer) = prepare(i) {
            lower_thirds.push((spec, layer));
        }
    }
    let mut subtitle_cues = Vec::new();
    for (i, frames) in sub_indices {
        if let Some(layer) = prepare(i) {
            subtitle_cues.push((frames, layer));
        }
    }

    PreRenderedOverlays {
        engine: "chromium_truetype_vector",
        title_layers,
        credit_layer,
        lower_thirds,
        subtitle_cues,
    }
}

fn apply_prerendered_overlays(
    frame: &mut Cow<'_, RgbF32>,
    cutlist: &CinemaCutList,
    shot: &CutShot,
    shot_idx: usize,
    arc_model: &ShotArcModel,
    zoom_scale: f64,
    global_idx: usize,
    overlays: &PreRenderedOverlays,
) {
    let titles = cutlist.all_title_overlays();
    for (title_idx, title) in titles.iter().enumerate() {
        if global_idx >= title.start_frame && global_idx < title.end_frame {
            let alpha = if title.hard_cut_alpha {
                1.0
            } else {
                let fade_frames = 6usize.min((title.end_frame - title.start_frame) / 4);
                let in_a = if fade_frames > 0 && global_idx - title.start_frame < fade_frames {
                    (global_idx - title.start_frame + 1) as f32 / (fade_frames + 1) as f32
                } else {
                    1.0
                };
                let out_a = if fade_frames > 0 && title.end_frame - 1 - global_idx < fade_frames {
                    (title.end_frame - global_idx) as f32 / (fade_frames + 1) as f32
                } else {
                    1.0
                };
                in_a.min(out_a)
            };
            if let Some(choice) = overlays.title_layers.get(&(title_idx, shot_idx)) {
                match choice {
                    TitleLayerChoice::Single(layer) => {
                        layer.composite_onto(frame.to_mut(), alpha);
                    }
                    TitleLayerChoice::AutoPair { light, dark } => {
                        let use_dark = sample_crest_band_luma(frame, cutlist.target_y) > 0.62;
                        let chosen = if use_dark { dark } else { light };
                        chosen.composite_onto(frame.to_mut(), alpha);
                    }
                }
            } else {
                let mut eff = (*title).clone();
                eff.scale = title_interpolated_scale(title, global_idx).round() as i32;
                let use_dark = match shot.title_ink {
                    Some(TitleInk::Dark) => true,
                    Some(TitleInk::Light) => false,
                    Some(TitleInk::Auto) => sample_crest_band_luma(frame, cutlist.target_y) > 0.62,
                    None => {
                        title.color_rgb_dark.is_some()
                            && sample_crest_band_luma(frame, cutlist.target_y) > 0.62
                    }
                };
                if use_dark {
                    eff.color_rgb = title.color_rgb_dark.unwrap_or(DEFAULT_DARK_INK_RGB);
                    eff.shadow_alpha = (title.shadow_alpha * 0.25).min(0.18);
                }
                let eff_tx = shot.target_x.unwrap_or(cutlist.target_x);
                let arc_fn = |x: f64| arc_model.y_at(x, zoom_scale, eff_tx);
                overlay_curved_title(frame.to_mut(), &eff, &arc_fn);
            }
        }
    }

    for (lt, layer) in &overlays.lower_thirds {
        if global_idx >= lt.start_frame && global_idx < lt.end_frame {
            let span = lt.end_frame.saturating_sub(lt.start_frame).max(1);
            let fade = 8usize.min(span / 4);
            let in_a = if fade > 0 && global_idx - lt.start_frame < fade {
                (global_idx - lt.start_frame + 1) as f32 / (fade + 1) as f32
            } else {
                1.0
            };
            let out_a = if fade > 0 && lt.end_frame - 1 - global_idx < fade {
                (lt.end_frame - global_idx) as f32 / (fade + 1) as f32
            } else {
                1.0
            };
            layer.composite_onto(frame.to_mut(), in_a.min(out_a));
        }
    }

    for (frames, layer) in &overlays.subtitle_cues {
        if frames.contains(&global_idx) {
            layer.composite_onto(frame.to_mut(), 1.0);
            break;
        }
    }

    if let Some(credit) = &cutlist.credit_overlay {
        if global_idx >= credit.fade_in_start_frame && !credit.text.is_empty() {
            let elapsed = global_idx - credit.fade_in_start_frame;
            let t = (elapsed as f32 / credit.fade_in_frames.max(1) as f32).clamp(0.0, 1.0);
            let alpha = t * credit.opacity.clamp(0.0, 1.0);
            if let Some(layer) = &overlays.credit_layer {
                layer.composite_onto(frame.to_mut(), alpha);
            } else {
                overlay_credit_watermark(frame.to_mut(), credit, global_idx);
            }
        }
    }
}

fn render_single_shot_frame<'a>(
    source: &LoadedShotSource,
    shot: &CutShot,
    shot_idx: usize,
    local_idx: usize,
    global_idx: usize,
    cutlist: &CinemaCutList,
    arc_model: &ShotArcModel,
    has_lock: bool,
    overlays: &PreRenderedOverlays,
    transition_tail: &'a mut Option<RgbF32>,
) -> Cow<'a, RgbF32> {
    let w = cutlist.width;
    let h = cutlist.height;
    let t = local_idx as f64 / shot.frames.saturating_sub(1).max(1) as f64;
    let zoom_scale =
        (shot.zoom_start_scale + shot.zoom_rate * local_idx as f64 + shot.push_ease * t * t)
            .max(0.5);
    let eff_tx = shot.target_x.unwrap_or(cutlist.target_x);
    let ax = (eff_tx * w as f64) as f32;
    let ay = (cutlist.target_y * h as f64) as f32;

    let mut frame = match source {
        LoadedShotSource::SinglePlate(plate) => {
            let mut framed = if has_lock {
                warp_scale_offset(
                    plate,
                    w,
                    h,
                    arc_model.framing.scale as f32,
                    arc_model.framing.offset_x as f32,
                    arc_model.framing.offset_y as f32,
                )
            } else if plate.width == w && plate.height == h {
                plate.clone()
            } else {
                resize_rgb(plate, w, h)
            };
            if shot.flip_x {
                framed = framed.flip_horizontal();
            }
            if shot.dy_offset_px.abs() > 1e-3 {
                framed = warp_scale_offset(&framed, w, h, 1.0, 0.0, shot.dy_offset_px as f32);
            }
            if (zoom_scale - 1.0).abs() > 1e-6 {
                zoom_about(&framed, zoom_scale as f32, ax, ay)
            } else {
                framed
            }
        }
        LoadedShotSource::Sequence(seq) => {
            if seq.is_empty() {
                RgbF32::zeros(w, h)
            } else {
                let src_idx = shot
                    .source_start_frame
                    .saturating_add(local_idx)
                    .min(seq.len() - 1);
                let src = &seq[src_idx];
                let mut framed = if !shot.is_locked_first_frame && has_lock {
                    warp_scale_offset(
                        src,
                        w,
                        h,
                        arc_model.framing.scale as f32,
                        arc_model.framing.offset_x as f32,
                        arc_model.framing.offset_y as f32,
                    )
                } else if src.width == w && src.height == h {
                    src.clone()
                } else {
                    resize_rgb(src, w, h)
                };
                if shot.flip_x {
                    framed = framed.flip_horizontal();
                }
                if shot.dy_offset_px.abs() > 1e-3 {
                    framed = warp_scale_offset(&framed, w, h, 1.0, 0.0, shot.dy_offset_px as f32);
                }
                if (zoom_scale - 1.0).abs() > 1e-6 {
                    zoom_about(&framed, zoom_scale as f32, ax, ay)
                } else {
                    framed
                }
            }
        }
    };

    if !shot.vfx.is_empty() {
        let arc_fn = |x: f32| arc_model.y_at(x as f64, zoom_scale, eff_tx) as f32;
        for fx in &shot.vfx {
            frame = apply_vfx(&frame, fx, local_idx, shot.frames, &arc_fn);
        }
    }

    if cutlist.grade.enabled {
        let chroma = shot.chroma_scale.unwrap_or(cutlist.grade.chroma_scale);
        frame = apply_print_grade(&frame, cutlist.grade.soften, chroma);
    }

    let frame = apply_shot_transition(frame, transition_tail.as_ref(), shot, local_idx);
    // Keep timed overlays out of the next shot's transition. Streaming borrows
    // the clean tail unless an active overlay needs to paint on this frame.
    let mut output = if local_idx + 1 == shot.frames {
        Cow::Borrowed(transition_tail.insert(frame))
    } else {
        Cow::Owned(frame)
    };
    apply_prerendered_overlays(
        &mut output,
        cutlist,
        shot,
        shot_idx,
        arc_model,
        zoom_scale,
        global_idx,
        overlays,
    );
    output
}

fn annotate_sheet_tile(
    frame: &RgbF32,
    shot: &CutShot,
    shot_idx: usize,
    global_frame: usize,
    cutlist: &CinemaCutList,
    arc_model: &ShotArcModel,
    has_lock: bool,
) -> RgbF32 {
    let tile_w = 480usize;
    let tile_h = ((tile_w as f64 * cutlist.height as f64 / cutlist.width.max(1) as f64).round()
        as usize)
        .max(120);
    let mut tile = resize_rgb(frame, tile_w, tile_h);
    let sx = tile_w as f64 / cutlist.width.max(1) as f64;
    let sy = tile_h as f64 / cutlist.height.max(1) as f64;

    // Yellow target_y tick on right margin
    let ty = (cutlist.target_y * tile_h as f64).round() as i32;
    draw_line(
        &mut tile,
        (tile_w as i32 - 20).max(0),
        ty,
        tile_w as i32 - 1,
        ty,
        [1.0, 0.92, 0.1],
        2,
    );

    if has_lock {
        let mut pts = Vec::with_capacity(48);
        for step in 0..48 {
            let x_full = step as f64 / 47.0 * (cutlist.width.saturating_sub(1)) as f64;
            let y_full = arc_model.y_at(x_full, shot.zoom_start_scale, cutlist.target_x);
            pts.push(((x_full * sx).round() as i32, (y_full * sy).round() as i32));
        }
        draw_polyline(&mut tile, &pts, [0.1, 0.92, 0.98], 1);
    }

    let label = format!(
        "#{:02} {} f={} ({}f) {:?}",
        shot_idx + 1,
        shot.id,
        global_frame,
        shot.frames,
        shot.modality
    );
    draw_label(&mut tile, 8, 8, &label, 1, [1.0, 1.0, 1.0]);
    tile
}

fn apply_shot_transition(
    frame: RgbF32,
    prev_tail: Option<&RgbF32>,
    shot: &CutShot,
    local_idx: usize,
) -> RgbF32 {
    let tf = shot.transition_frames.min(shot.frames / 2);
    if tf == 0 || local_idx >= tf {
        return frame;
    }
    let alpha = (local_idx + 1) as f32 / (tf + 1) as f32;
    match shot.transition {
        ShotTransition::Cut => frame,
        ShotTransition::Crossfade => match prev_tail {
            Some(prev) if prev.width == frame.width && prev.height == frame.height => {
                blend_rgb(prev, &frame, alpha)
            }
            _ => scale_rgb_brightness(&frame, alpha),
        },
        ShotTransition::FadeBlack => match prev_tail {
            Some(prev) if prev.width == frame.width && prev.height == frame.height => {
                if alpha < 0.5 {
                    scale_rgb_brightness(prev, 1.0 - alpha * 2.0)
                } else {
                    scale_rgb_brightness(&frame, (alpha - 0.5) * 2.0)
                }
            }
            _ => scale_rgb_brightness(&frame, alpha),
        },
    }
}

/// Pure-Rust in-memory cut-list renderer (great for unit tests & preview sheets without FFmpeg).
/// Also writes an optional 4-column annotated contact sheet if `sheet_out` is provided.
pub fn render_cutlist_frames(
    cutlist: &CinemaCutList,
    locks: &BTreeMap<String, PlateLockRecord>,
    base_dir: &Path,
    ffmpeg: Option<&Path>,
    sheet_out: Option<&Path>,
) -> io::Result<(Vec<RgbF32>, Value)> {
    let mut frames = Vec::new();
    let receipt = render_cutlist_preview(
        cutlist,
        locks,
        base_dir,
        ffmpeg,
        sheet_out,
        Some(&mut frames),
    )?;
    Ok((frames, receipt))
}

/// Render only the requested preview outputs, validating every shot source even
/// when the caller needs just the timeline receipt.
pub(super) fn render_cutlist_preview(
    cutlist: &CinemaCutList,
    locks: &BTreeMap<String, PlateLockRecord>,
    base_dir: &Path,
    ffmpeg: Option<&Path>,
    sheet_out: Option<&Path>,
    mut output_frames: Option<&mut Vec<RgbF32>>,
) -> io::Result<Value> {
    let findings = validate_cutlist(cutlist);
    if !findings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cutlist: {}", findings.join("; ")),
        ));
    }

    let resolved_sub = cutlist
        .subtitle_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| resolve_rel(base_dir, s));
    let rate = FrameRate::from_fps(cutlist.fps);
    let overlays =
        prebuild_typography_overlays(cutlist, rate, locks, resolved_sub.as_deref(), None);

    let total_frames = cutlist.total_frames();
    if let Some(frames) = &mut output_frames {
        frames
            .try_reserve_exact(total_frames)
            .map_err(io::Error::other)?;
    }
    let mut sheet_tiles = Vec::with_capacity(cutlist.shots.len());
    let mut shot_start = 0usize;
    let mut prev_tail_frame: Option<RgbF32> = None;

    for (shot_idx, shot) in cutlist.shots.iter().enumerate() {
        let lock_rec = shot
            .plate_name
            .as_deref()
            .and_then(|name| locks.get(name))
            .or_else(|| locks.get(&shot.id));
        let arc_model = ShotArcModel::from_lock(lock_rec, cutlist, shot);
        let mid_local = shot.frames / 2;
        let (requested, video_frames) = if output_frames.is_some() {
            (0..shot.frames, VideoFrames::All)
        } else if sheet_out.is_some() {
            // apply_shot_transition ends before the midpoint, so this frame
            // never needs the previous shot's tail, even for a one-frame shot.
            (
                mid_local..mid_local + 1,
                VideoFrames::One(shot.source_start_frame.saturating_add(mid_local)),
            )
        } else {
            (0..0, VideoFrames::ValidateOnly)
        };
        let source = load_shot_source(shot, base_dir, ffmpeg, cutlist, video_frames)?;
        for local_idx in requested {
            let global_idx = shot_start + local_idx;
            let frame = render_single_shot_frame(
                &source,
                shot,
                shot_idx,
                local_idx,
                global_idx,
                cutlist,
                &arc_model,
                lock_rec.is_some(),
                &overlays,
                &mut prev_tail_frame,
            );
            if sheet_out.is_some() && local_idx == mid_local {
                sheet_tiles.push(annotate_sheet_tile(
                    &frame,
                    shot,
                    shot_idx,
                    global_idx,
                    cutlist,
                    &arc_model,
                    lock_rec.is_some(),
                ));
            }
            if let Some(frames) = &mut output_frames {
                frames.push(frame.into_owned());
            }
        }
        shot_start += shot.frames;
        drop(source);
    }

    if let Some(sheet_path) = sheet_out {
        let grid = compose_grid(&sheet_tiles, 4);
        save_rgb_f32(&grid, sheet_path, 90)?;
    }

    let receipt = json!({
        "ok": true,
        "version": cutlist.version,
        "shots": cutlist.shots.len(),
        "total_frames": total_frames,
        "fps": cutlist.fps,
        "duration_s": (total_frames as f64 / cutlist.fps.max(1.0) * 1000.0).round() / 1000.0,
        "cut_frames": cutlist.cut_frames(),
        "cut_timestamps_s": cutlist.cut_timestamps_s(),
        "typography_engine": overlays.engine,
        "sheet_path": sheet_out.map(|p| p.to_string_lossy().into_owned()),
    });
    Ok(receipt)
}

fn resolve_rel(base_dir: &Path, raw: &str) -> std::path::PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

/// Publish a browser-playable WebVTT sidecar (`<out_mp4>.vtt` with `.vtt` extension)
/// from `.srt` or `.vtt` subtitle input so `<video><track kind="subtitles">` works cleanly.
fn publish_companion_vtt(subtitle_src: &Path, out_mp4: &Path) -> io::Result<std::path::PathBuf> {
    let vtt_path = out_mp4.with_extension("vtt");
    let ext = subtitle_src
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let raw = std::fs::read_to_string(subtitle_src)?;
    let vtt_content = if ext == "vtt" {
        raw
    } else if ext == "srt" {
        srt_to_vtt(&raw)
    } else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("companion VTT conversion expects .srt or .vtt, got .{ext}"),
        ));
    };
    if let Some(parent) = vtt_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&vtt_path, vtt_content)?;
    Ok(vtt_path)
}

fn escape_ffmpeg_filter_path(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace(':', "\\:")
        .replace('\'', "\\'")
}

/// Probe a rendered MP4 with `ffprobe` to verify video + audio stream presence,
/// codecs, geometry, and A/V duration synchronization.
pub fn probe_av_qa(
    ffprobe: Option<&Path>,
    mp4_path: &Path,
    expected_duration_s: f64,
    audio_requested: bool,
) -> Value {
    probe_av_qa_bounded(
        ffprobe,
        mp4_path,
        expected_duration_s,
        audio_requested,
        MEDIA_PROBE_TIMEOUT,
    )
}

fn probe_av_qa_bounded(
    ffprobe: Option<&Path>,
    mp4_path: &Path,
    expected_duration_s: f64,
    audio_requested: bool,
    timeout: Duration,
) -> Value {
    let file_bytes = std::fs::metadata(mp4_path).map(|m| m.len()).unwrap_or(0);
    let Some(probe_bin) = ffprobe else {
        return json!({
            "ok": file_bytes > 0,
            "probed": false,
            "bytes": file_bytes,
            "audio_requested": audio_requested,
            "note": "ffprobe unavailable; verified non-empty MP4 bytes only",
        });
    };
    let mut cmd = Command::new(probe_bin);
    cmd.args([
        "-v",
        "error",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(mp4_path)
    .stdin(Stdio::null());
    let out = match run_command_bounded(
        &mut cmd,
        timeout,
        PIPE_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::probe_av_qa",
    ) {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            return json!({
                "ok": false,
                "probed": false,
                "timed_out": true,
                "bytes": file_bytes,
                "audio_requested": audio_requested,
                "error": err.to_string(),
            });
        }
        Err(_) => {
            return json!({
                "ok": file_bytes > 0,
                "probed": false,
                "bytes": file_bytes,
                "audio_requested": audio_requested,
            });
        }
    };
    if !out.status.success() {
        return json!({
            "ok": false,
            "probed": true,
            "bytes": file_bytes,
            "error": format_bounded_stderr(&out.stderr, out.stderr_truncated),
        });
    }
    if out.stdout_truncated {
        return json!({
            "ok": false,
            "probed": true,
            "bytes": file_bytes,
            "error": format!("ffprobe JSON output exceeded {PIPE_CAPTURE_MAX_BYTES} byte limit"),
        });
    }
    let Ok(doc) = serde_json::from_slice::<Value>(&out.stdout) else {
        return json!({"ok": false, "probed": true, "error": "invalid ffprobe JSON"});
    };
    let streams = doc["streams"].as_array().cloned().unwrap_or_default();
    let vstream = streams.iter().find(|s| s["codec_type"] == "video");
    let astream = streams.iter().find(|s| s["codec_type"] == "audio");
    let parse_dur = |s: Option<&Value>| -> Option<f64> {
        s.and_then(|v| v.get("duration"))
            .and_then(Value::as_str)
            .and_then(|d| d.parse::<f64>().ok())
    };
    let fmt_dur = doc["format"]["duration"]
        .as_str()
        .and_then(|d| d.parse::<f64>().ok());
    let vdur = parse_dur(vstream).or(fmt_dur);
    let adur = parse_dur(astream);
    let av_drift_s = match (vdur, adur) {
        (Some(v), Some(a)) => Some(((v - a).abs() * 1000.0).round() / 1000.0),
        _ => None,
    };
    let has_video = vstream.is_some();
    let has_audio = astream.is_some();
    let mut findings = Vec::new();
    if !has_video {
        findings.push("rendered MP4 is missing a video stream".to_string());
    }
    if audio_requested && !has_audio {
        findings.push("audio was requested but rendered MP4 contains no audio stream".to_string());
    }
    if let Some(drift) = av_drift_s {
        if drift > 0.5 {
            findings.push(format!(
                "audio/video duration drift is {drift:.3}s (> 0.5s)"
            ));
        }
    }
    if let Some(v) = vdur {
        if expected_duration_s > 0.2 && (v - expected_duration_s).abs() > 0.6 {
            findings.push(format!(
                "video duration {v:.2}s differs from expected {expected_duration_s:.2}s"
            ));
        }
    }
    json!({
        "ok": findings.is_empty(),
        "probed": true,
        "bytes": file_bytes,
        "has_video": has_video,
        "has_audio": has_audio,
        "audio_requested": audio_requested,
        "video_codec": vstream.and_then(|s| s["codec_name"].as_str()),
        "audio_codec": astream.and_then(|s| s["codec_name"].as_str()),
        "width": vstream.and_then(|s| s["width"].as_u64()),
        "height": vstream.and_then(|s| s["height"].as_u64()),
        "sample_rate": astream.and_then(|s| s["sample_rate"].as_str()),
        "channels": astream.and_then(|s| s["channels"].as_u64()),
        "video_duration_s": vdur.map(|d| (d * 1000.0).round() / 1000.0),
        "audio_duration_s": adur.map(|d| (d * 1000.0).round() / 1000.0),
        "av_drift_s": av_drift_s,
        "findings": findings,
    })
}

/// Stream a cut-list directly into FFmpeg (`libx264`, bt.709, `yuv420p`, optional multi-track
/// sidechain-ducked audio mix, companion WebVTT / burned subtitles, and post-render `av_qa`)
/// while evicting each shot's decoded source immediately at every cut boundary.
pub fn render_cutlist_video(
    ffmpeg: &Path,
    cutlist: &CinemaCutList,
    locks: &BTreeMap<String, PlateLockRecord>,
    base_dir: &Path,
    out_mp4: &Path,
    sheet_out: Option<&Path>,
    crf: u8,
) -> io::Result<Value> {
    render_cutlist_video_with_rasterizer(
        ffmpeg, cutlist, locks, base_dir, out_mp4, sheet_out, crf, None,
    )
}

/// Same as [`render_cutlist_video`] with an optional caller-supplied batch HTML rasterizer
/// (e.g. `tofu-browser::pdf_print::capture_html_batch`) for network-isolated vector titles,
/// lower-thirds, and CJK+Latin burned-in subtitles.
pub fn render_cutlist_video_with_rasterizer(
    ffmpeg: &Path,
    cutlist: &CinemaCutList,
    locks: &BTreeMap<String, PlateLockRecord>,
    base_dir: &Path,
    out_mp4: &Path,
    sheet_out: Option<&Path>,
    crf: u8,
    rasterizer: Option<HtmlBatchRasterizer<'_>>,
) -> io::Result<Value> {
    let findings = validate_cutlist(cutlist);
    if !findings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cutlist: {}", findings.join("; ")),
        ));
    }
    if let Some(parent) = out_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let expected_duration_s = cutlist.total_frames() as f64 / cutlist.fps.max(1.0);
    let mut temp_mix_wav: Option<TempFileGuard> = None;
    let mut audio_qa: Option<Value> = None;

    let resolved_audio = if let Some(a) = cutlist
        .audio_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
    {
        let p = resolve_rel(base_dir, a);
        if let Ok(loaded) = load_audio_file(&p, Some(ffmpeg), Some(48000)) {
            audio_qa = Some(compute_audio_qa(&loaded, &[], None));
        }
        Some(p)
    } else if cutlist.narration_path.is_some() || cutlist.bgm_path.is_some() {
        let narr = cutlist
            .narration_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|p| resolve_rel(base_dir, p));
        let bgm = cutlist
            .bgm_path
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|p| resolve_rel(base_dir, p));
        if narr.is_some() || bgm.is_some() {
            let mix_path = out_mp4.with_extension("mix.tmp.wav");
            temp_mix_wav = Some(TempFileGuard::new(mix_path.clone()));
            let mix_receipt = mix_narration_with_bgm(
                narr.as_deref(),
                bgm.as_deref(),
                expected_duration_s,
                cutlist.bgm_gain_db,
                cutlist.duck_bgm_db,
                &mix_path,
                base_dir,
                Some(ffmpeg),
            )?;
            audio_qa = mix_receipt.get("audio_qa").cloned();
            Some(mix_path)
        } else {
            None
        }
    } else {
        None
    };

    let resolved_sub = cutlist
        .subtitle_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| resolve_rel(base_dir, s));
    let companion_vtt = match &resolved_sub {
        Some(sp) if sp.is_file() => publish_companion_vtt(sp, out_mp4).ok(),
        _ => None,
    };

    let rate = FrameRate::from_fps(cutlist.fps);
    let overlays =
        prebuild_typography_overlays(cutlist, rate, locks, resolved_sub.as_deref(), rasterizer);

    let size_arg = format!("{}x{}", cutlist.width, cutlist.height);
    let fps_arg = rate.ffmpeg_arg();
    let dur_arg = format!("{expected_duration_s:.4}");
    let mut cmd = Command::new(ffmpeg);
    cmd.args([
        "-y", "-v", "error", "-f", "rawvideo", "-pix_fmt", "rgb24", "-s", &size_arg, "-r",
        &fps_arg, "-i", "pipe:0",
    ]);

    if let Some(audio) = &resolved_audio {
        cmd.args(["-i"]).arg(audio);
    }

    if cutlist.burn_subtitles && !overlays.has_vector_subtitles() {
        if let Some(sub) = &resolved_sub {
            if sub.is_file() {
                let escaped = escape_ffmpeg_filter_path(sub);
                cmd.args(["-vf", &format!("subtitles='{escaped}'")]);
            }
        }
    }

    cmd.args([
        "-map",
        "0:v:0",
        "-c:v",
        "libx264",
        "-crf",
        &crf.to_string(),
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
        let fade_dur = 0.20f64.min(expected_duration_s * 0.2);
        let fade_st = (expected_duration_s - fade_dur).max(0.0);
        let af = format!("apad,afade=t=out:st={fade_st:.3}:d={fade_dur:.3}");
        cmd.args([
            "-map", "1:a:0", "-af", &af, "-t", &dur_arg, "-c:a", "aac", "-b:a", "192k",
        ]);
    }
    cmd.arg(out_mp4);

    let mut sheet_tiles = Vec::with_capacity(cutlist.shots.len());
    let mut global_idx = 0usize;
    let mut prev_tail_frame: Option<RgbF32> = None;

    let output = run_command_with_stdin_bounded(
        &mut cmd,
        MEDIA_RENDER_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::render_cutlist_video",
        |stdin| {
            for (shot_idx, shot) in cutlist.shots.iter().enumerate() {
                let lock_rec = shot
                    .plate_name
                    .as_deref()
                    .and_then(|name| locks.get(name))
                    .or_else(|| locks.get(&shot.id));
                let arc_model = ShotArcModel::from_lock(lock_rec, cutlist, shot);
                let source =
                    load_shot_source(shot, base_dir, Some(ffmpeg), cutlist, VideoFrames::All)?;
                let mid_local = shot.frames / 2;
                for local_idx in 0..shot.frames {
                    let frame = render_single_shot_frame(
                        &source,
                        shot,
                        shot_idx,
                        local_idx,
                        global_idx,
                        cutlist,
                        &arc_model,
                        lock_rec.is_some(),
                        &overlays,
                        &mut prev_tail_frame,
                    );
                    if sheet_out.is_some() && local_idx == mid_local {
                        sheet_tiles.push(annotate_sheet_tile(
                            &frame,
                            shot,
                            shot_idx,
                            global_idx,
                            cutlist,
                            &arc_model,
                            lock_rec.is_some(),
                        ));
                    }
                    let raw = frame.to_raw_rgb24();
                    stdin.write_all(&raw)?;
                    global_idx += 1;
                }
                drop(source);
            }
            Ok(())
        },
    )?;
    drop(temp_mix_wav.take());
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg cinema encode failed: {}",
            format_bounded_stderr(&output.stderr, output.stderr_truncated)
        )));
    }

    if let Some(sheet_path) = sheet_out {
        let grid = compose_grid(&sheet_tiles, 4);
        save_rgb_f32(&grid, sheet_path, 90)?;
    }

    let ffprobe = super::resolve_binary(None, "TOFU_FFPROBE_PATH", "ffprobe")
        .or_else(|| super::resolve_binary(None, "TOFU_FFPROBE", "ffprobe"));
    let av_qa = probe_av_qa(
        ffprobe.as_deref(),
        out_mp4,
        expected_duration_s,
        resolved_audio.is_some(),
    );
    if av_qa.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(io::Error::other(format!(
            "post-render av_qa failed: {}",
            av_qa
        )));
    }

    Ok(json!({
        "ok": true,
        "version": cutlist.version,
        "output_path": out_mp4.to_string_lossy(),
        "shots": cutlist.shots.len(),
        "total_frames": global_idx,
        "fps": cutlist.fps,
        "duration_s": (global_idx as f64 / cutlist.fps.max(1.0) * 1000.0).round() / 1000.0,
        "cut_frames": cutlist.cut_frames(),
        "cut_timestamps_s": cutlist.cut_timestamps_s(),
        "audio_muxed": resolved_audio.is_some(),
        "audio_qa": audio_qa,
        "av_qa": av_qa,
        "subtitle_vtt_path": companion_vtt.map(|p| p.to_string_lossy().into_owned()),
        "subtitles_burned": cutlist.burn_subtitles && resolved_sub.is_some(),
        "typography_engine": overlays.engine,
        "sheet_path": sheet_out.map(|p| p.to_string_lossy().into_owned()),
    }))
}

/// Fast-path audio/subtitle muxing onto an existing MP4 without re-rendering video frames
/// (copies video stream when `burn_subtitles` is false). Mixes `narration_path` + `bgm_path`
/// in pure Rust with automatic broadcast sidechain ducking when both are supplied.
pub fn mux_av_video(
    ffmpeg: &Path,
    ffprobe: Option<&Path>,
    video_path: &Path,
    audio_path: Option<&Path>,
    narration_path: Option<&Path>,
    bgm_path: Option<&Path>,
    bgm_gain_db: f32,
    duck_bgm_db: f32,
    subtitle_path: Option<&Path>,
    burn_subtitles: bool,
    out_mp4: &Path,
    base_dir: &Path,
) -> io::Result<Value> {
    if !video_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("video_path not found: {}", video_path.display()),
        ));
    }
    if let Some(parent) = out_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let initial_probe = probe_av_qa(ffprobe, video_path, 0.0, false);
    let video_dur = initial_probe
        .get("video_duration_s")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);

    let mut temp_mix: Option<TempFileGuard> = None;
    let mut audio_qa: Option<Value> = None;

    let effective_audio = if let Some(ap) = audio_path {
        if let Ok(loaded) = load_audio_file(ap, Some(ffmpeg), Some(48000)) {
            audio_qa = Some(compute_audio_qa(&loaded, &[], None));
        }
        Some(ap.to_path_buf())
    } else if narration_path.is_some() || bgm_path.is_some() {
        let mix_path = out_mp4.with_extension("mux_mix.tmp.wav");
        temp_mix = Some(TempFileGuard::new(mix_path.clone()));
        let mix_receipt = mix_narration_with_bgm(
            narration_path,
            bgm_path,
            video_dur.max(0.5),
            bgm_gain_db,
            duck_bgm_db,
            &mix_path,
            base_dir,
            Some(ffmpeg),
        )?;
        audio_qa = mix_receipt.get("audio_qa").cloned();
        Some(mix_path)
    } else {
        None
    };

    let companion_vtt = match subtitle_path {
        Some(sp) if sp.is_file() => publish_companion_vtt(sp, out_mp4).ok(),
        _ => None,
    };

    let mut cmd = Command::new(ffmpeg);
    cmd.args(["-y", "-v", "error", "-i"]).arg(video_path);
    if let Some(ap) = &effective_audio {
        cmd.args(["-i"]).arg(ap);
    }
    if burn_subtitles {
        if let Some(sp) = subtitle_path.filter(|p| p.is_file()) {
            let escaped = escape_ffmpeg_filter_path(sp);
            cmd.args([
                "-vf",
                &format!("subtitles='{escaped}'"),
                "-c:v",
                "libx264",
                "-crf",
                "18",
                "-pix_fmt",
                "yuv420p",
            ]);
        } else {
            cmd.args(["-c:v", "copy"]);
        }
    } else {
        cmd.args(["-c:v", "copy"]);
    }

    cmd.args(["-map", "0:v:0"]);
    if effective_audio.is_some() {
        cmd.args(["-map", "1:a:0"]);
        if video_dur > 0.2 {
            let fade_dur = 0.20f64.min(video_dur * 0.2);
            let fade_st = (video_dur - fade_dur).max(0.0);
            let af = format!("apad,afade=t=out:st={fade_st:.3}:d={fade_dur:.3}");
            cmd.args(["-af", &af, "-t", &format!("{video_dur:.4}")]);
        }
        cmd.args(["-c:a", "aac", "-b:a", "192k"]);
    } else {
        cmd.args(["-map", "0:a?", "-c:a", "copy"]);
    }
    cmd.args(["-movflags", "+faststart"])
        .arg(out_mp4)
        .stdin(Stdio::null());

    let out = run_command_bounded(
        &mut cmd,
        MEDIA_RENDER_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::mux_av",
    )?;
    drop(temp_mix.take());
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg cinema_mux_av failed: {}",
            format_bounded_stderr(&out.stderr, out.stderr_truncated)
        )));
    }

    let av_qa = probe_av_qa(ffprobe, out_mp4, video_dur, effective_audio.is_some());
    if av_qa.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(io::Error::other(format!(
            "cinema_mux_av av_qa failed: {av_qa}"
        )));
    }

    Ok(json!({
        "ok": true,
        "output_path": out_mp4.to_string_lossy(),
        "audio_muxed": effective_audio.is_some(),
        "audio_qa": audio_qa,
        "av_qa": av_qa,
        "subtitle_vtt_path": companion_vtt.map(|p| p.to_string_lossy().into_owned()),
        "subtitles_burned": burn_subtitles && subtitle_path.is_some(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_preview_retains_only_the_requested_source_frame() {
        let dir = std::env::temp_dir().join(format!("cinema-sequence-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        for (name, value) in [("02.png", 230), ("00.jpg", 10), ("01.PNG", 120)] {
            image::RgbImage::from_pixel(16, 8, image::Rgb([value; 3]))
                .save(dir.join(name))
                .unwrap();
        }
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1, "shots": [{"id": "a", "modality": "frames", "source_path": ".", "frames": 3}]
        }))
        .unwrap();
        let load = |selection| {
            let source =
                load_shot_source(&cutlist.shots[0], &dir, None, &cutlist, selection).unwrap();
            let LoadedShotSource::Sequence(frames) = source else {
                panic!("expected frame sequence");
            };
            frames
        };
        let all = load(VideoFrames::All);
        assert_eq!(all.len(), 3);
        assert_eq!(all[1].to_raw_rgb24()[0], 120);
        assert_eq!(all[2].to_raw_rgb24()[0], 230);
        for index in [0, 1, usize::MAX] {
            let selected = load(VideoFrames::One(index));
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].data, all[index.min(2)].data);
        }
        assert!(load(VideoFrames::ValidateOnly).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dense_and_rescaled_overlays_keep_the_full_raster() {
        let mut layer = RgbaLayer {
            width: 64,
            height: 64,
            data: vec![255; 64 * 64 * 4],
        };
        assert!(matches!(
            layer.clone().prepare(64, 64),
            PreparedLayer::Full(_)
        ));
        layer.data[4..].fill(0);
        let scaled = layer.prepare(128, 128);
        let mut frame = RgbF32::zeros(128, 128);
        scaled.composite_onto(&mut frame, 1.0);
        assert_eq!(frame.get(1, 1), [1.0; 3]);
        assert_eq!(frame.get(2, 1), [0.0; 3]);
    }

    #[test]
    fn prepared_typography_keeps_only_the_painted_span_of_each_row() {
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1, "width": 64, "height": 64,
            "shots": [{"id": "a", "modality": "still", "source_path": "a.png", "frames": 24}],
            "lower_thirds": [{"title": "Test", "start_frame": 0, "end_frame": 24}]
        }))
        .unwrap();
        let mut image = image::RgbaImage::from_pixel(64, 64, image::Rgba([255, 255, 255, 0]));
        image.put_pixel(37, 48, image::Rgba([0, 255, 0, 1]));
        image.put_pixel(38, 48, image::Rgba([255, 0, 0, 255]));
        image.put_pixel(63, 63, image::Rgba([0, 0, 255, 128]));
        let mut png = std::io::Cursor::new(Vec::new());
        image.write_to(&mut png, image::ImageFormat::Png).unwrap();
        let overlays = prebuild_typography_overlays(
            &cutlist,
            FrameRate::from_fps(cutlist.fps),
            &BTreeMap::new(),
            None,
            Some(&|_| Ok(vec![png.get_ref().clone()])),
        );
        let layer = &overlays.lower_thirds[0].1;
        let mut frame = RgbF32::zeros(64, 64);
        layer.composite_onto(&mut frame, 0.5);
        let mut expected = RgbF32::zeros(64, 64);
        expected.set(37, 48, [0.0, 0.5 / 255.0, 0.0]);
        expected.set(38, 48, [0.5, 0.0, 0.0]);
        expected.set(63, 63, [0.0, 0.0, 64.0 / 255.0]);
        assert_eq!(frame.data, expected.data);
        let PreparedLayer::Rows { spans, rgba } = layer else {
            panic!("sparse overlay should use painted rows");
        };
        assert_eq!(spans.len(), 2);
        assert_eq!(rgba.len(), 3 * 4);
    }

    #[test]
    fn webvtt_and_ffmpeg_distinguish_ntsc_from_its_six_decimal_approximation() {
        let ntsc = FrameRate::from_fps(30_000.0 / 1001.0);
        let decimal = FrameRate::from_fps(29.970030);
        assert_eq!(ntsc.ffmpeg_arg(), "30000/1001");
        assert_eq!(decimal.ffmpeg_arg(), "979001/32666");

        let cue = "WEBVTT\n\n00:00:01.001 --> 00:00:02.002\nCaption";
        assert_eq!(parse_subtitle_cues(cue, ntsc)[0].0, 30..60);
        assert_eq!(parse_subtitle_cues(cue, decimal)[0].0, 31..61);
    }

    #[test]
    fn burned_subtitles_switch_on_the_cue_boundary_during_a_crossfade() {
        assert_cue_switch(25.0, 41, "00:00:01,640", "00:00:01,720");
        assert_cue_switch(23.6, 354, "00:00:15,000", "00:00:15,080");
        assert_cue_switch(23.6, 355, "00:00:15,001", "00:00:15,085");
        assert_cue_switch(30_000.0 / 1001.0, 30, "00:00:01,001", "00:00:01,060");
        // FFmpeg can represent 23.123456 exactly but reduces 23.600001 to 118/5.
        assert_cue_switch(23.123456, 361_304, "04:20:25,000", "04:20:25,080");
        assert_cue_switch(23.600001, 354, "00:00:15,000", "00:00:15,080");
    }

    fn assert_cue_switch(fps: f64, cut: usize, boundary: &str, end: &str) {
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1, "fps": fps, "width": 2, "height": 2, "grade": {"enabled": false},
            "burn_subtitles": true,
            "shots": [
                {"id": "a", "modality": "still", "source_path": "a.png", "frames": cut},
                {"id": "b", "modality": "still", "source_path": "b.png", "frames": 4,
                 "transition": "crossfade", "transition_frames": 2}
            ]
        }))
        .unwrap();
        let source = LoadedShotSource::SinglePlate(RgbF32::zeros(2, 2));
        // The adjacent cues paint different pixels across the cut.
        let cues = parse_subtitle_cues(
            &format!("1\n00:00:00,000 --> {boundary}\nLeft\n\n2\n{boundary} --> {end}\nRight"),
            FrameRate::from_fps(cutlist.fps),
        );
        assert_eq!(cues.len(), 2);
        let pixel = |index: usize, rgba: [u8; 4]| {
            let mut data = vec![0; 16];
            data[index * 4..index * 4 + 4].copy_from_slice(&rgba);
            RgbaLayer {
                width: 2,
                height: 2,
                data,
            }
            .prepare(2, 2)
        };
        let mut overlays = PreRenderedOverlays::empty();
        overlays.subtitle_cues = vec![
            (cues[0].0.clone(), pixel(0, [255, 0, 0, 255])),
            (cues[1].0.clone(), pixel(1, [0, 255, 0, 255])),
        ];
        overlays.lower_thirds.push((
            LowerThirdSpec {
                title: "Outgoing".into(),
                subtitle: None,
                start_frame: cut - 1,
                end_frame: cut,
                accent_hex: None,
            },
            pixel(2, [0, 0, 255, 255]),
        ));
        let mut transition_tail = None;
        let mut render = |shot: &CutShot, shot_idx, local, global| {
            let arc = ShotArcModel::from_lock(None, &cutlist, shot);
            render_single_shot_frame(
                &source,
                shot,
                shot_idx,
                local,
                global,
                &cutlist,
                &arc,
                false,
                &overlays,
                &mut transition_tail,
            )
            .into_owned()
        };
        let tail = render(&cutlist.shots[0], 0, cut - 1, cut - 1);
        assert_eq!(tail.get(0, 0), [1.0, 0.0, 0.0]);
        assert_eq!(tail.get(0, 1), [0.0, 0.0, 1.0]);
        for local in 0..=2 {
            let frame = render(&cutlist.shots[1], 1, local, cut + local);
            assert_eq!(
                frame.get(0, 0),
                [0.0; 3],
                "expired cue at frame {} ({fps} fps)",
                cut + local
            );
            assert_eq!(frame.get(1, 0)[1], if local < 2 { 1.0 } else { 0.0 });
            assert_eq!(frame.get(0, 1), [0.0; 3], "expired lower third");
        }
    }

    #[test]
    fn temp_file_guard_removes_file_on_early_error_and_drop() {
        let dir = std::env::temp_dir().join(format!(
            "tofu-cinema-temp-file-guard-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("scratch.tmp.wav");
        let result: io::Result<()> = (|| {
            let _guard = TempFileGuard::new(path.clone());
            std::fs::write(&path, b"tmp")?;
            assert!(path.exists());
            Err(io::Error::other("early failure"))
        })();
        assert!(result.is_err());
        assert!(
            !path.exists(),
            "TempFileGuard must remove file on early return"
        );
        // Dropping a guard for an already-absent file must be a harmless no-op.
        drop(TempFileGuard::new(path));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(all(test, unix))]
mod bounded_exec_tests {
    use super::*;
    use crate::motion::cinema::bounded_command_tests::{make_temp_dir, write_script};
    use std::time::Duration;

    fn write_solid_png(path: &Path, width: u32, height: u32) {
        let img = image::RgbImage::from_pixel(width, height, image::Rgb([12, 34, 56]));
        img.save(path).expect("save png");
    }

    fn write_silent_wav(path: &Path, samples: u32) {
        let data_bytes = samples * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVE");
        wav.extend_from_slice(b"fmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&48_000u32.to_le_bytes());
        wav.extend_from_slice(&96_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        wav.resize(44 + data_bytes as usize, 0);
        std::fs::write(path, wav).expect("write wav");
    }

    fn kill_pidfile(pidfile: &Path) {
        if let Ok(raw) = std::fs::read_to_string(pidfile) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
        }
    }

    fn pidfile_alive(pidfile: &Path) -> Option<(String, bool)> {
        let raw = std::fs::read_to_string(pidfile).ok()?;
        let pid = raw.trim().to_string();
        if pid.is_empty() {
            return None;
        }
        let alive = Command::new("kill")
            .args(["-0", &pid])
            .status()
            .is_ok_and(|s| s.success());
        Some((pid, alive))
    }

    #[test]
    fn probe_av_qa_times_out_hung_stub_ffprobe() {
        let dir = make_temp_dir("compositor-probe-timeout");
        let script = dir.join("ffprobe");
        let pidfile = dir.join("probe.pid");
        let mp4 = dir.join("sample.mp4");
        std::fs::write(&mp4, b"mp4!").expect("write dummy mp4");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        );
        let script_c = script.clone();
        let mp4_c = mp4.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let _ = tx.send(probe_av_qa_bounded(
                Some(&script_c),
                &mp4_c,
                1.0,
                false,
                Duration::from_millis(80),
            ));
        });
        let val = match rx.recv_timeout(Duration::from_millis(1200)) {
            Ok(val) => {
                let _ = handle.join();
                val
            }
            Err(_) => {
                kill_pidfile(&pidfile);
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("probe_av_qa did not time out hung stub ffprobe promptly");
            }
        };
        assert_eq!(val["ok"], json!(false), "val={val}");
        assert_eq!(val["probed"], json!(false), "val={val}");
        assert_eq!(val["timed_out"], json!(true), "val={val}");
        if let Some((pid, alive)) = pidfile_alive(&pidfile) {
            if alive {
                kill_pidfile(&pidfile);
            }
            assert!(!alive, "hung ffprobe pid {pid} survived timeout");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_cutlist_video_handles_simultaneous_stdin_and_stderr_without_deadlock() {
        let dir = make_temp_dir("compositor-cutlist-deadlock");
        let plate = dir.join("plate.png");
        let script = dir.join("ffmpeg");
        let pidfile = dir.join("ffmpeg.pid");
        let lenfile = dir.join("stdin.len");
        let out_mp4 = dir.join("out.mp4");
        write_solid_png(&plate, 160, 160);
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\n(dd if=/dev/zero bs=4096 count=72 2>/dev/null) >&2\nwc -c > '{}'\nprintf 'fake' > '{}'\n",
                pidfile.display(),
                lenfile.display(),
                out_mp4.display()
            ),
        );
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1,
            "width": 160,
            "height": 160,
            "fps": 24.0,
            "grade": {"enabled": false},
            "shots": [{"id": "s1", "modality": "still", "source_path": "plate.png", "frames": 4}]
        }))
        .expect("cutlist");
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let script_c = script.clone();
        let dir_c = dir.clone();
        let out_c = out_mp4.clone();
        let handle = std::thread::spawn(move || {
            let _ = tx.send(render_cutlist_video(
                &script_c,
                &cutlist,
                &BTreeMap::new(),
                &dir_c,
                &out_c,
                None,
                18,
            ));
        });
        let res = match rx.recv_timeout(Duration::from_millis(4000)) {
            Ok(res) => {
                let _ = handle.join();
                res
            }
            Err(_) => {
                kill_pidfile(&pidfile);
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("render_cutlist_video deadlocked on simultaneous stdin and stderr");
            }
        };
        if let Err(ref err) = res {
            assert!(
                err.to_string().contains("post-render av_qa failed"),
                "unexpected render_cutlist_video error: {err}"
            );
        }
        let received = std::fs::read_to_string(&lenfile)
            .expect("stdin len file")
            .trim()
            .parse::<usize>()
            .expect("parse stdin len");
        assert_eq!(received, 160 * 160 * 3 * 4);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_cutlist_video_broken_pipe_includes_ffmpeg_stderr() {
        let dir = make_temp_dir("compositor-cutlist-broken-pipe");
        let plate = dir.join("plate.png");
        let script = dir.join("ffmpeg");
        let out_mp4 = dir.join("out.mp4");
        write_solid_png(&plate, 160, 160);
        write_script(
            &script,
            "#!/bin/sh\necho 'synthetic-codec-failure' >&2\nexit 1\n",
        );
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1,
            "width": 160,
            "height": 160,
            "fps": 24.0,
            "grade": {"enabled": false},
            "shots": [{"id": "s1", "modality": "still", "source_path": "plate.png", "frames": 4}]
        }))
        .expect("cutlist");
        let err = render_cutlist_video(
            &script,
            &cutlist,
            &BTreeMap::new(),
            &dir,
            &out_mp4,
            None,
            18,
        )
        .expect_err("early-exiting ffmpeg must fail");
        assert!(
            err.to_string().contains("synthetic-codec-failure"),
            "expected stderr in error, got: {err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_cutlist_video_early_error_cleans_up_temp_mix_and_child() {
        let dir = make_temp_dir("compositor-cutlist-early-err");
        let plate = dir.join("plate.png");
        let wav = dir.join("narr.wav");
        let script = dir.join("ffmpeg");
        let pidfile = dir.join("ffmpeg.pid");
        let out_mp4 = dir.join("out.mp4");
        let mix_path = out_mp4.with_extension("mix.tmp.wav");
        write_solid_png(&plate, 2, 2);
        write_silent_wav(&wav, 4800);
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        );
        let cutlist: CinemaCutList = serde_json::from_value(json!({
            "version": 1,
            "width": 2,
            "height": 2,
            "fps": 24.0,
            "grade": {"enabled": false},
            "narration_path": "narr.wav",
            "shots": [
                {"id": "s1", "modality": "still", "source_path": "plate.png", "frames": 1},
                {"id": "s2", "modality": "still", "source_path": "missing.png", "frames": 1}
            ]
        }))
        .expect("cutlist");
        let err = render_cutlist_video(
            &script,
            &cutlist,
            &BTreeMap::new(),
            &dir,
            &out_mp4,
            None,
            18,
        )
        .expect_err("missing second shot must fail");
        let err_msg = err.to_string();
        assert!(
            err_msg.contains("cannot open image")
                || err_msg.contains("No such file")
                || err_msg.contains("missing.png")
                || err.kind() == io::ErrorKind::NotFound,
            "unexpected error: {err}"
        );
        let mix_exists = mix_path.exists();
        let child_status = pidfile_alive(&pidfile);
        if matches!(child_status, Some((_, true))) {
            kill_pidfile(&pidfile);
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!mix_exists, "temp mix wav leaked on early error");
        if let Some((pid, alive)) = child_status {
            assert!(!alive, "ffmpeg child pid {pid} leaked on early error");
        }
    }

    #[test]
    fn mux_av_video_spawn_error_removes_temp_mix() {
        let dir = make_temp_dir("compositor-mux-spawn-err");
        let video = dir.join("in.mp4");
        let wav = dir.join("narr.wav");
        let out_mp4 = dir.join("out.mp4");
        let mix_path = out_mp4.with_extension("mux_mix.tmp.wav");
        let missing_ffmpeg = dir.join("no-such-ffmpeg");
        std::fs::write(&video, b"mp4!").expect("write dummy video");
        write_silent_wav(&wav, 4800);
        let err = mux_av_video(
            &missing_ffmpeg,
            None,
            &video,
            None,
            Some(&wav),
            None,
            -12.0,
            -10.0,
            None,
            false,
            &out_mp4,
            &dir,
        )
        .expect_err("missing ffmpeg must fail");
        assert_eq!(err.kind(), io::ErrorKind::NotFound, "err={err}");
        let mix_exists = mix_path.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!mix_exists, "mux temp mix wav leaked on spawn error");
    }

    #[test]
    fn probe_av_qa_caps_oversized_stdout_and_stderr() {
        let dir = make_temp_dir("compositor-probe-caps");
        let mp4 = dir.join("sample.mp4");
        std::fs::write(&mp4, b"mp4!").expect("write dummy mp4");

        let big_stdout = dir.join("ffprobe-stdout");
        write_script(
            &big_stdout,
            "#!/bin/sh\ndd if=/dev/zero bs=4096 count=140 2>/dev/null\n",
        );
        let out_val =
            probe_av_qa_bounded(Some(&big_stdout), &mp4, 1.0, false, Duration::from_secs(5));
        assert_eq!(out_val["ok"], json!(false), "out_val={out_val}");
        assert!(
            out_val["error"]
                .as_str()
                .is_some_and(|msg| msg.contains("byte limit")),
            "out_val={out_val}"
        );

        let big_stderr = dir.join("ffprobe-stderr");
        write_script(
            &big_stderr,
            "#!/bin/sh\n(dd if=/dev/zero bs=4096 count=140 2>/dev/null) >&2\nexit 1\n",
        );
        let err_val =
            probe_av_qa_bounded(Some(&big_stderr), &mp4, 1.0, false, Duration::from_secs(5));
        assert_eq!(err_val["ok"], json!(false), "err_val={err_val}");
        assert!(
            err_val["error"]
                .as_str()
                .is_some_and(|msg| msg.ends_with("[truncated]")),
            "err_val={err_val}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
