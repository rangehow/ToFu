//! Deterministic, seeded pure-Rust procedural VFX overlays on top of framed plates.
//!
//! Covers the core non-AI motion vocabulary proven in `zahT3/china` (`v5b.py`,
//! `v7.py`, `qianli_wash2.py`):
//! - `sparks`: multi-wave ballistic sparks with air drag, gravity, cooling color
//!   ramp, sub-frame motion blur, Gaussian bloom and flash (`fx_tiehua`)
//! - `embers`: gently rising flickering embers (`fx_embers`)
//! - `ink_reveal`: directional brush-head reveal with bristle jitter & wet edge
//! - `steam_advect`: upward drifting steam/mist above the anchor line with noise
//! - `color_wash`: organic noise-guided pigment wash spreading from anchor crest
//! - `light_trails`: sub-stepped Gaussian lights gliding along the anchor curve
//! - `orbit_drift`: foreground translation above the anchor over dark backdrop
//! - `ripple`: expanding concentric acoustic/metallic shock ring
//! - `thermal_map`: false-color ironbow thermal luminance transfer
//! - `wireframe_edge`: architectural Sobel edge-sketch reveal from center outward

use serde::{Deserialize, Serialize};

use super::image_ops::{
    gaussian_blur_gray, gaussian_blur_rgb, sample_rgb_reflect, sobel_gradients, RgbF32,
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProceduralVfx {
    Sparks {
        #[serde(default = "default_seed")]
        seed: u64,
        #[serde(default = "default_spark_waves")]
        wave_count: usize,
        #[serde(default = "default_origin_x")]
        origin_x: f32,
        #[serde(default = "default_origin_y")]
        origin_y: f32,
        #[serde(default = "default_intensity")]
        intensity: f32,
    },
    Embers {
        #[serde(default = "default_seed")]
        seed: u64,
        #[serde(default = "default_ember_count")]
        count: usize,
    },
    InkReveal {
        #[serde(default = "default_seed")]
        seed: u64,
        #[serde(default = "default_ink_start")]
        start_x: f32,
        #[serde(default = "default_ink_end")]
        end_x: f32,
    },
    SteamAdvect {
        #[serde(default = "default_seed")]
        seed: u64,
        #[serde(default = "default_rise")]
        rise_px_per_frame: f32,
        #[serde(default = "default_drift")]
        drift_px_per_frame: f32,
    },
    ColorWash {
        #[serde(default = "default_seed")]
        seed: u64,
        #[serde(default = "default_origin_x")]
        origin_x: f32,
        #[serde(default = "default_origin_y")]
        origin_y: f32,
    },
    LightTrails {
        #[serde(default = "default_seed")]
        seed: u64,
        #[serde(default = "default_trail_count")]
        count: usize,
    },
    OrbitDrift {
        #[serde(default = "default_orbit_dx")]
        dx_px_per_frame: f32,
        #[serde(default = "default_orbit_dy")]
        dy_px_per_frame: f32,
    },
    Ripple {
        #[serde(default = "default_origin_x")]
        origin_x: f32,
        #[serde(default = "default_origin_y")]
        origin_y: f32,
        #[serde(default = "default_intensity")]
        intensity: f32,
    },
    ThermalMap {
        #[serde(default = "default_intensity")]
        pulse: f32,
    },
    WireframeEdge {
        #[serde(default)]
        invert: bool,
    },
}

fn default_seed() -> u64 {
    42
}
fn default_spark_waves() -> usize {
    2
}
fn default_origin_x() -> f32 {
    0.5
}
fn default_origin_y() -> f32 {
    0.505
}
fn default_intensity() -> f32 {
    1.0
}
fn default_ember_count() -> usize {
    60
}
fn default_ink_start() -> f32 {
    0.15
}
fn default_ink_end() -> f32 {
    1.14
}
fn default_rise() -> f32 {
    2.6
}
fn default_drift() -> f32 {
    0.8
}
fn default_trail_count() -> usize {
    4
}
fn default_orbit_dx() -> f32 {
    1.7
}
fn default_orbit_dy() -> f32 {
    -0.35
}

/// Deterministic SplitMix64 PRNG so every frame is strictly seekable and reproducible.
struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self {
            state: seed.wrapping_add(0x9E37_79B9_7F4A_7C15),
        }
    }

    fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn f32(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }

    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.f32()
    }

    fn normal(&mut self) -> f32 {
        let u1 = self.f32().max(1e-6);
        let u2 = self.f32();
        (-2.0 * u1.ln()).sqrt() * (std::f32::consts::TAU * u2).cos()
    }
}

fn splat(img: &mut RgbF32, x: f32, y: f32, sigma: f32, color: [f32; 3], amp: f32) {
    let r = (3.0 * sigma).ceil() as i32 + 1;
    let cx = x.round() as i32;
    let cy = y.round() as i32;
    let x0 = (cx - r).max(0);
    let y0 = (cy - r).max(0);
    let x1 = (cx + r).min(img.width as i32 - 1);
    let y1 = (cy + r).min(img.height as i32 - 1);
    if x1 < x0 || y1 < y0 {
        return;
    }
    let inv2s2 = 1.0 / (2.0 * sigma * sigma).max(1e-4);
    for py in y0..=y1 {
        let dy = py as f32 - y;
        let wy = (-dy * dy * inv2s2).exp();
        for px in x0..=x1 {
            let dx = px as f32 - x;
            let w = wy * (-dx * dx * inv2s2).exp() * amp;
            img.add_clamped(
                px as usize,
                py as usize,
                [color[0] * w, color[1] * w, color[2] * w],
            );
        }
    }
}

fn hash2d(x: i32, y: i32, seed: u64) -> f32 {
    let mut v = (x as u64).wrapping_mul(0x517C_C1B7_2722_0A95)
        ^ (y as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ seed;
    v = (v ^ (v >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    v ^= v >> 27;
    ((v >> 40) as f32) / ((1u32 << 24) as f32)
}

fn value_noise_2d(x: f32, y: f32, seed: u64) -> f32 {
    let x0 = x.floor() as i32;
    let y0 = y.floor() as i32;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let sx = fx * fx * (3.0 - 2.0 * fx);
    let sy = fy * fy * (3.0 - 2.0 * fy);
    let n00 = hash2d(x0, y0, seed);
    let n10 = hash2d(x0 + 1, y0, seed);
    let n01 = hash2d(x0, y0 + 1, seed);
    let n11 = hash2d(x0 + 1, y0 + 1, seed);
    let top = n00 + (n10 - n00) * sx;
    let bot = n01 + (n11 - n01) * sx;
    top + (bot - top) * sy
}

/// Apply one deterministic procedural VFX pass at shot-local frame `frame_idx` of `total_frames`.
/// `arc_y` returns the shot's anchor curve height (px) for each screen column `x`.
pub fn apply_vfx(
    base: &RgbF32,
    vfx: &ProceduralVfx,
    frame_idx: usize,
    total_frames: usize,
    arc_y: &dyn Fn(f32) -> f32,
) -> RgbF32 {
    let total = total_frames.max(1) as f32;
    let progress = (frame_idx as f32 / (total - 1.0).max(1.0)).clamp(0.0, 1.0);
    match vfx {
        ProceduralVfx::Sparks {
            seed,
            wave_count,
            origin_x,
            origin_y,
            intensity,
        } => render_sparks(
            base,
            *seed,
            *wave_count,
            *origin_x,
            *origin_y,
            *intensity,
            frame_idx,
        ),
        ProceduralVfx::Embers { seed, count } => render_embers(base, *seed, *count, frame_idx),
        ProceduralVfx::InkReveal {
            seed,
            start_x,
            end_x,
        } => render_ink_reveal(
            base,
            *seed,
            *start_x,
            *end_x,
            frame_idx,
            total_frames,
            arc_y,
        ),
        ProceduralVfx::SteamAdvect {
            seed,
            rise_px_per_frame,
            drift_px_per_frame,
        } => render_steam(
            base,
            *seed,
            *rise_px_per_frame,
            *drift_px_per_frame,
            frame_idx,
            arc_y,
        ),
        ProceduralVfx::ColorWash {
            seed,
            origin_x,
            origin_y,
        } => render_color_wash(base, *seed, *origin_x, *origin_y, progress),
        ProceduralVfx::LightTrails { seed, count } => {
            render_light_trails(base, *seed, *count, frame_idx, arc_y)
        }
        ProceduralVfx::OrbitDrift {
            dx_px_per_frame,
            dy_px_per_frame,
        } => render_orbit_drift(base, *dx_px_per_frame, *dy_px_per_frame, frame_idx, arc_y),
        ProceduralVfx::Ripple {
            origin_x,
            origin_y,
            intensity,
        } => render_ripple(base, *origin_x, *origin_y, *intensity, progress),
        ProceduralVfx::ThermalMap { pulse } => render_thermal(base, *pulse, progress),
        ProceduralVfx::WireframeEdge { invert } => render_wireframe(base, *invert, progress),
    }
}

fn render_sparks(
    base: &RgbF32,
    seed: u64,
    waves: usize,
    ox: f32,
    oy: f32,
    intensity: f32,
    frame_idx: usize,
) -> RgbF32 {
    let mut out = base.clone();
    let w = base.width as f32;
    let h = base.height as f32;
    let scale = w / 1920.0;
    let sx = ox * w;
    let sy = oy * h;
    let mut rng = Rng::new(seed);
    let wave_specs = waves.clamp(1, 3);
    let mut glow = RgbF32::zeros(base.width, base.height);

    for wave in 0..wave_specs {
        let t0 = wave as f32 * 7.6;
        let count = if wave == 0 { 1600 } else { 800 };
        let speed_mul = if wave == 0 { 1.0 } else { 0.8 };
        let dt_flash = frame_idx as f32 - t0;
        if (0.0..=3.0).contains(&dt_flash) {
            let amp = (1.0 - dt_flash / 3.0) * 0.45 * intensity;
            splat(
                &mut out,
                sx,
                sy,
                90.0 * scale.max(0.25),
                [1.0, 0.82, 0.48],
                amp,
            );
        }
        for _ in 0..count {
            let launch = t0 + rng.range(0.0, 1.8);
            let angle = rng.normal() * 0.58;
            let v0 = rng.range(40.0, 175.0) * speed_mul * scale;
            let life = rng.range(7.0, 17.0);
            let bright = rng.range(0.45, 1.0) * intensity;
            for sub in [-0.25f32, 0.0, 0.25] {
                let age = (frame_idx as f32 + sub) - launch;
                if age < 0.0 || age > life {
                    continue;
                }
                let drag = (1.0 - 0.87f32.powf(age)) / (1.0 - 0.87);
                let px = sx + angle.sin() * v0 * drag;
                let py = sy - angle.cos().abs() * v0 * drag + 3.2 * scale * age * age;
                if px < 0.0 || py < 0.0 || px >= w || py >= h {
                    continue;
                }
                let temp = 1.0 - age / life;
                let color = if temp > 0.65 {
                    [1.0, 0.96, 0.82]
                } else if temp > 0.30 {
                    [1.0, 0.64, 0.18]
                } else {
                    [0.92, 0.26, 0.05]
                };
                let amp = bright * temp * 0.55;
                let xi = px as usize;
                let yi = py as usize;
                glow.add_clamped(xi, yi, [color[0] * amp, color[1] * amp, color[2] * amp]);
            }
        }
    }
    let halo = gaussian_blur_rgb(&glow, (3.2 * scale).max(1.0));
    for i in 0..out.data.len() {
        out.data[i] = (out.data[i] + glow.data[i] + 0.55 * halo.data[i]).clamp(0.0, 1.0);
    }
    out
}

fn render_embers(base: &RgbF32, seed: u64, count: usize, frame_idx: usize) -> RgbF32 {
    let mut out = base.clone();
    let w = base.width as f32;
    let h = base.height as f32;
    let scale = (w / 1920.0).max(0.25);
    let mut rng = Rng::new(seed);
    for _ in 0..count.min(400) {
        let x0 = rng.range(0.05, 0.95) * w;
        let y0 = rng.range(0.25, 0.98) * h;
        let vy = rng.range(1.5, 4.5) * scale;
        let vx = rng.range(-0.9, 0.9) * scale;
        let phase = rng.range(0.0, std::f32::consts::TAU);
        let freq = rng.range(0.35, 0.9);
        let t = frame_idx as f32;
        let x = x0 + vx * t + (t * 0.3 + phase).sin() * 4.0 * scale;
        let y = (y0 - vy * t).rem_euclid(h);
        let pulse = 0.45 + 0.55 * (t * freq + phase).sin().abs();
        splat(&mut out, x, y, 2.5 * scale, [1.0, 0.52, 0.14], 0.85 * pulse);
    }
    out
}

fn render_ink_reveal(
    base: &RgbF32,
    seed: u64,
    start_x: f32,
    end_x: f32,
    frame_idx: usize,
    total_frames: usize,
    arc_y: &dyn Fn(f32) -> f32,
) -> RgbF32 {
    let w = base.width;
    let h = base.height;
    // Estimate clean paper background from upper strip median color.
    let top_h = (h / 4).max(1);
    let mut paper = [0.0f32; 3];
    let mut cnt = 0.0f32;
    for y in 0..top_h {
        for x in 0..w {
            let p = base.get(x, y);
            paper[0] += p[0];
            paper[1] += p[1];
            paper[2] += p[2];
            cnt += 1.0;
        }
    }
    for c in &mut paper {
        *c /= cnt.max(1.0);
    }
    let paper_lum = 0.2126 * paper[0] + 0.7152 * paper[1] + 0.0722 * paper[2];

    let mut out = RgbF32::zeros(w, h);
    let n = total_frames.max(1) as f32;
    for sub in [-0.2f32, 0.0, 0.2] {
        let t = ((frame_idx as f32 + 0.5 + sub) / n).clamp(0.0, 1.0);
        let eased = 0.6 * t + 0.4 * t * t * (3.0 - 2.0 * t);
        let head = (start_x + (end_x - start_x) * eased) * w as f32;
        for y in 0..h {
            let bristle = (value_noise_2d(0.0, y as f32 * 0.08, seed) - 0.5) * 32.0;
            for x in 0..w {
                let p = base.get(x, y);
                let lum = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
                let dy = y as f32 - arc_y(x as f32);
                let is_stroke = ((paper_lum - 0.14 - lum) / 0.18).clamp(0.0, 1.0)
                    * if dy > -30.0 && dy < 320.0 { 1.0 } else { 0.0 };
                let xs = x as f32 + 0.16 * dy + bristle;
                let rs = ((head - xs) / 18.0).clamp(0.0, 1.0);
                let rw = ((head - 120.0 - x as f32 - 0.32 * dy.max(0.0)) / 260.0).clamp(0.0, 1.0);
                let alpha = is_stroke * rs + (1.0 - is_stroke) * rw;
                let wet = is_stroke
                    * (1.0 - (head - xs) / 110.0).clamp(0.0, 1.0)
                    * if xs < head { 1.0 } else { 0.0 };
                let dark = 1.0 - 0.18 * wet;
                let idx = (y * w + x) * 3;
                for c in 0..3 {
                    let blended = (paper[c] + (p[c] - paper[c]) * alpha) * dark;
                    out.data[idx + c] += blended / 3.0;
                }
            }
        }
    }
    out
}

fn render_steam(
    base: &RgbF32,
    seed: u64,
    rise: f32,
    drift: f32,
    frame_idx: usize,
    arc_y: &dyn Fn(f32) -> f32,
) -> RgbF32 {
    let w = base.width;
    let h = base.height;
    let bg = gaussian_blur_rgb(base, 14.0);
    let mut out = base.clone();
    let t = frame_idx as f32;
    let scale = (w as f32 / 1920.0).max(0.25);
    for y in 0..h {
        for x in 0..w {
            let yl = arc_y(x as f32);
            if (y as f32) >= yl {
                continue;
            }
            let turb_x = (value_noise_2d(x as f32 * 0.015, y as f32 * 0.015 + t * 0.05, seed)
                - 0.5)
                * 14.0
                * scale;
            let turb_y = (value_noise_2d(x as f32 * 0.02 + 19.0, y as f32 * 0.02 + t * 0.04, seed)
                - 0.5)
                * 10.0
                * scale;
            let sx = x as f32 - drift * scale * t + turb_x;
            let sy = y as f32 + rise * scale * t + turb_y;
            let p_adv = sample_rgb_reflect(base, sx, sy);
            let b_adv = sample_rgb_reflect(&bg, sx, sy);
            let lift = ((p_adv[0] - b_adv[0])
                .max(p_adv[1] - b_adv[1])
                .max(p_adv[2] - b_adv[2]))
            .max(0.0);
            let fade = ((yl - y as f32) / 40.0).clamp(0.0, 1.0);
            let cur = bg.get(x, y);
            out.set(
                x,
                y,
                [
                    (cur[0] + lift * fade * 1.15).clamp(0.0, 1.0),
                    (cur[1] + lift * fade * 1.15).clamp(0.0, 1.0),
                    (cur[2] + lift * fade * 1.15).clamp(0.0, 1.0),
                ],
            );
        }
    }
    out
}

fn render_color_wash(base: &RgbF32, seed: u64, ox: f32, oy: f32, progress: f32) -> RgbF32 {
    let w = base.width;
    let h = base.height;
    let cx = ox * w as f32;
    let cy = oy * h as f32;
    let max_r = (w as f32).hypot(h as f32) * 0.72;
    let front = 0.14 * max_r + 0.86 * max_r * progress.powf(0.85);
    // Warm silk paper ground sampled from bright pixels.
    let paper = [0.76f32, 0.71, 0.60];
    let mut out = RgbF32::zeros(w, h);
    for y in 0..h {
        for x in 0..w {
            let p = base.get(x, y);
            let n = value_noise_2d(x as f32 * 0.014, y as f32 * 0.014, seed) * 0.65
                + value_noise_2d(x as f32 * 0.045, y as f32 * 0.045, seed + 7) * 0.35;
            let dist = (x as f32 - cx).hypot(y as f32 - cy) + (n - 0.5) * max_r * 0.28;
            let spread = ((front - dist) / (max_r * 0.12)).clamp(0.0, 1.0);
            let wet_rim = (1.0 - (front - dist).abs() / (max_r * 0.06)).clamp(0.0, 1.0) * spread;
            let lum = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
            // Dark ink structures lead pigment wash slightly.
            let ink_lead = if lum < 0.32 {
                ((front * 1.12 - dist) / (max_r * 0.10)).clamp(0.0, 1.0)
            } else {
                spread
            };
            let a = spread.max(ink_lead);
            let shade = 1.0 - 0.12 * wet_rim;
            out.set(
                x,
                y,
                [
                    ((paper[0] + (p[0] - paper[0]) * a) * shade).clamp(0.0, 1.0),
                    ((paper[1] + (p[1] - paper[1]) * a) * shade).clamp(0.0, 1.0),
                    ((paper[2] + (p[2] - paper[2]) * a) * shade).clamp(0.0, 1.0),
                ],
            );
        }
    }
    out
}

fn render_light_trails(
    base: &RgbF32,
    seed: u64,
    count: usize,
    frame_idx: usize,
    arc_y: &dyn Fn(f32) -> f32,
) -> RgbF32 {
    let mut out = base.clone();
    let w = base.width as f32;
    let scale = (w / 1920.0).max(0.25);
    let mut rng = Rng::new(seed);
    for i in 0..count.clamp(1, 16) {
        let x0 = rng.range(0.12, 0.88) * w;
        let dir = if i % 2 == 0 { 1.0 } else { -1.0 };
        let speed = dir * rng.range(1.4, 2.4) * scale;
        let col = if dir > 0.0 {
            [1.0, 0.92, 0.76]
        } else {
            [1.0, 0.32, 0.16]
        };
        for sub in [-0.25f32, -0.125, 0.0, 0.125, 0.25] {
            let x = x0 + speed * (frame_idx as f32 + sub);
            let y = arc_y(x) + 6.0 * scale;
            splat(&mut out, x, y, 2.8 * scale, col, 0.22);
            splat(&mut out, x, y, 11.0 * scale, col, 0.04);
        }
    }
    out
}

fn render_orbit_drift(
    base: &RgbF32,
    dx: f32,
    dy: f32,
    frame_idx: usize,
    arc_y: &dyn Fn(f32) -> f32,
) -> RgbF32 {
    let w = base.width;
    let h = base.height;
    let scale = (w as f32 / 1920.0).max(0.25);
    let shift_x = dx * scale * frame_idx as f32;
    let shift_y = dy * scale * frame_idx as f32;
    let mut out = base.clone();
    for y in 0..h {
        for x in 0..w {
            if (y as f32) >= arc_y(x as f32) - 4.0 {
                continue;
            }
            let p = base.get(x, y);
            let lum = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
            if lum > 0.14 {
                out.set(x, y, [0.02, 0.025, 0.035]);
            }
        }
    }
    for y in 0..h {
        for x in 0..w {
            if (y as f32) >= arc_y(x as f32) - 4.0 {
                continue;
            }
            let p = sample_rgb_reflect(base, x as f32 - shift_x, y as f32 - shift_y);
            let lum = 0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2];
            let alpha = ((lum - 0.12) / 0.12).clamp(0.0, 1.0);
            if alpha > 0.01 {
                let bg = out.get(x, y);
                out.set(
                    x,
                    y,
                    [
                        bg[0] + (p[0] - bg[0]) * alpha,
                        bg[1] + (p[1] - bg[1]) * alpha,
                        bg[2] + (p[2] - bg[2]) * alpha,
                    ],
                );
            }
        }
    }
    out
}

fn render_ripple(base: &RgbF32, ox: f32, oy: f32, intensity: f32, progress: f32) -> RgbF32 {
    let w = base.width;
    let h = base.height;
    let cx = ox * w as f32;
    let cy = oy * h as f32;
    let ring_r = progress * (w as f32).min(h as f32) * 0.65;
    let band = (w as f32 * 0.045).max(8.0);
    let mut out = RgbF32::zeros(w, h);
    for y in 0..h {
        for x in 0..w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let r = dx.hypot(dy).max(1e-3);
            let env = (-(r - ring_r).powi(2) / (2.0 * band * band)).exp() * (1.0 - progress);
            let disp = ((r - ring_r) * 0.22).sin() * env * 12.0 * intensity;
            let sx = x as f32 - (dx / r) * disp;
            let sy = y as f32 - (dy / r) * disp;
            let mut p = sample_rgb_reflect(base, sx, sy);
            let sheen = env * 0.16 * intensity;
            p[0] = (p[0] + sheen).clamp(0.0, 1.0);
            p[1] = (p[1] + sheen * 0.9).clamp(0.0, 1.0);
            p[2] = (p[2] + sheen * 0.6).clamp(0.0, 1.0);
            out.set(x, y, p);
        }
    }
    out
}

fn ironbow(v: f32) -> [f32; 3] {
    let t = v.clamp(0.0, 1.0);
    if t < 0.25 {
        let u = t / 0.25;
        [0.05 + 0.30 * u, 0.02 + 0.03 * u, 0.15 + 0.45 * u]
    } else if t < 0.55 {
        let u = (t - 0.25) / 0.30;
        [0.35 + 0.55 * u, 0.05 + 0.22 * u, 0.60 - 0.35 * u]
    } else if t < 0.85 {
        let u = (t - 0.55) / 0.30;
        [0.90 + 0.10 * u, 0.27 + 0.60 * u, 0.25 - 0.20 * u]
    } else {
        let u = (t - 0.85) / 0.15;
        [1.0, 0.87 + 0.13 * u, 0.05 + 0.90 * u]
    }
}

fn render_thermal(base: &RgbF32, pulse: f32, progress: f32) -> RgbF32 {
    let mut out = RgbF32::zeros(base.width, base.height);
    let boost = 1.0 + 0.18 * pulse * (progress * std::f32::consts::PI).sin();
    for y in 0..base.height {
        for x in 0..base.width {
            let p = base.get(x, y);
            let lum = (0.2126 * p[0] + 0.7152 * p[1] + 0.0722 * p[2]) * boost;
            out.set(x, y, ironbow(lum));
        }
    }
    out
}

fn render_wireframe(base: &RgbF32, invert: bool, progress: f32) -> RgbF32 {
    let w = base.width;
    let h = base.height;
    let g = gaussian_blur_gray(&base.to_luma(), 1.0);
    let (gx, gy) = sobel_gradients(&g);
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    let max_r = cx.hypot(cy);
    let reveal_r = max_r * (0.15 + 0.95 * progress);
    let mut out = RgbF32::zeros(w, h);
    for y in 0..h {
        for x in 0..w {
            let dist = (x as f32 - cx).hypot(y as f32 - cy);
            let mask = ((reveal_r - dist) / (max_r * 0.08)).clamp(0.0, 1.0);
            let edge = (gx.get(x, y).hypot(gy.get(x, y)) * 2.4).clamp(0.0, 1.0) * mask;
            let v = if invert { 1.0 - edge } else { edge };
            out.set(x, y, [v, v, v]);
        }
    }
    out
}
