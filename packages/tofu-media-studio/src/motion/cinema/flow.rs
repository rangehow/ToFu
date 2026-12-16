//! Pure-Rust multi-scale pyramidal dense optical flow, robust global-camera
//! similarity fitting, and forward-backward flow consistency maps.

use super::image_ops::{
    gaussian_blur_gray, median_f64, percentile, reflect_index, resize_gray, sample_rgb_reflect,
    sobel_gradients, GrayF32, RgbF32,
};

#[derive(Clone, Debug)]
pub struct FlowField {
    pub width: usize,
    pub height: usize,
    pub u: Vec<f32>,
    pub v: Vec<f32>,
}

impl FlowField {
    pub fn zeros(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            u: vec![0.0; width * height],
            v: vec![0.0; width * height],
        }
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize) -> (f32, f32) {
        let idx = y * self.width + x;
        (self.u[idx], self.v[idx])
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, ux: f32, vy: f32) {
        let idx = y * self.width + x;
        self.u[idx] = ux;
        self.v[idx] = vy;
    }

    #[inline]
    pub fn sample_reflect(&self, x: f32, y: f32) -> (f32, f32) {
        let x0 = x.floor() as isize;
        let y0 = y.floor() as isize;
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;
        let rx0 = reflect_index(x0, self.width);
        let rx1 = reflect_index(x0 + 1, self.width);
        let ry0 = reflect_index(y0, self.height);
        let ry1 = reflect_index(y0 + 1, self.height);
        let (u00, v00) = self.get(rx0, ry0);
        let (u10, v10) = self.get(rx1, ry0);
        let (u01, v01) = self.get(rx0, ry1);
        let (u11, v11) = self.get(rx1, ry1);
        let ut = u00 + (u10 - u00) * fx;
        let ub = u01 + (u11 - u01) * fx;
        let vt = v00 + (v10 - v00) * fx;
        let vb = v01 + (v11 - v01) * fx;
        (ut + (ub - ut) * fy, vt + (vb - vt) * fy)
    }

    pub fn upsample(&self, dst_w: usize, dst_h: usize) -> Self {
        let mut out = Self::zeros(dst_w, dst_h);
        if self.width == 0 || self.height == 0 || dst_w == 0 || dst_h == 0 {
            return out;
        }
        let sx = self.width as f32 / dst_w as f32;
        let sy = self.height as f32 / dst_h as f32;
        let scale_u = dst_w as f32 / self.width as f32;
        let scale_v = dst_h as f32 / self.height as f32;
        for y in 0..dst_h {
            let fy = (y as f32 + 0.5) * sy - 0.5;
            for x in 0..dst_w {
                let fx = (x as f32 + 0.5) * sx - 0.5;
                let (u, v) = self.sample_reflect(fx, fy);
                out.set(x, y, u * scale_u, v * scale_v);
            }
        }
        out
    }

    pub fn magnitude_map(&self) -> GrayF32 {
        let mut out = GrayF32::zeros(self.width, self.height);
        for i in 0..out.data.len() {
            out.data[i] = self.u[i].hypot(self.v[i]);
        }
        out
    }
}

/// Box-filter sum over a `(2*r + 1) x (2*r + 1)` window via integral image (O(W*H)).
fn box_sum(src: &[f32], w: usize, h: usize, radius: usize) -> Vec<f32> {
    let mut sat = vec![0.0f64; (w + 1) * (h + 1)];
    for y in 0..h {
        let mut row_sum = 0.0f64;
        for x in 0..w {
            row_sum += src[y * w + x] as f64;
            sat[(y + 1) * (w + 1) + (x + 1)] = sat[y * (w + 1) + (x + 1)] + row_sum;
        }
    }
    let mut out = vec![0.0f32; w * h];
    let r = radius as isize;
    for y in 0..h {
        let y0 = (y as isize - r).max(0) as usize;
        let y1 = (y as isize + r + 1).min(h as isize) as usize;
        for x in 0..w {
            let x0 = (x as isize - r).max(0) as usize;
            let x1 = (x as isize + r + 1).min(w as isize) as usize;
            let s = sat[y1 * (w + 1) + x1] - sat[y0 * (w + 1) + x1] - sat[y1 * (w + 1) + x0]
                + sat[y0 * (w + 1) + x0];
            out[y * w + x] = s as f32;
        }
    }
    out
}

fn build_pyramid(img: &GrayF32, levels: usize) -> Vec<GrayF32> {
    let mut pyr = Vec::with_capacity(levels);
    pyr.push(img.clone());
    for _ in 1..levels {
        let prev = pyr.last().expect("pyramid non-empty");
        if prev.width < 32 || prev.height < 18 {
            break;
        }
        let blurred = gaussian_blur_gray(prev, 1.0);
        pyr.push(resize_gray(&blurred, prev.width / 2, prev.height / 2));
    }
    pyr
}

/// Coarse-to-fine pyramidal Lucas-Kanade dense optical flow `a -> b`.
/// Returns displacement `(u, v)` in pixels at `a`'s resolution.
pub fn compute_dense_flow(a: &GrayF32, b: &GrayF32) -> FlowField {
    if a.width != b.width || a.height != b.height || a.width < 8 || a.height < 8 {
        return FlowField::zeros(a.width, a.height);
    }
    let pyr_a = build_pyramid(a, 4);
    let pyr_b = build_pyramid(b, pyr_a.len());
    let Some(coarsest) = pyr_a.last() else {
        return FlowField::zeros(a.width, a.height);
    };
    let mut flow = FlowField::zeros(coarsest.width, coarsest.height);

    for level in (0..pyr_a.len()).rev() {
        let ia = &pyr_a[level];
        let ib = &pyr_b[level];
        if flow.width != ia.width || flow.height != ia.height {
            flow = flow.upsample(ia.width, ia.height);
        }
        let w = ia.width;
        let h = ia.height;
        let n = w * h;
        let (gx, gy) = sobel_gradients(ia);
        // Scale Sobel derivative to central-difference units (1/8).
        let mut ix = vec![0.0f32; n];
        let mut iy = vec![0.0f32; n];
        let mut ixx = vec![0.0f32; n];
        let mut iyy = vec![0.0f32; n];
        let mut ixy = vec![0.0f32; n];
        for i in 0..n {
            ix[i] = gx.data[i] * 0.125;
            iy[i] = gy.data[i] * 0.125;
            ixx[i] = ix[i] * ix[i];
            iyy[i] = iy[i] * iy[i];
            ixy[i] = ix[i] * iy[i];
        }
        let radius = if level == 0 { 4 } else { 3 };
        let sxx = box_sum(&ixx, w, h, radius);
        let syy = box_sum(&iyy, w, h, radius);
        let sxy = box_sum(&ixy, w, h, radius);

        let iters = if level == 0 { 2 } else { 3 };
        let mut ixt = vec![0.0f32; n];
        let mut iyt = vec![0.0f32; n];
        for _ in 0..iters {
            for y in 0..h {
                for x in 0..w {
                    let idx = y * w + x;
                    let wx = x as f32 + flow.u[idx];
                    let wy = y as f32 + flow.v[idx];
                    let it = ib.sample_reflect(wx, wy) - ia.data[idx];
                    ixt[idx] = ix[idx] * it;
                    iyt[idx] = iy[idx] * it;
                }
            }
            let sxt = box_sum(&ixt, w, h, radius);
            let syt = box_sum(&iyt, w, h, radius);
            for idx in 0..n {
                let a00 = sxx[idx] + 1e-3;
                let a11 = syy[idx] + 1e-3;
                let a01 = sxy[idx];
                let det = a00 * a11 - a01 * a01;
                if det > 1e-6 {
                    let du = -(a11 * sxt[idx] - a01 * syt[idx]) / det;
                    let dv = -(a00 * syt[idx] - a01 * sxt[idx]) / det;
                    flow.u[idx] += du.clamp(-4.0, 4.0);
                    flow.v[idx] += dv.clamp(-4.0, 4.0);
                }
            }
            // Light flow regularization keeps dense warp smooth across low-texture zones.
            let gu = gaussian_blur_gray(
                &GrayF32 {
                    width: w,
                    height: h,
                    data: flow.u.clone(),
                },
                0.9,
            );
            let gv = gaussian_blur_gray(
                &GrayF32 {
                    width: w,
                    height: h,
                    data: flow.v.clone(),
                },
                0.9,
            );
            flow.u = gu.data;
            flow.v = gv.data;
        }
    }
    flow
}

/// Warp `img` forward along `flow` by fraction `alpha` (`dst(x, y) = src(x - alpha*u, y - alpha*v)`).
pub fn warp_rgb_by_flow(src: &RgbF32, flow: &FlowField, alpha: f32) -> RgbF32 {
    let mut out = RgbF32::zeros(src.width, src.height);
    let sx = flow.width as f32 / src.width.max(1) as f32;
    let sy = flow.height as f32 / src.height.max(1) as f32;
    let inv_sx = if sx > 1e-9 { 1.0 / sx } else { 1.0 };
    let inv_sy = if sy > 1e-9 { 1.0 / sy } else { 1.0 };
    for y in 0..src.height {
        let fy = y as f32 * sy;
        for x in 0..src.width {
            let fx = x as f32 * sx;
            let (u, v) = flow.sample_reflect(fx, fy);
            let ux = u * inv_sx;
            let vy = v * inv_sy;
            out.set(
                x,
                y,
                sample_rgb_reflect(src, x as f32 - alpha * ux, y as f32 - alpha * vy),
            );
        }
    }
    out
}

/// Compute forward-backward flow consistency error at `a`'s pixel grid.
pub fn forward_backward_error(fab: &FlowField, fba: &FlowField) -> GrayF32 {
    let mut err = GrayF32::zeros(fab.width, fab.height);
    for y in 0..fab.height {
        for x in 0..fab.width {
            let (u, v) = fab.get(x, y);
            let (bu, bv) = fba.sample_reflect(x as f32 + u, y as f32 + v);
            err.set(x, y, (u + bu).hypot(v + bv));
        }
    }
    err
}

#[derive(Clone, Debug)]
pub struct SimilarityFit {
    pub scale: f64,
    pub rot_rad: f64,
    pub tx: f64,
    pub ty: f64,
    pub residual_p75: f64,
    pub local_moving_frac: f64,
    pub residual_map: GrayF32,
}

fn solve_4x4(mut a: [[f64; 4]; 4], mut b: [f64; 4]) -> Option<[f64; 4]> {
    for col in 0..4 {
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
        for row in (col + 1)..4 {
            let factor = a[row][col] / div;
            for k in col..4 {
                a[row][k] -= factor * a[col][k];
            }
            b[row] -= factor * b[col];
        }
    }
    let mut x = [0.0f64; 4];
    for row in (0..4).rev() {
        let mut sum = b[row];
        for k in (row + 1)..4 {
            sum -= a[row][k] * x[k];
        }
        x[row] = sum / a[row][row];
    }
    Some(x)
}

/// Fit global similarity transform `x' = a*x - b*y + tx, y' = b*x + a*y + ty`
/// to dense flow `a -> b` using 4-round IRLS weighted by texture gradient.
/// Separates camera pan/zoom/roll from true local in-shot subject motion.
pub fn fit_similarity_motion(prev: &GrayF32, cur: &GrayF32) -> SimilarityFit {
    let flow = compute_dense_flow(prev, cur);
    let (gx, gy) = sobel_gradients(prev);
    let w = prev.width;
    let h = prev.height;
    let mut tex = vec![0.0f32; w * h];
    for i in 0..tex.len() {
        tex[i] = gx.data[i].hypot(gy.data[i]);
    }
    let tex_p60 = percentile(&tex, 60.0).max(1e-6);
    let tex_p40 = percentile(&tex, 40.0);

    let mut samples = Vec::new();
    let cx = w as f64 * 0.5;
    let cy = h as f64 * 0.5;
    let step = 5usize;
    let mut y = 4usize;
    while y + 4 < h {
        let mut x = 4usize;
        while x + 4 < w {
            let idx = y * w + x;
            let wt = (tex[idx] / tex_p60).clamp(0.0, 1.0) as f64;
            let (u, v) = flow.get(x, y);
            samples.push((x as f64 - cx, y as f64 - cy, u as f64, v as f64, wt));
            x += step;
        }
        y += step;
    }

    let w_sum: f64 = samples.iter().map(|s| s.4).sum();
    let mut p = [1.0f64, 0.0, 0.0, 0.0];
    if w_sum > 20.0 {
        let mut weights: Vec<f64> = samples.iter().map(|s| s.4).collect();
        for _ in 0..4 {
            let mut ata = [[0.0f64; 4]; 4];
            let mut atb = [0.0f64; 4];
            for (s, &wt) in samples.iter().zip(weights.iter()) {
                let w2 = wt * wt;
                let (xc, yc, u, v, _) = *s;
                let r1 = [xc, -yc, 1.0, 0.0];
                let r2 = [yc, xc, 0.0, 1.0];
                let rhs1 = xc + u;
                let rhs2 = yc + v;
                for i in 0..4 {
                    atb[i] += w2 * (r1[i] * rhs1 + r2[i] * rhs2);
                    for j in 0..4 {
                        ata[i][j] += w2 * (r1[i] * r1[j] + r2[i] * r2[j]);
                    }
                }
            }
            let Some(next) = solve_4x4(ata, atb) else {
                break;
            };
            p = next;
            let mut errs = Vec::with_capacity(samples.len());
            let mut strong_errs = Vec::new();
            for &(xc, yc, u, v, wt) in &samples {
                let ex = p[0] * xc - p[1] * yc + p[2] - (xc + u);
                let ey = p[1] * xc + p[0] * yc + p[3] - (yc + v);
                let r = ex.hypot(ey);
                errs.push(r);
                if wt > 0.3 {
                    strong_errs.push(r);
                }
            }
            let k = if strong_errs.is_empty() {
                1.0
            } else {
                median_f64(&strong_errs) * 2.0 + 0.3
            };
            for (idx, &(_, _, _, _, wt)) in samples.iter().enumerate() {
                let wr = (k / errs[idx].max(1e-6)).clamp(0.0, 1.0);
                weights[idx] = wt * wr;
            }
        }
    }

    let scale = p[0].hypot(p[1]);
    let rot_rad = p[1].atan2(p[0]);
    let tx = p[2];
    let ty = p[3];

    let mut residual_map = GrayF32::zeros(w, h);
    let mut strong_res = Vec::new();
    let mut moving_count = 0usize;
    let mut textured_count = 0usize;
    for y in 0..h {
        let yc = y as f64 - cy;
        for x in 0..w {
            let xc = x as f64 - cx;
            let idx = y * w + x;
            let (u, v) = flow.get(x, y);
            let cu = p[0] * xc - p[1] * yc + tx - xc;
            let cv = p[1] * xc + p[0] * yc + ty - yc;
            let res = (u as f64 - cu).hypot(v as f64 - cv) as f32;
            if tex[idx] > tex_p40 {
                residual_map.data[idx] = res;
                textured_count += 1;
                strong_res.push(res);
                if res > 0.6 {
                    moving_count += 1;
                }
            }
        }
    }
    let residual_p75 = if strong_res.is_empty() {
        0.0
    } else {
        percentile(&strong_res, 75.0) as f64
    };
    let local_moving_frac = if textured_count > 0 {
        moving_count as f64 / textured_count as f64
    } else {
        0.0
    };
    SimilarityFit {
        scale,
        rot_rad,
        tx,
        ty,
        residual_p75,
        local_moving_frac,
        residual_map,
    }
}
