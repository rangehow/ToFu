//! Pure-Rust cinema finishing, living-backdrop optical blur & ink scrim,
//! cinema trailer transitions (`zoom_dissolve`, `soft_wipe`), and frame-accurate
//! `rustfft` audio-reactive spectrum extraction.

use std::f32::consts::PI;

use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cutlist::ShotTransition;
use super::image_ops::{blend_rgb, resize_rgb, scale_rgb_brightness, zoom_about, RgbF32};
use super::score::AudioBuffer;

/// Unified optical film finishing applied cleanly across every frame so
/// live UI workbenches and cinema footage share one cohesive visual world.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FilmFinishSpec {
    /// Radial lens corner falloff in `[0.0, 0.75]` (e.g. `0.22`).
    #[serde(default)]
    pub vignette_strength: f32,
    /// Deterministic fine 35mm luminance micro-grain amplitude in `[0.0, 0.08]` (e.g. `0.011`).
    #[serde(default)]
    pub grain_strength: f32,
    /// Subtle color multiplier unifying shadows & highlights (e.g. `[1.012, 1.0, 0.982]`).
    #[serde(default = "default_neutral_tint")]
    pub warm_tint: [f32; 3],
    /// Deterministic grain RNG seed.
    #[serde(default = "default_finish_seed")]
    pub seed: u64,
}

fn default_neutral_tint() -> [f32; 3] {
    [1.0, 1.0, 1.0]
}

fn default_finish_seed() -> u64 {
    20261226
}

impl Default for FilmFinishSpec {
    fn default() -> Self {
        Self {
            vignette_strength: 0.0,
            grain_strength: 0.0,
            warm_tint: default_neutral_tint(),
            seed: default_finish_seed(),
        }
    }
}

#[inline]
fn splitmix_hash(mut x: u64) -> f32 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^= x >> 31;
    // Map to [-1.0, 1.0]
    ((x >> 40) as f32 / ((1u64 << 24) as f32)) * 2.0 - 1.0
}

/// Apply subtle optical lens vignette, warm archival print tint, and deterministic
/// 35mm micro-grain in place.
pub fn apply_film_finish(frame: &mut RgbF32, spec: &FilmFinishSpec, frame_idx: usize) {
    let vig = spec.vignette_strength.clamp(0.0, 0.75);
    let grain = spec.grain_strength.clamp(0.0, 0.08);
    let tint = spec.warm_tint;
    let has_tint = (tint[0] - 1.0).abs() > 1e-4
        || (tint[1] - 1.0).abs() > 1e-4
        || (tint[2] - 1.0).abs() > 1e-4;
    if vig <= 1e-5 && grain <= 1e-5 && !has_tint {
        return;
    }
    let w = frame.width.max(1);
    let h = frame.height.max(1);
    let inv_w = 2.0 / w as f32;
    let inv_h = 2.0 / h as f32;
    let f_seed = spec
        .seed
        .wrapping_add((frame_idx as u64).wrapping_mul(0x517C_C1B7_2722_0A95));

    for y in 0..h {
        let ny = y as f32 * inv_h - 1.0;
        let ny2 = ny * ny;
        let row_seed = f_seed.wrapping_add((y as u64).wrapping_mul(0x9E37_79B1));
        for x in 0..w {
            let nx = x as f32 * inv_w - 1.0;
            let r2 = (nx * nx + ny2).min(2.0);
            // Smooth optical cos^4-like radial falloff starting outside r=0.55
            let edge = ((r2 - 0.30).max(0.0) / 1.70).clamp(0.0, 1.0);
            let v_mul = 1.0 - vig * edge * edge;
            let g = if grain > 1e-5 {
                splitmix_hash(row_seed.wrapping_add(x as u64)) * grain
            } else {
                0.0
            };
            let idx = (y * w + x) * 3;
            for c in 0..3 {
                let v = frame.data[idx + c] * tint[c] * v_mul + g;
                frame.data[idx + c] = v.clamp(0.0, 1.0);
            }
        }
    }
}

/// Fast O(W*H) 3-pass separable box blur approximating a Gaussian with sigma `radius_px`.
fn box_blur_rgb_once(src: &RgbF32, radius: usize) -> RgbF32 {
    if radius == 0 || src.width < 2 || src.height < 2 {
        return src.clone();
    }
    let w = src.width;
    let h = src.height;
    let r = radius as isize;
    let diam = (2 * radius + 1) as f32;
    let inv_d = 1.0 / diam;

    let mut horiz = RgbF32::zeros(w, h);
    for y in 0..h {
        let mut acc = [0.0f32; 3];
        for k in -r..=r {
            let sx = k.clamp(0, w as isize - 1) as usize;
            let p = src.get(sx, y);
            acc[0] += p[0];
            acc[1] += p[1];
            acc[2] += p[2];
        }
        for x in 0..w {
            horiz.set(x, y, [acc[0] * inv_d, acc[1] * inv_d, acc[2] * inv_d]);
            let rem_x = (x as isize - r).clamp(0, w as isize - 1) as usize;
            let add_x = (x as isize + r + 1).clamp(0, w as isize - 1) as usize;
            let p_rem = src.get(rem_x, y);
            let p_add = src.get(add_x, y);
            acc[0] += p_add[0] - p_rem[0];
            acc[1] += p_add[1] - p_rem[1];
            acc[2] += p_add[2] - p_rem[2];
        }
    }

    let mut out = RgbF32::zeros(w, h);
    for x in 0..w {
        let mut acc = [0.0f32; 3];
        for k in -r..=r {
            let sy = k.clamp(0, h as isize - 1) as usize;
            let p = horiz.get(x, sy);
            acc[0] += p[0];
            acc[1] += p[1];
            acc[2] += p[2];
        }
        for y in 0..h {
            out.set(x, y, [acc[0] * inv_d, acc[1] * inv_d, acc[2] * inv_d]);
            let rem_y = (y as isize - r).clamp(0, h as isize - 1) as usize;
            let add_y = (y as isize + r + 1).clamp(0, h as isize - 1) as usize;
            let p_rem = horiz.get(x, rem_y);
            let p_add = horiz.get(x, add_y);
            acc[0] += p_add[0] - p_rem[0];
            acc[1] += p_add[1] - p_rem[1];
            acc[2] += p_add[2] - p_rem[2];
        }
    }
    out
}

/// Transform a real moving cinema frame into a velvet living backdrop via fast
/// downscaled optical blur + warm ink scrim so serif typography floats cleanly on top.
pub fn apply_living_backdrop(src: &RgbF32, blur_px: f32, dim: f32, tint_rgb: [f32; 3]) -> RgbF32 {
    let mut out = if blur_px > 0.5 && src.width >= 16 && src.height >= 16 {
        let ds = if blur_px >= 6.0 { 4usize } else { 2usize };
        let sw = (src.width / ds).max(8);
        let sh = (src.height / ds).max(8);
        let r = ((blur_px / ds as f32).round() as usize).clamp(1, 24);
        let small = resize_rgb(src, sw, sh);
        let b1 = box_blur_rgb_once(&small, r);
        let b2 = box_blur_rgb_once(&b1, r);
        resize_rgb(&b2, src.width, src.height)
    } else {
        src.clone()
    };

    let d = dim.clamp(0.0, 0.95);
    if d > 1e-4 {
        let inv = 1.0 - d;
        for px in out.data.chunks_exact_mut(3) {
            px[0] = (px[0] * inv + tint_rgb[0] * d).clamp(0.0, 1.0);
            px[1] = (px[1] * inv + tint_rgb[1] * d).clamp(0.0, 1.0);
            px[2] = (px[2] * inv + tint_rgb[2] * d).clamp(0.0, 1.0);
        }
    }
    out
}

/// Blend `prev` (outgoing) into `curr` (incoming) using cinema-grade transitions.
pub fn blend_cinema_transition(
    prev: Option<&RgbF32>,
    curr: &RgbF32,
    transition: &ShotTransition,
    alpha: f32,
) -> RgbF32 {
    let t = alpha.clamp(0.0, 1.0);
    // Smooth cubic ease-in-out for cinematic fluidity
    let ease = t * t * (3.0 - 2.0 * t);
    match transition {
        ShotTransition::Cut => curr.clone(),
        ShotTransition::Crossfade => match prev {
            Some(p) if p.width == curr.width && p.height == curr.height => blend_rgb(p, curr, ease),
            _ => scale_rgb_brightness(curr, ease),
        },
        ShotTransition::FadeBlack => match prev {
            Some(p) if p.width == curr.width && p.height == curr.height => {
                if t < 0.5 {
                    scale_rgb_brightness(p, 1.0 - t * 2.0)
                } else {
                    scale_rgb_brightness(curr, (t - 0.5) * 2.0)
                }
            }
            _ => scale_rgb_brightness(curr, ease),
        },
        ShotTransition::ZoomDissolve => match prev {
            Some(p) if p.width == curr.width && p.height == curr.height => {
                let cx = curr.width as f32 * 0.5;
                let cy = curr.height as f32 * 0.5;
                let out_z = zoom_about(p, 1.0 + 0.036 * ease, cx, cy);
                let in_z = zoom_about(curr, 1.036 - 0.036 * ease, cx, cy);
                blend_rgb(&out_z, &in_z, ease)
            }
            _ => scale_rgb_brightness(curr, ease),
        },
        ShotTransition::SoftWipe => match prev {
            Some(p) if p.width == curr.width && p.height == curr.height => {
                let w = curr.width;
                let h = curr.height;
                let feather = (w as f32 * 0.14).max(12.0);
                let edge_x = ease * (w as f32 + feather) - feather * 0.5;
                let mut out = RgbF32::zeros(w, h);
                for x in 0..w {
                    let dx = x as f32 - edge_x;
                    // a = 1 left of wipe edge (incoming), 0 right of edge (outgoing)
                    let a = (0.5 - dx / feather).clamp(0.0, 1.0);
                    let glow = (1.0 - (dx.abs() / (feather * 0.45)).min(1.0)).powi(2) * 0.14;
                    let inv = 1.0 - a;
                    for y in 0..h {
                        let op = p.get(x, y);
                        let ip = curr.get(x, y);
                        out.set(
                            x,
                            y,
                            [
                                (op[0] * inv + ip[0] * a + glow * 0.85).clamp(0.0, 1.0),
                                (op[1] * inv + ip[1] * a + glow * 0.70).clamp(0.0, 1.0),
                                (op[2] * inv + ip[2] * a + glow * 0.42).clamp(0.0, 1.0),
                            ],
                        );
                    }
                }
                out
            }
            _ => scale_rgb_brightness(curr, ease),
        },
    }
}

/// Pure-Rust per-video-frame log-spaced FFT spectrum, RMS envelope, and spectral-flux
/// onset pulse extractor (powered by `rustfft`, zero Python dependencies).
pub fn extract_frame_fft_bands(
    buf: &AudioBuffer,
    fps: f64,
    bands: usize,
    total_frames: Option<usize>,
) -> Value {
    let sr = buf.sample_rate.max(1) as f64;
    let mono = buf.to_mono();
    let band_count = bands.clamp(4, 128);
    let fps_safe = fps.clamp(1.0, 120.0);
    let n_frames = total_frames
        .unwrap_or_else(|| ((buf.duration_s() * fps_safe).round() as usize).max(1))
        .max(1);
    let win_size = 2048usize;
    let bins = win_size / 2 + 1;
    let hann: Vec<f32> = (0..win_size)
        .map(|i| 0.5 - 0.5 * (2.0 * PI * i as f32 / win_size as f32).cos())
        .collect();

    // Log-spaced frequency band boundaries from 55 Hz to min(11000 Hz, sr/2 * 0.92).
    let f_min = 55.0f64;
    let f_max = (sr * 0.46).clamp(f_min * 2.0, 11_000.0);
    let mut bin_ranges: Vec<(usize, usize)> = Vec::with_capacity(band_count);
    for b in 0..band_count {
        let lo_hz = f_min * (f_max / f_min).powf(b as f64 / band_count as f64);
        let hi_hz = f_min * (f_max / f_min).powf((b + 1) as f64 / band_count as f64);
        let lo_bin = ((lo_hz * win_size as f64 / sr).floor() as usize).clamp(1, bins - 1);
        let hi_bin = ((hi_hz * win_size as f64 / sr).ceil() as usize).clamp(lo_bin + 1, bins);
        bin_ranges.push((lo_bin, hi_bin));
    }

    let mut planner = FftPlanner::<f32>::new();
    let fft = planner.plan_fft_forward(win_size);
    let mut fft_buf = vec![Complex::new(0.0f32, 0.0f32); win_size];
    let mut scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
    let mut prev_mag = vec![0.0f32; bins];
    let mut has_prev = false;

    let mut frames_spec: Vec<Vec<f64>> = Vec::with_capacity(n_frames);
    let mut rms_list: Vec<f64> = Vec::with_capacity(n_frames);
    let mut flux_list: Vec<f32> = Vec::with_capacity(n_frames);

    for f in 0..n_frames {
        let center = ((f as f64 + 0.5) * sr / fps_safe).round() as usize;
        let start = center.saturating_sub(win_size / 2);
        let mut sq_sum = 0.0f64;
        for i in 0..win_size {
            let s = mono.get(start + i).copied().unwrap_or(0.0);
            sq_sum += (s as f64) * (s as f64);
            fft_buf[i] = Complex::new(s * hann[i], 0.0);
        }
        fft.process_with_scratch(&mut fft_buf, &mut scratch);

        let scale = 1.0 / (win_size as f32 * 0.25);
        let mut mags = vec![0.0f32; bins];
        let mut flux = 0.0f32;
        for b in 0..bins {
            let m = fft_buf[b].norm() * scale;
            mags[b] = m;
            if has_prev {
                flux += (m - prev_mag[b]).max(0.0);
            }
        }
        prev_mag = mags;
        flux_list.push(if has_prev { flux / bins as f32 } else { 0.0 });
        has_prev = true;

        let mut row = Vec::with_capacity(band_count);
        for &(lo, hi) in &bin_ranges {
            let mut acc = 0.0f32;
            for &m in &prev_mag[lo..hi] {
                acc += m * m;
            }
            let rms_band = (acc / (hi - lo).max(1) as f32).sqrt();
            let norm = (rms_band * 115.0).powf(0.56).clamp(0.08, 1.0);
            row.push((norm as f64 * 1000.0).round() / 1000.0);
        }
        frames_spec.push(row);

        let rms = (sq_sum / win_size as f64).sqrt();
        rms_list.push(((rms * 3.8).min(1.0) * 1000.0).round() / 1000.0);
    }

    let max_flux = flux_list.iter().copied().fold(0.0f32, f32::max).max(1e-6);
    let pulses: Vec<f64> = flux_list
        .into_iter()
        .map(|fl| (((fl / (max_flux * 0.45)).min(1.0)) as f64 * 1000.0).round() / 1000.0)
        .collect();

    json!({
        "ok": true,
        "mode": "fft_bands",
        "fps": fps_safe,
        "bands": band_count,
        "frames": n_frames,
        "sample_rate": buf.sample_rate,
        "duration_s": (buf.duration_s() * 1000.0).round() / 1000.0,
        "spec": frames_spec,
        "rms": rms_list,
        "pulse": pulses,
    })
}
