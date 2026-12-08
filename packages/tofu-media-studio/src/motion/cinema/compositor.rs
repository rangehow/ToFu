//! Unified multi-modality cinema compositor, curved anchor-following title renderer,
//! contact-sheet generator, and A/B vertical comparison video renderer (pure-Rust
//! generalization of `zahT3/china/v98.py` + `cut_v915.py`).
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

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use super::anchor_lock::{screen_arc_y, solve_framing, AnchorMode, DetectedAnchor, FramingSolution, PlateLockRecord};
use super::cadence::{decode_video_frames, load_frame_sequence};
use super::cutlist::{
    validate_cutlist, CinemaCutList, CreditWatermarkSpec, CurvedTitleSpec, CutShot, ShotModality,
};
use super::image_ops::{
    apply_print_grade, compose_grid, draw_label, draw_line, draw_polyline, gaussian_blur_gray,
    glyph_5x7, load_rgb_f32, resize_rgb, save_rgb_f32, warp_scale_offset, zoom_about, GrayF32,
    RgbF32,
};
use super::vfx::apply_vfx;

struct ShotArcModel {
    anchor: DetectedAnchor,
    plate_w: usize,
    plate_h: usize,
    framing: FramingSolution,
    dc_offset: f64,
    canvas_h: usize,
    target_y: f64,
}

impl ShotArcModel {
    fn from_lock(
        lock: Option<&PlateLockRecord>,
        cutlist: &CinemaCutList,
        shot: &CutShot,
    ) -> Self {
        if let Some(rec) = lock {
            let framing = solve_framing(
                &rec.anchor,
                rec.width,
                rec.height,
                cutlist.width,
                cutlist.height,
                cutlist.target_x,
                cutlist.target_y,
                cutlist.sag_target,
                cutlist.max_scale,
                shot.dc_offset,
            );
            Self {
                anchor: rec.anchor.clone(),
                plate_w: rec.width,
                plate_h: rec.height,
                framing,
                dc_offset: shot.dc_offset,
                canvas_h: cutlist.height,
                target_y: cutlist.target_y,
            }
        } else {
            let flat = DetectedAnchor {
                mode: AnchorMode::HorizonLine,
                c: cutlist.target_y,
                t: 0.0,
                s: 0.0,
                vertex_x: cutlist.target_x,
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
                vertex_x: cutlist.target_x,
                vertex_y: cutlist.target_y,
            };
            Self {
                anchor: flat,
                plate_w: cutlist.width,
                plate_h: cutlist.height,
                framing,
                dc_offset: shot.dc_offset,
                canvas_h: cutlist.height,
                target_y: cutlist.target_y,
            }
        }
    }

    fn y_at(&self, screen_x: f64, zoom_scale: f64, target_x: f64) -> f64 {
        let ax = target_x * self.plate_w.max(1) as f64;
        let _ = ax;
        let base_y = screen_arc_y(
            &self.anchor,
            self.plate_w,
            self.plate_h,
            &self.framing,
            screen_x,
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
pub fn overlay_curved_title(
    img: &mut RgbF32,
    spec: &CurvedTitleSpec,
    arc_y: &dyn Fn(f64) -> f64,
) {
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
    canvas_w: usize,
    canvas_h: usize,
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
        ShotModality::Frames => Ok(LoadedShotSource::Sequence(load_frame_sequence(&resolved)?)),
        ShotModality::Video | ShotModality::HtmlMotion => {
            if resolved.is_dir() {
                Ok(LoadedShotSource::Sequence(load_frame_sequence(&resolved)?))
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
                    Some((canvas_w, canvas_h))
                } else {
                    None
                };
                Ok(LoadedShotSource::Sequence(decode_video_frames(
                    ff,
                    &resolved,
                    target_size,
                )?))
            }
        }
    }
}

fn render_single_shot_frame(
    source: &LoadedShotSource,
    shot: &CutShot,
    local_idx: usize,
    global_idx: usize,
    cutlist: &CinemaCutList,
    arc_model: &ShotArcModel,
    has_lock: bool,
) -> RgbF32 {
    let w = cutlist.width;
    let h = cutlist.height;
    let zoom_scale = (shot.zoom_start_scale + shot.zoom_rate * local_idx as f64).max(0.5);
    let ax = (cutlist.target_x * w as f64) as f32;
    let ay = (cutlist.target_y * h as f64) as f32;

    let mut frame = match source {
        LoadedShotSource::SinglePlate(plate) => {
            let framed = if has_lock {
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
                let src_idx = (shot.source_start_frame + local_idx).min(seq.len() - 1);
                let src = &seq[src_idx];
                let framed = if !shot.is_locked_first_frame && has_lock {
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
                if (zoom_scale - 1.0).abs() > 1e-6 {
                    zoom_about(&framed, zoom_scale as f32, ax, ay)
                } else {
                    framed
                }
            }
        }
    };

    if !shot.vfx.is_empty() {
        let arc_fn = |x: f32| arc_model.y_at(x as f64, zoom_scale, cutlist.target_x) as f32;
        for fx in &shot.vfx {
            frame = apply_vfx(&frame, fx, local_idx, shot.frames, &arc_fn);
        }
    }

    if cutlist.grade.enabled {
        frame = apply_print_grade(&frame, cutlist.grade.soften, cutlist.grade.chroma_scale);
    }

    if let Some(title) = &cutlist.title_overlay {
        if global_idx >= title.start_frame && global_idx < title.end_frame {
            let arc_fn = |x: f64| arc_model.y_at(x, zoom_scale, cutlist.target_x);
            overlay_curved_title(&mut frame, title, &arc_fn);
        }
    }

    if let Some(credit) = &cutlist.credit_overlay {
        overlay_credit_watermark(&mut frame, credit, global_idx);
    }

    frame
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

/// Pure-Rust in-memory cut-list renderer (great for unit tests & preview sheets without FFmpeg).
/// Also writes an optional 4-column annotated contact sheet if `sheet_out` is provided.
pub fn render_cutlist_frames(
    cutlist: &CinemaCutList,
    locks: &BTreeMap<String, PlateLockRecord>,
    base_dir: &Path,
    ffmpeg: Option<&Path>,
    sheet_out: Option<&Path>,
) -> io::Result<(Vec<RgbF32>, Value)> {
    let findings = validate_cutlist(cutlist);
    if !findings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cutlist: {}", findings.join("; ")),
        ));
    }

    let mut all_frames = Vec::with_capacity(cutlist.total_frames());
    let mut sheet_tiles = Vec::with_capacity(cutlist.shots.len());
    let mut global_idx = 0usize;

    for (shot_idx, shot) in cutlist.shots.iter().enumerate() {
        let lock_rec = shot
            .plate_name
            .as_deref()
            .and_then(|name| locks.get(name))
            .or_else(|| locks.get(&shot.id));
        let arc_model = ShotArcModel::from_lock(lock_rec, cutlist, shot);
        // Load shot source once and drop at cut boundary (strict memory eviction).
        let source = load_shot_source(shot, base_dir, ffmpeg, cutlist.width, cutlist.height)?;
        let mid_local = shot.frames / 2;

        for local_idx in 0..shot.frames {
            let frame = render_single_shot_frame(
                &source,
                shot,
                local_idx,
                global_idx,
                cutlist,
                &arc_model,
                lock_rec.is_some(),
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
            all_frames.push(frame);
            global_idx += 1;
        }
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
        "total_frames": all_frames.len(),
        "fps": cutlist.fps,
        "duration_s": (all_frames.len() as f64 / cutlist.fps.max(1.0) * 1000.0).round() / 1000.0,
        "cut_frames": cutlist.cut_frames(),
        "cut_timestamps_s": cutlist.cut_timestamps_s(),
        "sheet_path": sheet_out.map(|p| p.to_string_lossy().into_owned()),
    });
    Ok((all_frames, receipt))
}

/// Stream a cut-list directly into FFmpeg (`libx264`, bt.709, `yuv420p`, optional audio mux)
/// while evicting each shot's decoded source immediately at every cut boundary.
#[allow(clippy::too_many_arguments)]
pub fn render_cutlist_video(
    ffmpeg: &Path,
    cutlist: &CinemaCutList,
    locks: &BTreeMap<String, PlateLockRecord>,
    base_dir: &Path,
    out_mp4: &Path,
    sheet_out: Option<&Path>,
    crf: u8,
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

    let size_arg = format!("{}x{}", cutlist.width, cutlist.height);
    let fps_arg = format!("{:.6}", cutlist.fps);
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
        &size_arg,
        "-r",
        &fps_arg,
        "-i",
        "pipe:0",
    ]);

    let resolved_audio = cutlist.audio_path.as_deref().map(|a| {
        let p = Path::new(a);
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            base_dir.join(p)
        }
    });
    if let Some(audio) = &resolved_audio {
        cmd.args(["-i"]).arg(audio);
    }

    cmd.args([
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
        cmd.args(["-c:a", "aac", "-b:a", "192k", "-shortest"]);
    }
    cmd.arg(out_mp4)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("failed to open ffmpeg stdin pipe"))?;

    let mut sheet_tiles = Vec::with_capacity(cutlist.shots.len());
    let mut global_idx = 0usize;

    for (shot_idx, shot) in cutlist.shots.iter().enumerate() {
        let lock_rec = shot
            .plate_name
            .as_deref()
            .and_then(|name| locks.get(name))
            .or_else(|| locks.get(&shot.id));
        let arc_model = ShotArcModel::from_lock(lock_rec, cutlist, shot);
        let source = load_shot_source(
            shot,
            base_dir,
            Some(ffmpeg),
            cutlist.width,
            cutlist.height,
        )?;
        let mid_local = shot.frames / 2;

        for local_idx in 0..shot.frames {
            let frame = render_single_shot_frame(
                &source,
                shot,
                local_idx,
                global_idx,
                cutlist,
                &arc_model,
                lock_rec.is_some(),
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

    drop(stdin);
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg cinema encode failed: {}",
            String::from_utf8_lossy(&output.stderr)
        )));
    }

    if let Some(sheet_path) = sheet_out {
        let grid = compose_grid(&sheet_tiles, 4);
        save_rgb_f32(&grid, sheet_path, 90)?;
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
        "sheet_path": sheet_out.map(|p| p.to_string_lossy().into_owned()),
    }))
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
    let n = prev_frames.len().max(curr_frames.len());
    if n == 0 {
        return Vec::new();
    }
    let half_h = (out_h / 2).max(64);
    let total_h = half_h * 2;
    let bar_h = 10usize;
    let img_h = half_h.saturating_sub(bar_h);

    let prev_motion = compute_frame_diffs(prev_frames);
    let curr_motion = compute_frame_diffs(curr_frames);
    let prev_cuts = detect_simple_cuts(&prev_motion);
    let curr_cuts = detect_simple_cuts(&curr_motion);

    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        let mut canvas = RgbF32::zeros(out_w, total_h);

        if !prev_frames.is_empty() {
            let p = resize_rgb(&prev_frames[i.min(prev_frames.len() - 1)], out_w, img_h);
            blit_rgb(&mut canvas, &p, 0, 0);
            draw_label(&mut canvas, 10, 8, prev_label, 2, [1.0, 0.85, 0.35]);
            draw_motion_bar(
                &mut canvas,
                img_h,
                bar_h,
                &prev_motion,
                &prev_cuts,
                i.min(prev_motion.len().saturating_sub(1)),
            );
        }
        if !curr_frames.is_empty() {
            let c = resize_rgb(&curr_frames[i.min(curr_frames.len() - 1)], out_w, img_h);
            blit_rgb(&mut canvas, &c, 0, half_h);
            draw_label(
                &mut canvas,
                10,
                half_h as i32 + 8,
                curr_label,
                2,
                [0.45, 0.95, 1.0],
            );
            draw_motion_bar(
                &mut canvas,
                half_h + img_h,
                bar_h,
                &curr_motion,
                &curr_cuts,
                i.min(curr_motion.len().saturating_sub(1)),
            );
        }
        out.push(canvas);
    }
    out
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

fn blit_rgb(dst: &mut RgbF32, src: &RgbF32, ox: usize, oy: usize) {
    let w = src.width.min(dst.width.saturating_sub(ox));
    let h = src.height.min(dst.height.saturating_sub(oy));
    for y in 0..h {
        for x in 0..w {
            dst.set(ox + x, oy + y, src.get(x, y));
        }
    }
}

fn draw_motion_bar(
    canvas: &mut RgbF32,
    y0: usize,
    bar_h: usize,
    motion: &[f32],
    cuts: &[bool],
    cur_idx: usize,
) {
    if motion.is_empty() || canvas.width == 0 {
        return;
    }
    let n = motion.len();
    for x in 0..canvas.width {
        let fi = (x * n / canvas.width).min(n - 1);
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
    let half_h = (height / 2).max(64);
    let prev = decode_video_frames(ffmpeg, prev_video, Some((width, half_h)))?;
    let curr = decode_video_frames(ffmpeg, curr_video, Some((width, half_h)))?;
    let frames = compose_ab_comparison_frames(&prev, &curr, prev_label, curr_label, width, height);
    if frames.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "comparison inputs contain zero frames",
        ));
    }
    if let Some(parent) = out_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let w = frames[0].width;
    let h = frames[0].height;
    let mut child = Command::new(ffmpeg)
        .args([
            "-y",
            "-v",
            "error",
            "-f",
            "rawvideo",
            "-pix_fmt",
            "rgb24",
            "-s",
            &format!("{w}x{h}"),
            "-r",
            &format!("{fps:.6}"),
            "-i",
            "pipe:0",
            "-c:v",
            "libx264",
            "-crf",
            "18",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(out_mp4)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("failed to open ffmpeg stdin"))?;
    for f in &frames {
        stdin.write_all(&f.to_raw_rgb24())?;
    }
    drop(stdin);
    let out = child.wait_with_output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg comparison encode failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    Ok(json!({
        "ok": true,
        "output_path": out_mp4.to_string_lossy(),
        "frames": frames.len(),
        "prev_frames": prev.len(),
        "curr_frames": curr.len(),
        "width": w,
        "height": h,
        "fps": fps,
    }))
}
