//! Quantitative reference & self-film forensics engine (pure-Rust port of
//! `analysis/{measure.py, motion.py, complexity.py, cuts.py, linecheck.py}`).
//!
//! Turns subjective cinematic aesthetics into measurable numbers and derives
//! `film_rules.json` + annotated cut-boundary comparison sheets (`lines_sheet.jpg`).

use std::io;
use std::path::Path;

use rustfft::{num_complex::Complex, FftPlanner};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::anchor_lock::{detect_anchor, AnchorHint, AnchorMode, DetectedAnchor};
use super::cadence::decode_video_frames;
use super::flow::fit_similarity_motion;
use super::image_ops::{
    compose_grid, draw_label, draw_line, draw_polyline, gaussian_blur_gray, iqr_f64,
    laplacian_variance_255, median_f64, percentile, resize_rgb, rgb_to_lab, save_rgb_f32,
    sobel_gradients, GrayF32, RgbF32,
};

const FORENSICS_W: usize = 480;
const FORENSICS_H: usize = 270;
const CAM_MOTION_THRESHOLD: f64 = 0.35; // % of frame width/s or % zoom/s
const LOCAL_MOTION_THRESHOLD: f64 = 0.03; // share of textured pixels moving on their own

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShotSpan {
    pub start: usize,
    pub end: usize,
    pub label: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShotMetrics {
    pub start: usize,
    pub end: usize,
    pub label: String,
    pub duration_s: f64,
    pub zoom_pct_per_s: f64,
    pub pan_x_pct_per_s: f64,
    pub pan_y_pct_per_s: f64,
    pub rot_deg_per_s: f64,
    pub local_moving_frac: f64,
    pub is_moving: bool,
    pub crest_y: f64,
    pub sag: f64,
    pub upper_edge_density: f64,
    pub lower_edge_density: f64,
    pub upper_has_clutter: bool,
    pub luma_up: f64,
    pub luma_dn: f64,
    pub fg_bg_delta_e: f64,
    pub colorfulness: f64,
    pub laplacian_var: f64,
    pub sobel_std: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CutMetrics {
    pub frame: usize,
    pub time_s: f64,
    pub from_shot: String,
    pub to_shot: String,
    pub crest_a: f64,
    pub crest_b: f64,
    pub crest_jump_pct: f64,
    pub full_width_line_gap_pct: f64,
    pub attention_jump: f64,
    pub edge_match: f64,
    pub luma_up_flip: f64,
    pub luma_dn_flip: f64,
    pub cut_diff: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GlitchFinding {
    pub frame: usize,
    pub shot: String,
    pub kind: String,
    pub diff: f64,
    pub shot_median: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DerivedFilmRules {
    pub target_anchor_y: f64,
    pub target_crest_iqr_pct: f64,
    pub max_upper_clutter_rate: f64,
    pub target_cut_luma_flip: f64,
    pub max_static_shot_s: f64,
    pub target_laplacian_var: f64,
    pub moving_frame_ratio: f64,
    pub all_hard_cuts: bool,
}

/// Detect shot cut boundaries automatically when no explicit shot list is supplied.
pub fn auto_detect_shots(frames: &[RgbF32]) -> Vec<ShotSpan> {
    let n = frames.len();
    if n == 0 {
        return Vec::new();
    }
    let grays: Vec<GrayF32> = frames.iter().map(RgbF32::to_luma).collect();
    let mut diffs = vec![0.0f64; n];
    for k in 1..n {
        let mut sum = 0.0f64;
        for (&a, &b) in grays[k - 1].data.iter().zip(grays[k].data.iter()) {
            sum += (a - b).abs() as f64 * 255.0;
        }
        diffs[k] = sum / grays[k].data.len().max(1) as f64;
    }
    let mut cuts = vec![0usize];
    let med = median_f64(&diffs[1..]).max(1.0);
    let thresh = (med * 4.5).max(16.0);
    for k in 2..n.saturating_sub(1) {
        if diffs[k] > thresh
            && diffs[k] > diffs[k - 1] * 1.8
            && diffs[k] > diffs[k + 1] * 1.8
            && k - *cuts.last().unwrap() >= 3
        {
            cuts.push(k);
        }
    }
    let mut shots = Vec::with_capacity(cuts.len());
    for i in 0..cuts.len() {
        let a = cuts[i];
        let b = if i + 1 < cuts.len() { cuts[i + 1] } else { n };
        shots.push(ShotSpan {
            start: a,
            end: b,
            label: format!("shot-{:02}", i + 1),
        });
    }
    shots
}

/// 2D Spectral-Residual saliency map at `64x36` via `rustfft`, returning peak attention `(ax, ay)`.
fn attention_point(img: &RgbF32, motion: Option<&GrayF32>) -> (f64, f64) {
    let sw = 64usize;
    let sh = 36usize;
    let sm = resize_rgb(img, sw, sh);
    let lab = rgb_to_lab(&sm);
    let mut planner = FftPlanner::<f32>::new();
    let fft_w = planner.plan_fft_forward(sw);
    let ifft_w = planner.plan_fft_inverse(sw);
    let fft_h = planner.plan_fft_forward(sh);
    let ifft_h = planner.plan_fft_inverse(sh);

    let mut sal = vec![0.0f32; sw * sh];
    for c in 0..3 {
        let mut buf: Vec<Complex<f32>> = (0..sw * sh)
            .map(|i| Complex::new(lab.data[i * 3 + c], 0.0))
            .collect();
        // 2D forward FFT (rows then cols).
        for y in 0..sh {
            fft_w.process(&mut buf[y * sw..(y + 1) * sw]);
        }
        let mut col = vec![Complex::new(0.0, 0.0); sh];
        for x in 0..sw {
            for y in 0..sh {
                col[y] = buf[y * sw + x];
            }
            fft_h.process(&mut col);
            for y in 0..sh {
                buf[y * sw + x] = col[y];
            }
        }
        let mut log_amp = GrayF32::zeros(sw, sh);
        let mut phase = vec![0.0f32; sw * sh];
        for i in 0..sw * sh {
            log_amp.data[i] = (buf[i].norm() + 1e-6).ln();
            phase[i] = buf[i].arg();
        }
        let smooth = gaussian_blur_gray(&log_amp, 1.2);
        for i in 0..sw * sh {
            let r = (log_amp.data[i] - smooth.data[i]).exp();
            buf[i] = Complex::new(r * phase[i].cos(), r * phase[i].sin());
        }
        // 2D inverse FFT.
        for y in 0..sh {
            ifft_w.process(&mut buf[y * sw..(y + 1) * sw]);
        }
        for x in 0..sw {
            for y in 0..sh {
                col[y] = buf[y * sw + x];
            }
            ifft_h.process(&mut col);
            for y in 0..sh {
                buf[y * sw + x] = col[y];
            }
        }
        let mut ch_sal = GrayF32::zeros(sw, sh);
        let mut max_v = 1e-12f32;
        for i in 0..sw * sh {
            let v = buf[i].norm_sqr();
            ch_sal.data[i] = v;
            if v > max_v {
                max_v = v;
            }
        }
        let ch_sal = gaussian_blur_gray(&ch_sal, 2.0);
        let weight = if c == 0 { 1.0 } else { 0.7 };
        for i in 0..sw * sh {
            sal[i] += (ch_sal.data[i] / max_v) * weight;
        }
    }

    let max_s = sal.iter().copied().fold(1e-12f32, f32::max);
    for v in &mut sal {
        *v /= max_s;
    }
    if let Some(m) = motion {
        let m_max = m.data.iter().copied().fold(0.0f32, f32::max);
        if m_max > 0.6 {
            let m_sm = super::image_ops::resize_gray(m, sw, sh);
            for i in 0..sw * sh {
                sal[i] = 0.5 * sal[i] + 0.5 * (m_sm.data[i] / m_max);
            }
        }
    }
    let smooth_sal = gaussian_blur_gray(
        &GrayF32 {
            width: sw,
            height: sh,
            data: sal,
        },
        3.0,
    );
    let mut best_idx = 0usize;
    let mut best_v = f32::NEG_INFINITY;
    for (i, &v) in smooth_sal.data.iter().enumerate() {
        if v > best_v {
            best_v = v;
            best_idx = i;
        }
    }
    let bx = best_idx % sw;
    let by = best_idx / sw;
    (bx as f64 / (sw - 1) as f64, by as f64 / (sh - 1) as f64)
}

fn colorfulness(img: &RgbF32) -> f64 {
    let n = (img.width * img.height).max(1) as f64;
    let mut rg_sum = 0.0f64;
    let mut yb_sum = 0.0f64;
    for px in img.data.chunks_exact(3) {
        let r = px[0] as f64 * 255.0;
        let g = px[1] as f64 * 255.0;
        let b = px[2] as f64 * 255.0;
        rg_sum += r - g;
        yb_sum += 0.5 * (r + g) - b;
    }
    let rg_m = rg_sum / n;
    let yb_m = yb_sum / n;
    let mut rg_v = 0.0f64;
    let mut yb_v = 0.0f64;
    for px in img.data.chunks_exact(3) {
        let r = px[0] as f64 * 255.0;
        let g = px[1] as f64 * 255.0;
        let b = px[2] as f64 * 255.0;
        rg_v += ((r - g) - rg_m).powi(2);
        yb_v += (0.5 * (r + g) - b - yb_m).powi(2);
    }
    (rg_v / n).sqrt().hypot((yb_v / n).sqrt()) + 0.3 * rg_m.hypot(yb_m)
}

/// Share of A's strong edges that have a similarly-oriented B edge within `r_px` pixels.
fn oriented_edge_match(a: &RgbF32, b: &RgbF32) -> f64 {
    let extract = |img: &RgbF32| -> (Vec<bool>, Vec<f32>) {
        let g = gaussian_blur_gray(&img.to_luma(), 1.5);
        let (gx, gy) = sobel_gradients(&g);
        let mut mag = vec![0.0f32; g.data.len()];
        let mut th = vec![0.0f32; g.data.len()];
        for i in 0..mag.len() {
            mag[i] = gx.data[i].hypot(gy.data[i]) * 255.0;
            th[i] = gy.data[i].atan2(gx.data[i]);
        }
        let thr = percentile(&mag, 96.0).max(4.0);
        let mask: Vec<bool> = mag.iter().map(|&m| m > thr).collect();
        (mask, th)
    };
    let (ea, ta) = extract(a);
    let (eb, tb) = extract(b);
    let w = a.width;
    let h = a.height;
    let r = 4isize;
    let one_way = |e1: &[bool], t1: &[f32], e2: &[bool], t2: &[f32]| -> f64 {
        let mut total = 0usize;
        let mut matched = 0usize;
        for y in 0..h {
            for x in 0..w {
                let idx = y * w + x;
                if !e1[idx] {
                    continue;
                }
                total += 1;
                let mut ok = false;
                let y0 = (y as isize - r).max(0) as usize;
                let y1 = (y as isize + r).min(h as isize - 1) as usize;
                let x0 = (x as isize - r).max(0) as usize;
                let x1 = (x as isize + r).min(w as isize - 1) as usize;
                'search: for ny in y0..=y1 {
                    for nx in x0..=x1 {
                        let nidx = ny * w + nx;
                        if e2[nidx] && (t1[idx] - t2[nidx]).cos().abs() > 0.85 {
                            ok = true;
                            break 'search;
                        }
                    }
                }
                if ok {
                    matched += 1;
                }
            }
        }
        if total < 20 {
            0.0
        } else {
            matched as f64 / total as f64
        }
    };
    0.5 * (one_way(&ea, &ta, &eb, &tb) + one_way(&eb, &tb, &ea, &ta))
}

fn above_below_lab(img: &RgbF32, anchor: &DetectedAnchor) -> ([f64; 3], [f64; 3], f64, f64) {
    let lab = rgb_to_lab(img);
    let (gx, gy) = sobel_gradients(&img.to_luma());
    let mut mag = vec![0.0f32; img.width * img.height];
    for i in 0..mag.len() {
        mag[i] = gx.data[i].hypot(gy.data[i]) * 255.0;
    }
    let edge_thr = percentile(&mag, 90.0).max(20.0);

    let mut up = [0.0f64; 3];
    let mut dn = [0.0f64; 3];
    let mut up_n = 0usize;
    let mut dn_n = 0usize;
    let mut up_e = 0usize;
    let mut dn_e = 0usize;

    for x in 0..img.width {
        let u = (x as f64 / (img.width - 1).max(1) as f64) * 2.0 - 1.0;
        let boundary = (anchor.c + anchor.t * u + anchor.s * u * u) * img.height as f64;
        for y in 0..img.height {
            let p = lab.get(x, y);
            let is_edge = mag[y * img.width + x] > edge_thr;
            if (y as f64) < boundary {
                up[0] += p[0] as f64;
                up[1] += p[1] as f64;
                up[2] += p[2] as f64;
                up_n += 1;
                if is_edge {
                    up_e += 1;
                }
            } else {
                dn[0] += p[0] as f64;
                dn[1] += p[1] as f64;
                dn[2] += p[2] as f64;
                dn_n += 1;
                if is_edge {
                    dn_e += 1;
                }
            }
        }
    }
    let up_m = if up_n > 0 {
        [
            up[0] / up_n as f64,
            up[1] / up_n as f64,
            up[2] / up_n as f64,
        ]
    } else {
        [0.0; 3]
    };
    let dn_m = if dn_n > 0 {
        [
            dn[0] / dn_n as f64,
            dn[1] / dn_n as f64,
            dn[2] / dn_n as f64,
        ]
    } else {
        [0.0; 3]
    };
    (
        up_m,
        dn_m,
        if up_n > 0 {
            up_e as f64 / up_n as f64
        } else {
            0.0
        },
        if dn_n > 0 {
            dn_e as f64 / dn_n as f64
        } else {
            0.0
        },
    )
}

fn mean_full_width_line_gap_pct(a: &DetectedAnchor, b: &DetectedAnchor) -> f64 {
    let samples = 37usize;
    let mut sum = 0.0f64;
    for i in 0..samples {
        let u = -0.9 + 1.8 * (i as f64 / (samples - 1) as f64);
        let ya = a.c + a.t * u + a.s * u * u;
        let yb = b.c + b.t * u + b.s * u * u;
        sum += (ya - yb).abs() * 100.0;
    }
    sum / samples as f64
}

/// Run full quantitative film forensics on an in-memory frame sequence.
#[allow(clippy::too_many_arguments)]
pub fn analyze_frames_forensics(
    frames: &[RgbF32],
    fps: f64,
    explicit_shots: Option<&[ShotSpan]>,
    anchor_mode: AnchorMode,
    target_y: Option<f64>,
    lines_sheet_out: Option<&Path>,
) -> io::Result<Value> {
    if frames.len() < 2 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "film forensics requires at least 2 frames",
        ));
    }
    let small: Vec<RgbF32> = frames
        .iter()
        .map(|f| {
            if f.width != FORENSICS_W || f.height != FORENSICS_H {
                resize_rgb(f, FORENSICS_W, FORENSICS_H)
            } else {
                f.clone()
            }
        })
        .collect();
    let grays: Vec<GrayF32> = small.iter().map(RgbF32::to_luma).collect();
    let shots: Vec<ShotSpan> = match explicit_shots {
        Some(list) if !list.is_empty() => list
            .iter()
            .filter(|s| s.end > s.start && s.end <= small.len())
            .cloned()
            .collect(),
        _ => auto_detect_shots(&small),
    };
    let hint = AnchorHint {
        crest_range: [0.15, 0.85],
        sag_range: [-0.05, 0.60],
    };

    // Frame-by-frame mean abs diff for cut & glitch detection.
    let mut diffs = vec![0.0f64; small.len()];
    for k in 1..small.len() {
        let mut s = 0.0f64;
        for (&a, &b) in grays[k - 1].data.iter().zip(grays[k].data.iter()) {
            s += (a - b).abs() as f64 * 255.0;
        }
        diffs[k] = s / grays[k].data.len().max(1) as f64;
    }

    let mut shot_metrics = Vec::with_capacity(shots.len());
    let mut glitches = Vec::new();
    let mut moving_frames = 0usize;
    let mut total_in_shot_frames = 0usize;

    for sh in &shots {
        let mid = (sh.start + sh.end) / 2;
        let anchor_mid = detect_anchor(&small[mid], anchor_mode.clone(), Some(&hint));
        let (up_lab, dn_lab, edges_up, edges_dn) = above_below_lab(&small[mid], &anchor_mid);
        let fg_bg_de = ((up_lab[0] - dn_lab[0]).powi(2)
            + (up_lab[1] - dn_lab[1]).powi(2)
            + (up_lab[2] - dn_lab[2]).powi(2))
        .sqrt();
        let (gx, gy) = sobel_gradients(&grays[mid]);
        let sob_mags: Vec<f64> = gx
            .data
            .iter()
            .zip(gy.data.iter())
            .map(|(&x, &y)| x.hypot(y) as f64 * 255.0)
            .collect();
        let sob_mean = sob_mags.iter().sum::<f64>() / sob_mags.len().max(1) as f64;
        let sob_std = (sob_mags
            .iter()
            .map(|&v| (v - sob_mean).powi(2))
            .sum::<f64>()
            / sob_mags.len().max(1) as f64)
            .sqrt();

        // Sample up to 6 pairs inside shot to measure camera vs local motion fast.
        let pair_count = sh.end.saturating_sub(sh.start + 1);
        let stride = (pair_count / 6).max(1);
        let mut zooms = Vec::new();
        let mut txs = Vec::new();
        let mut tys = Vec::new();
        let mut rots = Vec::new();
        let mut locals = Vec::new();
        let mut k = sh.start + 1;
        while k < sh.end {
            let fit = fit_similarity_motion(&grays[k - 1], &grays[k]);
            let z = fit.scale.max(1e-6).ln() * fps * 100.0;
            let px = fit.tx * fps / FORENSICS_W as f64 * 100.0;
            let py = fit.ty * fps / FORENSICS_W as f64 * 100.0;
            let rd = fit.rot_rad.to_degrees() * fps;
            let cam_mag = z.abs().max(px.hypot(py)).max(rd.abs());
            if cam_mag > CAM_MOTION_THRESHOLD || fit.local_moving_frac > LOCAL_MOTION_THRESHOLD {
                moving_frames += stride.min(sh.end - k);
            }
            total_in_shot_frames += stride.min(sh.end - k);
            zooms.push(z);
            txs.push(px);
            tys.push(py);
            rots.push(rd);
            locals.push(fit.local_moving_frac);
            k += stride;
        }
        let mean_or_0 = |v: &[f64]| {
            if v.is_empty() {
                0.0
            } else {
                v.iter().sum::<f64>() / v.len() as f64
            }
        };
        let zoom_rate = mean_or_0(&zooms);
        let pan_x = mean_or_0(&txs);
        let pan_y = mean_or_0(&tys);
        let rot_rate = mean_or_0(&rots);
        let local_med = median_f64(&locals);
        let is_moving = zoom_rate.abs().max(pan_x.hypot(pan_y)).max(rot_rate.abs())
            > CAM_MOTION_THRESHOLD
            || local_med > LOCAL_MOTION_THRESHOLD;

        // Scan in-shot repeat/jump glitches.
        if sh.end > sh.start + 3 {
            let dd = &diffs[(sh.start + 1)..sh.end];
            let med = median_f64(dd);
            for (j, &v) in dd.iter().enumerate() {
                let frame_idx = sh.start + 1 + j;
                if med > 1.0 && v < 0.12 * med {
                    glitches.push(GlitchFinding {
                        frame: frame_idx,
                        shot: sh.label.clone(),
                        kind: "repeat".to_owned(),
                        diff: (v * 100.0).round() / 100.0,
                        shot_median: (med * 100.0).round() / 100.0,
                    });
                }
                if v > 2.2 * med && v > 2.5 {
                    glitches.push(GlitchFinding {
                        frame: frame_idx,
                        shot: sh.label.clone(),
                        kind: "jump".to_owned(),
                        diff: (v * 100.0).round() / 100.0,
                        shot_median: (med * 100.0).round() / 100.0,
                    });
                }
            }
        }

        shot_metrics.push(ShotMetrics {
            start: sh.start,
            end: sh.end,
            label: sh.label.clone(),
            duration_s: ((sh.end - sh.start) as f64 / fps * 1000.0).round() / 1000.0,
            zoom_pct_per_s: (zoom_rate * 100.0).round() / 100.0,
            pan_x_pct_per_s: (pan_x * 100.0).round() / 100.0,
            pan_y_pct_per_s: (pan_y * 100.0).round() / 100.0,
            rot_deg_per_s: (rot_rate * 100.0).round() / 100.0,
            local_moving_frac: (local_med * 10000.0).round() / 10000.0,
            is_moving,
            crest_y: (anchor_mid.vertex_y * 10000.0).round() / 10000.0,
            sag: (anchor_mid.s * 10000.0).round() / 10000.0,
            upper_edge_density: (edges_up * 10000.0).round() / 10000.0,
            lower_edge_density: (edges_dn * 10000.0).round() / 10000.0,
            upper_has_clutter: edges_up > 0.08,
            luma_up: (up_lab[0] * 100.0).round() / 100.0,
            luma_dn: (dn_lab[0] * 100.0).round() / 100.0,
            fg_bg_delta_e: (fg_bg_de * 100.0).round() / 100.0,
            colorfulness: (colorfulness(&small[mid]) * 100.0).round() / 100.0,
            laplacian_var: (laplacian_variance_255(&grays[mid]) * 10.0).round() / 10.0,
            sobel_std: (sob_std * 100.0).round() / 100.0,
        });
    }

    // Per-cut boundary forensics + optional cut-line comparison sheet.
    let mut cuts = Vec::new();
    let mut cut_tiles = Vec::new();
    let ref_y = target_y.unwrap_or_else(|| {
        let cs: Vec<f64> = shot_metrics.iter().map(|s| s.crest_y).collect();
        median_f64(&cs)
    });

    for i in 1..shots.len() {
        let k = shots[i].start;
        if k == 0 || k >= small.len() {
            continue;
        }
        let a_img = &small[k - 1];
        let b_img = &small[k];
        let ar_a = detect_anchor(a_img, anchor_mode.clone(), Some(&hint));
        let ar_b = detect_anchor(b_img, anchor_mode.clone(), Some(&hint));
        let (up_a, dn_a, _, _) = above_below_lab(a_img, &ar_a);
        let (up_b, dn_b, _, _) = above_below_lab(b_img, &ar_b);
        let (ax_a, ay_a) = attention_point(a_img, None);
        let (ax_b, ay_b) = attention_point(b_img, None);
        let aspect = 16.0 / 9.0;
        let att_jump = ((ax_a - ax_b) * aspect).hypot(ay_a - ay_b) / aspect.hypot(1.0);
        let edge_m = oriented_edge_match(a_img, b_img);
        let line_gap = mean_full_width_line_gap_pct(&ar_a, &ar_b);
        let crest_jump = (ar_a.vertex_y - ar_b.vertex_y).abs() * 100.0;

        cuts.push(CutMetrics {
            frame: k,
            time_s: (k as f64 / fps * 1000.0).round() / 1000.0,
            from_shot: shots[i - 1].label.clone(),
            to_shot: shots[i].label.clone(),
            crest_a: (ar_a.vertex_y * 10000.0).round() / 10000.0,
            crest_b: (ar_b.vertex_y * 10000.0).round() / 10000.0,
            crest_jump_pct: (crest_jump * 100.0).round() / 100.0,
            full_width_line_gap_pct: (line_gap * 100.0).round() / 100.0,
            attention_jump: (att_jump * 1000.0).round() / 1000.0,
            edge_match: (edge_m * 1000.0).round() / 1000.0,
            luma_up_flip: ((up_b[0] - up_a[0]).abs() * 100.0).round() / 100.0,
            luma_dn_flip: ((dn_b[0] - dn_a[0]).abs() * 100.0).round() / 100.0,
            cut_diff: (diffs[k] * 100.0).round() / 100.0,
        });

        if lines_sheet_out.is_some() {
            let mut tile = RgbF32::zeros(640, 200);
            let mut ta = resize_rgb(a_img, 320, 180);
            let mut tb = resize_rgb(b_img, 320, 180);
            let ty = (ref_y * 180.0).round() as i32;
            draw_line(&mut ta, 0, ty, 12, ty, [0.0, 1.0, 1.0], 2);
            draw_line(&mut tb, 0, ty, 12, ty, [0.0, 1.0, 1.0], 2);
            let curve_pts = |a: &DetectedAnchor| -> Vec<(i32, i32)> {
                (0..37)
                    .map(|j| {
                        let u = -0.9 + 1.8 * (j as f64 / 36.0);
                        let x = ((u + 1.0) * 0.5 * 319.0).round() as i32;
                        let y = ((a.c + a.t * u + a.s * u * u) * 180.0).round() as i32;
                        (x, y)
                    })
                    .collect()
            };
            let pa = curve_pts(&ar_a);
            let pb = curve_pts(&ar_b);
            draw_polyline(&mut ta, &pa, [1.0, 0.9, 0.0], 1);
            draw_polyline(&mut ta, &pb, [0.9, 0.2, 1.0], 1);
            draw_polyline(&mut tb, &pa, [1.0, 0.9, 0.0], 1);
            draw_polyline(&mut tb, &pb, [0.9, 0.2, 1.0], 1);
            for y in 0..180 {
                for x in 0..320 {
                    tile.set(x, y + 20, ta.get(x, y));
                    tile.set(x + 320, y + 20, tb.get(x, y));
                }
            }
            draw_label(
                &mut tile,
                4,
                4,
                &format!(
                    "F{} {} > {} GAP {:.1}%H DL {:.0}",
                    k,
                    shots[i - 1].label,
                    shots[i].label,
                    line_gap,
                    (up_b[0] - up_a[0]).abs()
                ),
                1,
                [0.95, 0.95, 0.95],
            );
            cut_tiles.push(tile);
        }
    }

    let mut sheet_str = String::new();
    if let Some(out) = lines_sheet_out {
        if !cut_tiles.is_empty() {
            let cols = cut_tiles.len().min(3);
            let grid = compose_grid(&cut_tiles, cols);
            save_rgb_f32(&grid, out, 82)?;
            sheet_str = out.to_string_lossy().into_owned();
        }
    }

    // Aggregate headline summary + derived rules.
    let crests: Vec<f64> = shot_metrics.iter().map(|s| s.crest_y).collect();
    let crest_iqr_pct = iqr_f64(&crests) * 100.0;
    let cut_crest_jumps: Vec<f64> = cuts.iter().map(|c| c.crest_jump_pct).collect();
    let cut_line_gaps: Vec<f64> = cuts.iter().map(|c| c.full_width_line_gap_pct).collect();
    let cut_luma_flips: Vec<f64> = cuts.iter().map(|c| c.luma_up_flip).collect();
    let laps: Vec<f64> = shot_metrics.iter().map(|s| s.laplacian_var).collect();
    let upper_clutter_rate = if shot_metrics.is_empty() {
        0.0
    } else {
        shot_metrics.iter().filter(|s| s.upper_has_clutter).count() as f64
            / shot_metrics.len() as f64
    };
    let max_static_s = shot_metrics
        .iter()
        .filter(|s| !s.is_moving)
        .map(|s| s.duration_s)
        .fold(0.0f64, f64::max);
    let moving_ratio = if total_in_shot_frames > 0 {
        moving_frames as f64 / total_in_shot_frames as f64
    } else {
        0.0
    };

    let rules = DerivedFilmRules {
        target_anchor_y: (ref_y * 1000.0).round() / 1000.0,
        target_crest_iqr_pct: (crest_iqr_pct * 100.0).round() / 100.0,
        max_upper_clutter_rate: (upper_clutter_rate * 1000.0).round() / 1000.0,
        target_cut_luma_flip: (median_f64(&cut_luma_flips) * 10.0).round() / 10.0,
        max_static_shot_s: (max_static_s * 1000.0).round() / 1000.0,
        target_laplacian_var: (median_f64(&laps) * 10.0).round() / 10.0,
        moving_frame_ratio: (moving_ratio * 1000.0).round() / 1000.0,
        all_hard_cuts: true,
    };

    Ok(json!({
        "ok": true,
        "fps": fps,
        "frame_count": small.len(),
        "shot_count": shot_metrics.len(),
        "cut_count": cuts.len(),
        "summary": {
            "median_crest_y": (median_f64(&crests) * 10000.0).round() / 10000.0,
            "crest_iqr_pct": (crest_iqr_pct * 100.0).round() / 100.0,
            "median_cut_crest_jump_pct": (median_f64(&cut_crest_jumps) * 100.0).round() / 100.0,
            "median_cut_line_gap_pct": (median_f64(&cut_line_gaps) * 100.0).round() / 100.0,
            "median_cut_luma_up_flip": (median_f64(&cut_luma_flips) * 10.0).round() / 10.0,
            "upper_clutter_rate": (upper_clutter_rate * 1000.0).round() / 1000.0,
            "median_laplacian_var": (median_f64(&laps) * 10.0).round() / 10.0,
            "max_static_shot_s": (max_static_s * 1000.0).round() / 1000.0,
            "moving_frame_ratio": (moving_ratio * 1000.0).round() / 1000.0,
            "glitch_count": glitches.len(),
        },
        "derived_rules": rules,
        "shots": shot_metrics,
        "cuts": cuts,
        "glitches": glitches,
        "lines_sheet": sheet_str,
    }))
}

/// Analyze a video file from disk via FFmpeg.
#[allow(clippy::too_many_arguments)]
pub fn analyze_video_forensics(
    ffmpeg: &Path,
    video_path: &Path,
    fps: f64,
    explicit_shots: Option<&[ShotSpan]>,
    anchor_mode: AnchorMode,
    target_y: Option<f64>,
    rules_out: Option<&Path>,
    lines_sheet_out: Option<&Path>,
) -> io::Result<Value> {
    let frames = decode_video_frames(ffmpeg, video_path, Some((FORENSICS_W, FORENSICS_H)))?;
    let report = analyze_frames_forensics(
        &frames,
        fps,
        explicit_shots,
        anchor_mode,
        target_y,
        lines_sheet_out,
    )?;
    if let Some(out) = rules_out {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out, serde_json::to_vec_pretty(&report["derived_rules"])?)?;
    }
    Ok(report)
}
