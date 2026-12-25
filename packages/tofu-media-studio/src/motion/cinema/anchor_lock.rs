//! General geometric anchor detection & framing lock solver (generalized pure-Rust
//! port of `zahT3/china/lock`).
//!
//! Supports three visual anchor constraints:
//! - `convex_arc` (parabola `y = c + t*u + s*u^2` with `u in [-1, 1]`, crest locked to `target_y`)
//! - `horizon_line` (straight line `y = c + t*u`, center locked to `target_y`)
//! - `focal_point` (highest-contrast focal centroid locked to `(target_x, target_y)`)

use std::collections::BTreeMap;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::image_ops::{
    compose_grid, draw_circle, draw_label, draw_line, draw_polyline, gaussian_blur_rgb,
    load_rgb_f32, percentile, resize_rgb, rgb_to_lab, save_rgb_f32, RgbF32,
};

const ANALYSIS_W: usize = 960;
const ANALYSIS_H: usize = 540;
const SAMPLE_COLS: usize = 97;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AnchorMode {
    #[default]
    ConvexArc,
    HorizonLine,
    FocalPoint,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnchorHint {
    /// Allowed crest/anchor vertical range as fraction of plate height, e.g. `[0.36, 0.66]`.
    pub crest_range: [f64; 2],
    /// Allowed parabolic sag range as fraction of plate height, e.g. `[-0.02, 0.50]`.
    pub sag_range: [f64; 2],
}

impl Default for AnchorHint {
    fn default() -> Self {
        Self {
            crest_range: [0.15, 0.85],
            sag_range: [-0.05, 0.60],
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DetectedAnchor {
    pub mode: AnchorMode,
    /// Center height `c` (fraction of plate height) at `u = 0`.
    pub c: f64,
    /// Linear tilt `t` (fraction of plate height per unit `u in [-1, 1]`).
    pub t: f64,
    /// Quadratic sag `s` (fraction of plate height per `u^2`; 0 for `horizon_line`/`focal_point`).
    pub s: f64,
    /// Normalized vertex / anchor coordinates `(vx, vy)` in `[0, 1]`.
    pub vertex_x: f64,
    pub vertex_y: f64,
    /// Mean normalized edge support score along the fitted curve.
    pub score: f64,
    /// Number of surviving inlier sample columns after robust refinement.
    pub inliers: usize,
    /// True when fit support or inlier count is weak and a narrower hint is advised.
    pub low_confidence: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FramingSolution {
    pub scale: f64,
    pub offset_x: f64,
    pub offset_y: f64,
    pub sag_screen: f64,
    pub cover_scale: f64,
    pub vertex_x: f64,
    pub vertex_y: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PlateLockRecord {
    pub name: String,
    pub width: usize,
    pub height: usize,
    /// Target canvas dimensions for which `framing` was solved (optional for
    /// backward compatibility with legacy `lock.json` files).
    #[serde(default)]
    pub canvas_width: Option<usize>,
    #[serde(default)]
    pub canvas_height: Option<usize>,
    pub anchor: DetectedAnchor,
    pub framing: FramingSolution,
}

/// Evaluate parabola `y(u) = c + t*u + s*u^2` and return `(vertex_x, vertex_y)` in `[0, 1]`.
pub fn anchor_vertex(c: f64, t: f64, s: f64) -> (f64, f64) {
    let u = if s.abs() > 1e-4 && s > 0.0 {
        (-t / (2.0 * s)).clamp(-1.0, 1.0)
    } else {
        0.0
    };
    let vx = (u + 1.0) * 0.5;
    let vy = c + t * u + s * u * u;
    (vx, vy)
}

/// Solve 3x3 linear system `A x = b` via partial-pivoting Gaussian elimination.
pub(crate) fn solve_3x3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    for col in 0..3 {
        let mut pivot = col;
        let mut best = a[col][col].abs();
        for (row, rvals) in a.iter().enumerate().skip(col + 1) {
            if rvals[col].abs() > best {
                best = rvals[col].abs();
                pivot = row;
            }
        }
        if best < 1e-12 {
            return None;
        }
        a.swap(col, pivot);
        b.swap(col, pivot);
        let div = a[col][col];
        for row in (col + 1)..3 {
            let factor = a[row][col] / div;
            for k in col..3 {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }
    let mut x = [0.0f64; 3];
    for row in (0..3).rev() {
        let mut sum = b[row];
        for k in (row + 1)..3 {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
    }
    Some(x)
}

fn weighted_parabola_fit(pts: &[(f64, f64, f64)], quadratic: bool) -> Option<[f64; 3]> {
    if pts.len() < 3 {
        return None;
    }
    let mut ata = [[0.0f64; 3]; 3];
    let mut atb = [0.0f64; 3];
    for &(u, y, w) in pts {
        let w2 = w * w;
        let row = [1.0, u, if quadratic { u * u } else { 0.0 }];
        for i in 0..3 {
            atb[i] += w2 * row[i] * y;
            for j in 0..3 {
                ata[i][j] += w2 * row[i] * row[j];
            }
        }
    }
    if !quadratic {
        // Solve 2x2 for (c, t), setting s = 0.
        let det = ata[0][0] * ata[1][1] - ata[0][1] * ata[1][0];
        if det.abs() < 1e-12 {
            return None;
        }
        let c = (atb[0] * ata[1][1] - ata[0][1] * atb[1]) / det;
        let t = (ata[0][0] * atb[1] - atb[0] * ata[1][0]) / det;
        return Some([c, t, 0.0]);
    }
    solve_3x3(ata, atb)
}

/// Detect the dominant geometric anchor in `img` using Lab vertical color gradients.
pub fn detect_anchor(img: &RgbF32, mode: AnchorMode, hint: Option<&AnchorHint>) -> DetectedAnchor {
    let hint = hint.cloned().unwrap_or_default();
    let aw = ANALYSIS_W.min(img.width.max(64));
    let ah = ANALYSIS_H.min(img.height.max(36));
    let small = resize_rgb(img, aw, ah);
    let blurred = gaussian_blur_rgb(&small, 2.2);
    let lab = rgb_to_lab(&blurred);

    if mode == AnchorMode::FocalPoint {
        return detect_focal_point(&lab, &hint);
    }

    // 97 evenly spaced sampling columns across u in [-0.97, 0.97].
    let mut u_vals = Vec::with_capacity(SAMPLE_COLS);
    let mut cols = Vec::with_capacity(SAMPLE_COLS);
    for j in 0..SAMPLE_COLS {
        let u = -0.97 + 1.94 * (j as f64 / (SAMPLE_COLS - 1) as f64);
        let col = (((u + 1.0) * 0.5) * (aw - 1) as f64)
            .round()
            .clamp(0.0, (aw - 1) as f64) as usize;
        u_vals.push(u);
        cols.push(col);
    }

    // Lab vertical color difference over a 4-pixel span, normalized per column by p99.5.
    let mut g = vec![0.0f32; ah * SAMPLE_COLS];
    let mut col_buf = vec![0.0f32; ah];
    for (j, &x) in cols.iter().enumerate() {
        col_buf.fill(0.0);
        for (y, slot) in col_buf
            .iter_mut()
            .enumerate()
            .take(ah.saturating_sub(2))
            .skip(2)
        {
            let a = lab.get(x, y - 2);
            let b = lab.get(x, y + 2);
            let dl = b[0] - a[0];
            let da = b[1] - a[1];
            let db = b[2] - a[2];
            *slot = (dl * dl + da * da + db * db).sqrt();
        }
        let norm = percentile(&col_buf, 99.5).max(3.0);
        for y in 0..ah {
            g[y * SAMPLE_COLS + j] = (col_buf[y] / norm).min(1.2);
        }
    }

    let c_lo = ((hint.crest_range[0].clamp(0.02, 0.95)) * ah as f64) as i32;
    let c_hi = ((hint.crest_range[1].clamp(0.05, 0.98)) * ah as f64) as i32;
    let s_lo = if mode == AnchorMode::HorizonLine {
        0
    } else {
        (hint.sag_range[0] * ah as f64) as i32
    };
    let s_hi = if mode == AnchorMode::HorizonLine {
        0
    } else {
        (hint.sag_range[1] * ah as f64) as i32
    };
    let s_step = if mode == AnchorMode::HorizonLine {
        1
    } else {
        2
    };
    let t_max = (ah as f64 * (50.0 / 540.0)).round().max(10.0) as i32;
    let t_step = (t_max / 10).max(2);

    let mut best_score = f64::NEG_INFINITY;
    let mut best_c = (c_lo + c_hi) as f64 * 0.5;
    let mut best_s = 0.0f64;
    let mut best_t = 0.0f64;

    let mut s_val = s_lo;
    while s_val <= s_hi {
        let sf = s_val as f64;
        let mut t_val = -t_max;
        while t_val <= t_max {
            let tf = t_val as f64;
            let tilt_pen = 0.0004 * tf.abs();
            // Precompute `t*u + s*u^2` per column.
            let mut offset = [0.0f64; SAMPLE_COLS];
            for j in 0..SAMPLE_COLS {
                let u = u_vals[j];
                offset[j] = tf * u + sf * u * u;
            }
            for c_val in c_lo..=c_hi {
                let cf = c_val as f64;
                let mut sum = 0.0f64;
                for j in 0..SAMPLE_COLS {
                    let y = (cf + offset[j]).round() as isize;
                    if y >= 0 && (y as usize) < ah {
                        sum += g[(y as usize) * SAMPLE_COLS + j] as f64;
                    }
                }
                let score = sum / SAMPLE_COLS as f64 - tilt_pen;
                if score > best_score {
                    best_score = score;
                    best_c = cf;
                    best_s = sf;
                    best_t = tf;
                }
            }
            t_val += t_step;
        }
        s_val += s_step;
    }

    // Refine: per-column subpixel peak within +-6 px, 3 rounds of robust WLS.
    let mut pts: Vec<(f64, f64, f64)> = Vec::with_capacity(SAMPLE_COLS);
    for (j, &u) in u_vals.iter().enumerate() {
        let y0 = best_c + best_t * u + best_s * u * u;
        let lo = ((y0 - 6.0).floor() as isize).max(0) as usize;
        let hi = ((y0 + 6.0).ceil() as isize).min((ah - 1) as isize) as usize;
        if hi < lo + 2 {
            continue;
        }
        let mut pk_idx = lo;
        let mut pk_val = -1.0f32;
        for y in lo..=hi {
            let v = g[y * SAMPLE_COLS + j];
            if v > pk_val {
                pk_val = v;
                pk_idx = y;
            }
        }
        if pk_val < 0.35 {
            continue;
        }
        // Parabolic subpixel peak refinement when interior.
        let y_sub = if pk_idx > lo && pk_idx < hi {
            let ym = g[(pk_idx - 1) * SAMPLE_COLS + j] as f64;
            let yc = pk_val as f64;
            let yp = g[(pk_idx + 1) * SAMPLE_COLS + j] as f64;
            let denom = ym - 2.0 * yc + yp;
            if denom.abs() > 1e-6 {
                pk_idx as f64 + (0.5 * (ym - yp) / denom).clamp(-0.5, 0.5)
            } else {
                pk_idx as f64
            }
        } else {
            pk_idx as f64
        };
        pts.push((u, y_sub, pk_val as f64));
    }

    let quadratic = mode == AnchorMode::ConvexArc;
    let mut coef = [best_c, best_t, best_s];
    for _ in 0..3 {
        let Some(next) = weighted_parabola_fit(&pts, quadratic) else {
            break;
        };
        coef = next;
        let residuals: Vec<f32> = pts
            .iter()
            .map(|&(u, y, _)| (coef[0] + coef[1] * u + coef[2] * u * u - y).abs() as f32)
            .collect();
        let cutoff = 1.5f32.max(percentile(&residuals, 80.0));
        let kept: Vec<(f64, f64, f64)> = pts
            .iter()
            .zip(residuals.iter())
            .filter(|(_, &r)| r < cutoff)
            .map(|(&p, _)| p)
            .collect();
        if kept.len() < 4 {
            break;
        }
        pts = kept;
    }

    let c = coef[0] / ah as f64;
    let t = coef[1] / ah as f64;
    let s = if quadratic { coef[2] / ah as f64 } else { 0.0 };
    let (vx, vy) = anchor_vertex(c, t, s);
    let low_confidence = best_score < 0.22 || pts.len() < 15;
    DetectedAnchor {
        mode,
        c,
        t,
        s,
        vertex_x: vx,
        vertex_y: vy,
        score: best_score.max(0.0),
        inliers: pts.len(),
        low_confidence,
    }
}

fn detect_focal_point(lab: &super::image_ops::LabF32, hint: &AnchorHint) -> DetectedAnchor {
    let y0 = ((hint.crest_range[0].clamp(0.05, 0.90)) * lab.height as f64) as usize;
    let y1 = ((hint.crest_range[1].clamp(0.10, 0.95)) * lab.height as f64) as usize;
    let mut w_sum = 0.0f64;
    let mut x_sum = 0.0f64;
    let mut y_sum = 0.0f64;
    let mut count = 0usize;
    for y in y0.max(2)..y1.min(lab.height.saturating_sub(2)) {
        for x in 2..lab.width.saturating_sub(2) {
            let l1 = lab.get(x - 1, y);
            let l2 = lab.get(x + 1, y);
            let u1 = lab.get(x, y - 1);
            let u2 = lab.get(x, y + 1);
            let gx = (l2[0] - l1[0]).hypot((l2[1] - l1[1]).hypot(l2[2] - l1[2])) as f64;
            let gy = (u2[0] - u1[0]).hypot((u2[1] - u1[1]).hypot(u2[2] - u1[2])) as f64;
            let mag = gx.hypot(gy);
            if mag > 8.0 {
                w_sum += mag;
                x_sum += mag * (x as f64 / lab.width as f64);
                y_sum += mag * (y as f64 / lab.height as f64);
                count += 1;
            }
        }
    }
    let (vx, vy) = if w_sum > 1e-6 {
        (x_sum / w_sum, y_sum / w_sum)
    } else {
        (0.5, 0.5)
    };
    DetectedAnchor {
        mode: AnchorMode::FocalPoint,
        c: vy,
        t: 0.0,
        s: 0.0,
        vertex_x: vx,
        vertex_y: vy,
        score: if count > 0 {
            (w_sum / (count as f64 * 40.0)).min(1.0)
        } else {
            0.0
        },
        inliers: count,
        low_confidence: count < 20,
    }
}

/// Solve scale & offset `(screen = scale * plate + offset)` placing the anchor vertex
/// at `(target_x * canvas_w, target_y * canvas_h)` while guaranteeing full canvas cover.
pub fn solve_framing(
    anchor: &DetectedAnchor,
    plate_w: usize,
    plate_h: usize,
    canvas_w: usize,
    canvas_h: usize,
    target_x: f64,
    target_y: f64,
    sag_target: f64,
    max_scale: f64,
    dc_offset: f64,
) -> FramingSolution {
    let c_eff = anchor.c + dc_offset;
    let (xv, yv) = anchor_vertex(c_eff, anchor.t, anchor.s);
    let pw = plate_w.max(1) as f64;
    let ph = plate_h.max(1) as f64;
    let w = canvas_w.max(1) as f64;
    let h = canvas_h.max(1) as f64;

    let x0 = target_x * w;
    let y0 = target_y * h;
    let px = (xv * pw).clamp(1.0, (pw - 1.0).max(1.0));
    let py = (yv * ph).clamp(1.0, (ph - 1.0).max(1.0));

    let cover = (x0 / px)
        .max((w - x0) / (pw - px).max(1.0))
        .max(y0 / py)
        .max((h - y0) / (ph - py).max(1.0))
        * 1.004;

    let k = anchor.s * ph / (pw * 0.5).powi(2);
    let s_sag = if k > 1e-9 && sag_target > 1e-6 {
        k * w * w / (4.0 * sag_target * h)
    } else {
        cover
    };
    let s = cover.max(s_sag.min(max_scale.max(cover)));
    let sag_screen = if s > 1e-9 {
        k * w * w / (4.0 * s * h)
    } else {
        0.0
    };
    FramingSolution {
        scale: s,
        offset_x: x0 - s * px,
        offset_y: y0 - s * py,
        sag_screen,
        cover_scale: cover,
        vertex_x: xv,
        vertex_y: yv,
    }
}

/// Evaluate screen-space arc `y(x)` given plate dimensions and framing solution.
pub fn screen_arc_y(
    anchor: &DetectedAnchor,
    plate_w: usize,
    plate_h: usize,
    framing: &FramingSolution,
    screen_x: f64,
    dc_offset: f64,
) -> f64 {
    let pw = plate_w.max(1) as f64;
    let ph = plate_h.max(1) as f64;
    let u = ((screen_x - framing.offset_x) / framing.scale / pw) * 2.0 - 1.0;
    let c = anchor.c + dc_offset;
    framing.scale * ph * (c + anchor.t * u + anchor.s * u * u) + framing.offset_y
}

/// Batch-lock plates, write `lock.json`, and render an annotated contact sheet
/// (`yellow` = detected anchor curve, `magenta` = vertex, `cyan` = target line).
pub fn lock_plates_batch(
    plates: &[(String, std::path::PathBuf)],
    mode: AnchorMode,
    canvas_w: usize,
    canvas_h: usize,
    target_x: f64,
    target_y: f64,
    sag_target: f64,
    max_scale: f64,
    hints: &BTreeMap<String, AnchorHint>,
    lock_json_out: &Path,
    sheet_out: Option<&Path>,
) -> io::Result<Value> {
    let mut records: BTreeMap<String, PlateLockRecord> = if lock_json_out.is_file() {
        serde_json::from_slice(&std::fs::read(lock_json_out)?).unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let mut tiles: Vec<RgbF32> = Vec::with_capacity(plates.len());
    let mut low_conf = Vec::new();
    let mut crests = Vec::new();

    for (name, path) in plates {
        let img = load_rgb_f32(path)?;
        let hint = hints.get(name);
        let anchor = detect_anchor(&img, mode.clone(), hint);
        let framing = solve_framing(
            &anchor, img.width, img.height, canvas_w, canvas_h, target_x, target_y, sag_target,
            max_scale, 0.0,
        );
        if anchor.low_confidence {
            low_conf.push(name.clone());
        }
        crests.push(anchor.vertex_y);

        // Build annotated 640x360 tile for visual inspection.
        let mut tile = resize_rgb(&img, 640, 360);
        let ty = (target_y * 360.0).round() as i32;
        draw_line(&mut tile, 0, ty, 639, ty, [0.0, 0.9, 1.0], 1);
        if mode != AnchorMode::FocalPoint {
            let mut pts = Vec::with_capacity(640);
            for x in 0..640 {
                let u = (x as f64 / 639.0) * 2.0 - 1.0;
                let y = ((anchor.c + anchor.t * u + anchor.s * u * u) * 360.0).round() as i32;
                pts.push((x, y));
            }
            draw_polyline(&mut tile, &pts, [1.0, 0.9, 0.0], 2);
        }
        draw_circle(
            &mut tile,
            (anchor.vertex_x * 640.0).round() as i32,
            (anchor.vertex_y * 360.0).round() as i32,
            5,
            [1.0, 0.0, 1.0],
        );
        let short = name.rsplit('/').next().unwrap_or(name);
        let tag = format!(
            "{} V({:.2},{:.3}) S{:.3} N{}{}",
            short,
            anchor.vertex_x,
            anchor.vertex_y,
            anchor.s,
            anchor.inliers,
            if anchor.low_confidence { " LOW" } else { "" }
        );
        draw_label(&mut tile, 6, 8, &tag, 1, [1.0, 1.0, 1.0]);
        tiles.push(tile);

        records.insert(
            name.clone(),
            PlateLockRecord {
                name: name.clone(),
                width: img.width,
                height: img.height,
                canvas_width: Some(canvas_w),
                canvas_height: Some(canvas_h),
                anchor,
                framing,
            },
        );
    }

    if let Some(parent) = lock_json_out.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(lock_json_out, serde_json::to_vec_pretty(&records)?)?;

    let mut sheet_path_str = String::new();
    if let Some(out_path) = sheet_out {
        if !tiles.is_empty() {
            let cols = tiles.len().min(4);
            let grid = compose_grid(&tiles, cols);
            save_rgb_f32(&grid, out_path, 86)?;
            sheet_path_str = out_path.to_string_lossy().into_owned();
        }
    }

    let raw_iqr_pct = super::image_ops::iqr_f64(&crests) * 100.0;
    Ok(json!({
        "ok": true,
        "count": plates.len(),
        "target_x": target_x,
        "target_y": target_y,
        "raw_crest_iqr_pct": (raw_iqr_pct * 100.0).round() / 100.0,
        "locked_crest_iqr_pct": 0.0,
        "low_confidence_plates": low_conf,
        "lock_json": lock_json_out.to_string_lossy(),
        "contact_sheet": sheet_path_str,
        "records": records,
    }))
}
