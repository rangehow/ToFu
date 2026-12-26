//! Pure-Rust f32 RGB / CIE-Lab image primitives, filtering, geometric warping,
//! contact-sheet annotation (with embedded 5x7 bitmap font), and read-only
//! visual inspection transforms (`inspect_image`).

use std::io;
use std::path::Path;

use image::{DynamicImage, GenericImageView, ImageFormat, Rgb, RgbImage};
use serde_json::{json, Value};

/// Linear-ish f32 RGB buffer in `[0.0, 1.0]` with row-major interleaved RGB.
#[derive(Clone, Debug)]
pub struct RgbF32 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl RgbF32 {
    pub fn zeros(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0.0; width * height * 3],
        }
    }

    pub fn from_rgb_image(img: &RgbImage) -> Self {
        let width = img.width() as usize;
        let height = img.height() as usize;
        let mut data = Vec::with_capacity(width * height * 3);
        for px in img.pixels() {
            data.push(px[0] as f32 / 255.0);
            data.push(px[1] as f32 / 255.0);
            data.push(px[2] as f32 / 255.0);
        }
        Self {
            width,
            height,
            data,
        }
    }

    pub fn from_raw_rgb24(width: usize, height: usize, bytes: &[u8]) -> io::Result<Self> {
        let expected = width * height * 3;
        if bytes.len() < expected {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "rgb24 buffer too short: got {}, expected {expected}",
                    bytes.len()
                ),
            ));
        }
        let mut data = Vec::with_capacity(expected);
        for &b in &bytes[..expected] {
            data.push(b as f32 / 255.0);
        }
        Ok(Self {
            width,
            height,
            data,
        })
    }

    pub fn to_rgb_image(&self) -> RgbImage {
        let mut out = RgbImage::new(self.width as u32, self.height as u32);
        for y in 0..self.height {
            for x in 0..self.width {
                let idx = (y * self.width + x) * 3;
                let r = (self.data[idx].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                let g = (self.data[idx + 1].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                let b = (self.data[idx + 2].clamp(0.0, 1.0) * 255.0 + 0.5) as u8;
                out.put_pixel(x as u32, y as u32, Rgb([r, g, b]));
            }
        }
        out
    }

    pub fn to_raw_rgb24(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.data.len());
        for &v in &self.data {
            out.push((v.clamp(0.0, 1.0) * 255.0 + 0.5) as u8);
        }
        out
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize) -> [f32; 3] {
        let idx = (y * self.width + x) * 3;
        [self.data[idx], self.data[idx + 1], self.data[idx + 2]]
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, rgb: [f32; 3]) {
        let idx = (y * self.width + x) * 3;
        self.data[idx] = rgb[0];
        self.data[idx + 1] = rgb[1];
        self.data[idx + 2] = rgb[2];
    }

    #[inline]
    pub fn add_clamped(&mut self, x: usize, y: usize, rgb: [f32; 3]) {
        let idx = (y * self.width + x) * 3;
        self.data[idx] = (self.data[idx] + rgb[0]).clamp(0.0, 1.0);
        self.data[idx + 1] = (self.data[idx + 1] + rgb[1]).clamp(0.0, 1.0);
        self.data[idx + 2] = (self.data[idx + 2] + rgb[2]).clamp(0.0, 1.0);
    }

    pub fn to_luma(&self) -> GrayF32 {
        let mut data = Vec::with_capacity(self.width * self.height);
        for chunk in self.data.chunks_exact(3) {
            // ITU-R BT.709 luminance coefficients.
            data.push(0.2126 * chunk[0] + 0.7152 * chunk[1] + 0.0722 * chunk[2]);
        }
        GrayF32 {
            width: self.width,
            height: self.height,
            data,
        }
    }

    pub fn flip_horizontal(&self) -> Self {
        let mut out = Self::zeros(self.width, self.height);
        for y in 0..self.height {
            for x in 0..self.width {
                out.set(self.width - 1 - x, y, self.get(x, y));
            }
        }
        out
    }
}

/// Single-channel f32 image (luma, mask, gradient magnitude, etc.).
#[derive(Clone, Debug)]
pub struct GrayF32 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl GrayF32 {
    pub fn zeros(width: usize, height: usize) -> Self {
        Self {
            width,
            height,
            data: vec![0.0; width * height],
        }
    }

    #[inline]
    pub fn get(&self, x: usize, y: usize) -> f32 {
        self.data[y * self.width + x]
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, val: f32) {
        self.data[y * self.width + x] = val;
    }

    #[inline]
    pub fn sample_reflect(&self, x: f32, y: f32) -> f32 {
        if self.width == 0 || self.height == 0 {
            return 0.0;
        }
        let x0 = x.floor() as isize;
        let y0 = y.floor() as isize;
        let fx = x - x0 as f32;
        let fy = y - y0 as f32;
        let rx0 = reflect_index(x0, self.width);
        let rx1 = reflect_index(x0 + 1, self.width);
        let ry0 = reflect_index(y0, self.height);
        let ry1 = reflect_index(y0 + 1, self.height);
        let p00 = self.get(rx0, ry0);
        let p10 = self.get(rx1, ry0);
        let p01 = self.get(rx0, ry1);
        let p11 = self.get(rx1, ry1);
        let top = p00 + (p10 - p00) * fx;
        let bot = p01 + (p11 - p01) * fx;
        top + (bot - top) * fy
    }
}

/// CIE Lab pixel buffer (`L` in `[0, 100]`, `a` and `b` roughly `[-128, 127]`).
#[derive(Clone, Debug)]
pub struct LabF32 {
    pub width: usize,
    pub height: usize,
    pub data: Vec<f32>,
}

impl LabF32 {
    #[inline]
    pub fn get(&self, x: usize, y: usize) -> [f32; 3] {
        let idx = (y * self.width + x) * 3;
        [self.data[idx], self.data[idx + 1], self.data[idx + 2]]
    }
}

pub(super) fn decode_image(path: &Path) -> io::Result<DynamicImage> {
    image::open(path).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot open image: {e}"),
        )
    })
}

pub fn load_rgb_f32(path: &Path) -> io::Result<RgbF32> {
    Ok(RgbF32::from_rgb_image(&decode_image(path)?.into_rgb8()))
}

pub fn save_rgb_f32(img: &RgbF32, path: &Path, jpeg_quality: u8) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let rgb = img.to_rgb_image();
    let ext = path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(ext.as_str(), "jpg" | "jpeg") {
        let mut out = Vec::new();
        let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, jpeg_quality);
        enc.encode_image(&rgb)
            .map_err(|e| io::Error::other(format!("jpeg encode failed: {e}")))?;
        std::fs::write(path, out)
    } else {
        rgb.save_with_format(path, ImageFormat::Png)
            .map_err(|e| io::Error::other(format!("png encode failed: {e}")))
    }
}

pub fn encode_png_bytes(img: &RgbF32) -> io::Result<Vec<u8>> {
    let rgb = img.to_rgb_image();
    let mut cursor = io::Cursor::new(Vec::new());
    DynamicImage::ImageRgb8(rgb)
        .write_to(&mut cursor, ImageFormat::Png)
        .map_err(|e| io::Error::other(format!("png encode failed: {e}")))?;
    Ok(cursor.into_inner())
}

pub fn encode_jpeg_bytes(img: &RgbF32, quality: u8) -> io::Result<Vec<u8>> {
    let rgb = img.to_rgb_image();
    let mut out = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    enc.encode_image(&rgb)
        .map_err(|e| io::Error::other(format!("jpeg encode failed: {e}")))?;
    Ok(out)
}

#[inline]
pub fn reflect_index(idx: isize, len: usize) -> usize {
    if len <= 1 {
        return 0;
    }
    let max = (len - 1) as u128;
    let period = 2 * max;
    let rem = (idx as i128).rem_euclid(period as i128) as u128;
    let reflected = if rem <= max { rem } else { period - rem };
    reflected as usize
}

#[inline]
fn srgb_to_linear(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.04045 {
        c / 12.92
    } else {
        ((c + 0.055) / 1.055).powf(2.4)
    }
}

#[inline]
fn linear_to_srgb(c: f32) -> f32 {
    let c = c.clamp(0.0, 1.0);
    if c <= 0.0031308 {
        12.92 * c
    } else {
        1.055 * c.powf(1.0 / 2.4) - 0.055
    }
}

#[inline]
fn lab_f(t: f32) -> f32 {
    const DELTA: f32 = 6.0 / 29.0;
    const DELTA3: f32 = DELTA * DELTA * DELTA;
    if t > DELTA3 {
        t.cbrt()
    } else {
        t / (3.0 * DELTA * DELTA) + 4.0 / 29.0
    }
}

#[inline]
fn lab_f_inv(t: f32) -> f32 {
    const DELTA: f32 = 6.0 / 29.0;
    if t > DELTA {
        t * t * t
    } else {
        3.0 * DELTA * DELTA * (t - 4.0 / 29.0)
    }
}

/// Convert sRGB `[0, 1]` to CIE Lab (D65 illuminant).
#[inline]
pub fn rgb_pixel_to_lab(rgb: [f32; 3]) -> [f32; 3] {
    let r = srgb_to_linear(rgb[0]);
    let g = srgb_to_linear(rgb[1]);
    let b = srgb_to_linear(rgb[2]);
    let x = (0.4124564 * r + 0.3575761 * g + 0.1804375 * b) / 0.95047;
    let y = 0.2126729 * r + 0.7151522 * g + 0.0721750 * b;
    let z = (0.0193339 * r + 0.119_192 * g + 0.9503041 * b) / 1.08883;
    let fx = lab_f(x);
    let fy = lab_f(y);
    let fz = lab_f(z);
    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

/// Convert CIE Lab (D65) back to sRGB `[0, 1]`.
#[inline]
pub fn lab_pixel_to_rgb(lab: [f32; 3]) -> [f32; 3] {
    let fy = (lab[0] + 16.0) / 116.0;
    let fx = fy + lab[1] / 500.0;
    let fz = fy - lab[2] / 200.0;
    let x = 0.95047 * lab_f_inv(fx);
    let y = lab_f_inv(fy);
    let z = 1.08883 * lab_f_inv(fz);
    let r = 3.2404542 * x - 1.5371385 * y - 0.4985314 * z;
    let g = -0.969_266 * x + 1.8760108 * y + 0.0415560 * z;
    let b = 0.0556434 * x - 0.2040259 * y + 1.0572252 * z;
    [linear_to_srgb(r), linear_to_srgb(g), linear_to_srgb(b)]
}

pub fn rgb_to_lab(img: &RgbF32) -> LabF32 {
    let mut data = Vec::with_capacity(img.data.len());
    for chunk in img.data.chunks_exact(3) {
        let lab = rgb_pixel_to_lab([chunk[0], chunk[1], chunk[2]]);
        data.extend_from_slice(&lab);
    }
    LabF32 {
        width: img.width,
        height: img.height,
        data,
    }
}

pub fn lab_to_rgb(lab: &LabF32) -> RgbF32 {
    let mut data = Vec::with_capacity(lab.data.len());
    for chunk in lab.data.chunks_exact(3) {
        let rgb = lab_pixel_to_rgb([chunk[0], chunk[1], chunk[2]]);
        data.extend_from_slice(&rgb);
    }
    RgbF32 {
        width: lab.width,
        height: lab.height,
        data,
    }
}

/// Area-averaging downscale or bilinear upscale to `(dst_w, dst_h)`.
pub fn resize_rgb(src: &RgbF32, dst_w: usize, dst_h: usize) -> RgbF32 {
    if src.width == dst_w && src.height == dst_h {
        return src.clone();
    }
    if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
        return RgbF32::zeros(dst_w, dst_h);
    }
    let mut out = RgbF32::zeros(dst_w, dst_h);
    let sx = src.width as f32 / dst_w as f32;
    let sy = src.height as f32 / dst_h as f32;
    if sx >= 1.5 && sy >= 1.5 {
        // Box/area filter for crisp anti-aliased downsampling.
        for dy in 0..dst_h {
            let y0 = (dy as f32 * sy).floor() as usize;
            let y1 = (((dy + 1) as f32 * sy).ceil() as usize).min(src.height);
            for dx in 0..dst_w {
                let x0 = (dx as f32 * sx).floor() as usize;
                let x1 = (((dx + 1) as f32 * sx).ceil() as usize).min(src.width);
                let mut acc = [0.0f32; 3];
                let mut count = 0.0f32;
                for y in y0..y1.max(y0 + 1).min(src.height) {
                    for x in x0..x1.max(x0 + 1).min(src.width) {
                        let p = src.get(x, y);
                        acc[0] += p[0];
                        acc[1] += p[1];
                        acc[2] += p[2];
                        count += 1.0;
                    }
                }
                if count > 0.0 {
                    out.set(dx, dy, [acc[0] / count, acc[1] / count, acc[2] / count]);
                }
            }
        }
    } else {
        for dy in 0..dst_h {
            let y = (dy as f32 + 0.5) * sy - 0.5;
            for dx in 0..dst_w {
                let x = (dx as f32 + 0.5) * sx - 0.5;
                out.set(dx, dy, sample_rgb_reflect(src, x, y));
            }
        }
    }
    out
}

pub fn resize_gray(src: &GrayF32, dst_w: usize, dst_h: usize) -> GrayF32 {
    if src.width == dst_w && src.height == dst_h {
        return src.clone();
    }
    if dst_w == 0 || dst_h == 0 || src.width == 0 || src.height == 0 {
        return GrayF32::zeros(dst_w, dst_h);
    }
    let mut out = GrayF32::zeros(dst_w, dst_h);
    let sx = src.width as f32 / dst_w as f32;
    let sy = src.height as f32 / dst_h as f32;
    if sx >= 1.5 && sy >= 1.5 {
        for dy in 0..dst_h {
            let y0 = (dy as f32 * sy).floor() as usize;
            let y1 = (((dy + 1) as f32 * sy).ceil() as usize).min(src.height);
            for dx in 0..dst_w {
                let x0 = (dx as f32 * sx).floor() as usize;
                let x1 = (((dx + 1) as f32 * sx).ceil() as usize).min(src.width);
                let mut acc = 0.0f32;
                let mut count = 0.0f32;
                for y in y0..y1.max(y0 + 1).min(src.height) {
                    for x in x0..x1.max(x0 + 1).min(src.width) {
                        acc += src.get(x, y);
                        count += 1.0;
                    }
                }
                if count > 0.0 {
                    out.set(dx, dy, acc / count);
                }
            }
        }
    } else {
        for dy in 0..dst_h {
            let y = (dy as f32 + 0.5) * sy - 0.5;
            for dx in 0..dst_w {
                let x = (dx as f32 + 0.5) * sx - 0.5;
                out.set(dx, dy, src.sample_reflect(x, y));
            }
        }
    }
    out
}

#[inline]
pub fn sample_rgb_reflect(src: &RgbF32, x: f32, y: f32) -> [f32; 3] {
    if src.width == 0 || src.height == 0 {
        return [0.0; 3];
    }
    let x0 = x.floor() as isize;
    let y0 = y.floor() as isize;
    let fx = x - x0 as f32;
    let fy = y - y0 as f32;
    let rx0 = reflect_index(x0, src.width);
    let rx1 = reflect_index(x0 + 1, src.width);
    let ry0 = reflect_index(y0, src.height);
    let ry1 = reflect_index(y0 + 1, src.height);
    let p00 = src.get(rx0, ry0);
    let p10 = src.get(rx1, ry0);
    let p01 = src.get(rx0, ry1);
    let p11 = src.get(rx1, ry1);
    let mut out = [0.0f32; 3];
    for c in 0..3 {
        let top = p00[c] + (p10[c] - p00[c]) * fx;
        let bot = p01[c] + (p11[c] - p01[c]) * fx;
        out[c] = top + (bot - top) * fy;
    }
    out
}

/// Apply forward affine map `screen = scale * plate + offset` by inverse sampling.
pub fn warp_scale_offset(
    src: &RgbF32,
    dst_w: usize,
    dst_h: usize,
    scale: f32,
    off_x: f32,
    off_y: f32,
) -> RgbF32 {
    let mut out = RgbF32::zeros(dst_w, dst_h);
    let inv = if scale.abs() > 1e-9 { 1.0 / scale } else { 1.0 };
    for y in 0..dst_h {
        let sy = (y as f32 - off_y) * inv;
        for x in 0..dst_w {
            let sx = (x as f32 - off_x) * inv;
            out.set(x, y, sample_rgb_reflect(src, sx, sy));
        }
    }
    out
}

/// Zoom around an anchor point `(anchor_x, anchor_y)` in screen pixel coordinates.
pub fn zoom_about(src: &RgbF32, scale: f32, anchor_x: f32, anchor_y: f32) -> RgbF32 {
    if (scale - 1.0).abs() < 1e-6 {
        return src.clone();
    }
    let off_x = anchor_x * (1.0 - scale);
    let off_y = anchor_y * (1.0 - scale);
    warp_scale_offset(src, src.width, src.height, scale, off_x, off_y)
}

fn gaussian_kernel(sigma: f32) -> Vec<f32> {
    if sigma <= 0.05 {
        return vec![1.0];
    }
    let radius = (sigma * 3.0).ceil() as isize;
    let mut k = Vec::with_capacity((2 * radius + 1) as usize);
    let denom = 2.0 * sigma * sigma;
    let mut sum = 0.0f32;
    for i in -radius..=radius {
        let v = (-(i * i) as f32 / denom).exp();
        k.push(v);
        sum += v;
    }
    for v in &mut k {
        *v /= sum;
    }
    k
}

pub fn gaussian_blur_rgb(src: &RgbF32, sigma: f32) -> RgbF32 {
    if sigma <= 0.05 || src.width == 0 || src.height == 0 {
        return src.clone();
    }
    let kernel = gaussian_kernel(sigma);
    let radius = (kernel.len() / 2) as isize;
    let mut tmp = RgbF32::zeros(src.width, src.height);
    for y in 0..src.height {
        for x in 0..src.width {
            let mut acc = [0.0f32; 3];
            for (ki, &w) in kernel.iter().enumerate() {
                let sx = reflect_index(x as isize + ki as isize - radius, src.width);
                let p = src.get(sx, y);
                acc[0] += p[0] * w;
                acc[1] += p[1] * w;
                acc[2] += p[2] * w;
            }
            tmp.set(x, y, acc);
        }
    }
    let mut out = RgbF32::zeros(src.width, src.height);
    for y in 0..src.height {
        for x in 0..src.width {
            let mut acc = [0.0f32; 3];
            for (ki, &w) in kernel.iter().enumerate() {
                let sy = reflect_index(y as isize + ki as isize - radius, src.height);
                let p = tmp.get(x, sy);
                acc[0] += p[0] * w;
                acc[1] += p[1] * w;
                acc[2] += p[2] * w;
            }
            out.set(x, y, acc);
        }
    }
    out
}

pub fn gaussian_blur_gray(src: &GrayF32, sigma: f32) -> GrayF32 {
    if sigma <= 0.05 || src.width == 0 || src.height == 0 {
        return src.clone();
    }
    let kernel = gaussian_kernel(sigma);
    let radius = (kernel.len() / 2) as isize;
    let mut tmp = GrayF32::zeros(src.width, src.height);
    for y in 0..src.height {
        for x in 0..src.width {
            let mut acc = 0.0f32;
            for (ki, &w) in kernel.iter().enumerate() {
                let sx = reflect_index(x as isize + ki as isize - radius, src.width);
                acc += src.get(sx, y) * w;
            }
            tmp.set(x, y, acc);
        }
    }
    let mut out = GrayF32::zeros(src.width, src.height);
    for y in 0..src.height {
        for x in 0..src.width {
            let mut acc = 0.0f32;
            for (ki, &w) in kernel.iter().enumerate() {
                let sy = reflect_index(y as isize + ki as isize - radius, src.height);
                acc += tmp.get(x, sy) * w;
            }
            out.set(x, y, acc);
        }
    }
    out
}

/// 3x3 Sobel gradients `(gx, gy)` on a grayscale image.
pub fn sobel_gradients(gray: &GrayF32) -> (GrayF32, GrayF32) {
    let mut gx = GrayF32::zeros(gray.width, gray.height);
    let mut gy = GrayF32::zeros(gray.width, gray.height);
    if gray.width < 3 || gray.height < 3 {
        return (gx, gy);
    }
    for y in 0..gray.height {
        let ym = reflect_index(y as isize - 1, gray.height);
        let yp = reflect_index(y as isize + 1, gray.height);
        for x in 0..gray.width {
            let xm = reflect_index(x as isize - 1, gray.width);
            let xp = reflect_index(x as isize + 1, gray.width);
            let a = gray.get(xm, ym);
            let b = gray.get(x, ym);
            let c = gray.get(xp, ym);
            let d = gray.get(xm, y);
            let f = gray.get(xp, y);
            let g = gray.get(xm, yp);
            let h = gray.get(x, yp);
            let i = gray.get(xp, yp);
            gx.set(x, y, (c + 2.0 * f + i) - (a + 2.0 * d + g));
            gy.set(x, y, (g + 2.0 * h + i) - (a + 2.0 * b + c));
        }
    }
    (gx, gy)
}

/// Variance of the 4-neighbor Laplacian scaled to 0..255 luma units (sharpness / HF density).
pub fn laplacian_variance_255(gray: &GrayF32) -> f64 {
    if gray.width < 3 || gray.height < 3 {
        return 0.0;
    }
    let n = ((gray.width - 2) * (gray.height - 2)) as f64;
    let mut sum = 0.0f64;
    let mut sum_sq = 0.0f64;
    for y in 1..gray.height - 1 {
        for x in 1..gray.width - 1 {
            let lap =
                (gray.get(x - 1, y) + gray.get(x + 1, y) + gray.get(x, y - 1) + gray.get(x, y + 1)
                    - 4.0 * gray.get(x, y)) as f64
                    * 255.0;
            sum += lap;
            sum_sq += lap * lap;
        }
    }
    let mean = sum / n;
    (sum_sq / n - mean * mean).max(0.0)
}

/// Exact percentile (`q` in `[0.0, 100.0]`) with linear interpolation.
pub fn percentile(values: &[f32], q: f64) -> f32 {
    if values.is_empty() {
        return 0.0;
    }
    let mut sorted: Vec<f32> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return 0.0;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    let pos = (q.clamp(0.0, 100.0) / 100.0) * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    let frac = (pos - lo as f64) as f32;
    sorted[lo] + (sorted[hi] - sorted[lo]) * frac
}

pub fn median_f64(values: &[f64]) -> f64 {
    let mut sorted: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
    if sorted.is_empty() {
        return 0.0;
    }
    sorted.sort_by(|a, b| a.total_cmp(b));
    let mid = sorted.len() / 2;
    if sorted.len() % 2 == 1 {
        sorted[mid]
    } else {
        0.5 * (sorted[mid - 1] + sorted[mid])
    }
}

pub fn iqr_f64(values: &[f64]) -> f64 {
    let vals: Vec<f32> = values
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .map(|v| v as f32)
        .collect();
    if vals.is_empty() {
        return 0.0;
    }
    (percentile(&vals, 75.0) - percentile(&vals, 25.0)) as f64
}

/// Unified film print grade (`v5b.grade` equivalent):
/// - Soft highlight shoulder above `L = 80` via `tanh`
/// - Soft chroma roll-off toward `Cm = 86`
/// - Optional per-shot chroma multiplier and subtle micro-contrast softening
pub fn apply_print_grade(img: &RgbF32, soften: bool, chroma_scale: f32) -> RgbF32 {
    let mut lab = rgb_to_lab(img);
    for px in lab.data.chunks_exact_mut(3) {
        let mut l = px[0] / 100.0;
        if l > 0.80 {
            l = 0.80 + 0.20 * ((l - 0.80) / 0.20).tanh();
        }
        px[0] = l * 100.0;
        let a = px[1] * chroma_scale;
        let b = px[2] * chroma_scale;
        let c = a.hypot(b);
        if c > 1e-3 {
            let cm = 86.0f32;
            let f = (cm * (c * 0.97 / cm).tanh()) / c;
            px[1] = a * f;
            px[2] = b * f;
        } else {
            px[1] = a;
            px[2] = b;
        }
    }
    let out = lab_to_rgb(&lab);
    if soften {
        let blurred = gaussian_blur_rgb(&out, 0.85);
        let mut mixed = RgbF32::zeros(out.width, out.height);
        for i in 0..out.data.len() {
            mixed.data[i] = (0.6 * out.data[i] + 0.4 * blurred.data[i]).clamp(0.0, 1.0);
        }
        mixed
    } else {
        out
    }
}

// ── Annotation primitives for contact sheets ─────────────────────────────────

pub fn draw_line(
    img: &mut RgbF32,
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
    color: [f32; 3],
    thickness: i32,
) {
    let dx = (x1 - x0).abs();
    let dy = (y1 - y0).abs();
    let steps = dx.max(dy).max(1);
    let r = (thickness - 1).max(0) / 2;
    for i in 0..=steps {
        let t = i as f32 / steps as f32;
        let cx = (x0 as f32 + (x1 - x0) as f32 * t).round() as i32;
        let cy = (y0 as f32 + (y1 - y0) as f32 * t).round() as i32;
        for oy in -r..=r {
            for ox in -r..=r {
                let px = cx + ox;
                let py = cy + oy;
                if px >= 0 && py >= 0 && (px as usize) < img.width && (py as usize) < img.height {
                    img.set(px as usize, py as usize, color);
                }
            }
        }
    }
}

pub fn draw_circle(img: &mut RgbF32, cx: i32, cy: i32, radius: i32, color: [f32; 3]) {
    let r2 = radius * radius;
    for oy in -radius..=radius {
        for ox in -radius..=radius {
            if ox * ox + oy * oy <= r2 {
                let px = cx + ox;
                let py = cy + oy;
                if px >= 0 && py >= 0 && (px as usize) < img.width && (py as usize) < img.height {
                    img.set(px as usize, py as usize, color);
                }
            }
        }
    }
}

pub fn draw_polyline(img: &mut RgbF32, pts: &[(i32, i32)], color: [f32; 3], thickness: i32) {
    for pair in pts.windows(2) {
        draw_line(
            img, pair[0].0, pair[0].1, pair[1].0, pair[1].1, color, thickness,
        );
    }
}

pub(crate) fn glyph_5x7(ch: char) -> [u8; 7] {
    match ch.to_ascii_uppercase() {
        '0' => [
            0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110,
        ],
        '1' => [
            0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        '2' => [
            0b01110, 0b10001, 0b00001, 0b00110, 0b01000, 0b10000, 0b11111,
        ],
        '3' => [
            0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        '4' => [
            0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010,
        ],
        '5' => [
            0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110,
        ],
        '6' => [
            0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110,
        ],
        '7' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000,
        ],
        '8' => [
            0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110,
        ],
        '9' => [
            0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100,
        ],
        'A' => [
            0b01110, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'B' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10001, 0b10001, 0b11110,
        ],
        'C' => [
            0b01110, 0b10001, 0b10000, 0b10000, 0b10000, 0b10001, 0b01110,
        ],
        'D' => [
            0b11100, 0b10010, 0b10001, 0b10001, 0b10001, 0b10010, 0b11100,
        ],
        'E' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b11111,
        ],
        'F' => [
            0b11111, 0b10000, 0b10000, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'G' => [
            0b01110, 0b10001, 0b10000, 0b10111, 0b10001, 0b10001, 0b01110,
        ],
        'H' => [
            0b10001, 0b10001, 0b10001, 0b11111, 0b10001, 0b10001, 0b10001,
        ],
        'I' => [
            0b01110, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110,
        ],
        'J' => [
            0b00111, 0b00010, 0b00010, 0b00010, 0b10010, 0b10010, 0b01100,
        ],
        'K' => [
            0b10001, 0b10010, 0b10100, 0b11000, 0b10100, 0b10010, 0b10001,
        ],
        'L' => [
            0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b10000, 0b11111,
        ],
        'M' => [
            0b10001, 0b11011, 0b10101, 0b10101, 0b10001, 0b10001, 0b10001,
        ],
        'N' => [
            0b10001, 0b11001, 0b10101, 0b10011, 0b10001, 0b10001, 0b10001,
        ],
        'O' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'P' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10000, 0b10000, 0b10000,
        ],
        'Q' => [
            0b01110, 0b10001, 0b10001, 0b10001, 0b10101, 0b10010, 0b01101,
        ],
        'R' => [
            0b11110, 0b10001, 0b10001, 0b11110, 0b10100, 0b10010, 0b10001,
        ],
        'S' => [
            0b01111, 0b10000, 0b10000, 0b01110, 0b00001, 0b00001, 0b11110,
        ],
        'T' => [
            0b11111, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'U' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01110,
        ],
        'V' => [
            0b10001, 0b10001, 0b10001, 0b10001, 0b10001, 0b01010, 0b00100,
        ],
        'W' => [
            0b10001, 0b10001, 0b10001, 0b10101, 0b10101, 0b11011, 0b10001,
        ],
        'X' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b01010, 0b10001, 0b10001,
        ],
        'Y' => [
            0b10001, 0b10001, 0b01010, 0b00100, 0b00100, 0b00100, 0b00100,
        ],
        'Z' => [
            0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b10000, 0b11111,
        ],
        '.' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b01100, 0b01100,
        ],
        ',' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00110, 0b00100, 0b01000,
        ],
        ':' => [
            0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000,
        ],
        '-' => [
            0b00000, 0b00000, 0b00000, 0b11111, 0b00000, 0b00000, 0b00000,
        ],
        '+' => [
            0b00000, 0b00100, 0b00100, 0b11111, 0b00100, 0b00100, 0b00000,
        ],
        '_' => [
            0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b00000, 0b11111,
        ],
        '/' => [
            0b00001, 0b00010, 0b00010, 0b00100, 0b01000, 0b01000, 0b10000,
        ],
        '%' => [
            0b11001, 0b11010, 0b00010, 0b00100, 0b01000, 0b01011, 0b10011,
        ],
        '(' => [
            0b00010, 0b00100, 0b01000, 0b01000, 0b01000, 0b00100, 0b00010,
        ],
        ')' => [
            0b01000, 0b00100, 0b00010, 0b00010, 0b00010, 0b00100, 0b01000,
        ],
        '>' => [
            0b10000, 0b01000, 0b00100, 0b00010, 0b00100, 0b01000, 0b10000,
        ],
        '@' => [
            0b01110, 0b10001, 0b10111, 0b10101, 0b10111, 0b10000, 0b01110,
        ],
        '\'' | '’' => [
            0b00100, 0b00100, 0b01000, 0b00000, 0b00000, 0b00000, 0b00000,
        ],
        _ => [0; 7],
    }
}

/// Draw crisp bitmap text with dark backing bar for readable contact sheets.
pub fn draw_label(img: &mut RgbF32, x0: i32, y0: i32, text: &str, scale: i32, fg: [f32; 3]) {
    let scale = scale.max(1);
    let char_w = 6 * scale;
    let total_w = (text.chars().count() as i32) * char_w + 4;
    let total_h = 7 * scale + 4;
    for py in (y0 - 2).max(0)..(y0 - 2 + total_h).min(img.height as i32) {
        for px in (x0 - 2).max(0)..(x0 - 2 + total_w).min(img.width as i32) {
            let cur = img.get(px as usize, py as usize);
            img.set(
                px as usize,
                py as usize,
                [cur[0] * 0.3, cur[1] * 0.3, cur[2] * 0.3],
            );
        }
    }
    let mut cx = x0;
    for ch in text.chars() {
        let rows = glyph_5x7(ch);
        for (ry, bits) in rows.iter().enumerate() {
            for rx in 0..5 {
                if (bits >> (4 - rx)) & 1 == 1 {
                    for sy in 0..scale {
                        for sx in 0..scale {
                            let px = cx + rx * scale + sx;
                            let py = y0 + (ry as i32) * scale + sy;
                            if px >= 0
                                && py >= 0
                                && (px as usize) < img.width
                                && (py as usize) < img.height
                            {
                                img.set(px as usize, py as usize, fg);
                            }
                        }
                    }
                }
            }
        }
        cx += char_w;
    }
}

/// Tile equal-sized images into a grid with `cols` columns.
pub fn compose_grid(tiles: &[RgbF32], cols: usize) -> RgbF32 {
    if tiles.is_empty() || cols == 0 {
        return RgbF32::zeros(1, 1);
    }
    let tw = tiles[0].width;
    let th = tiles[0].height;
    let rows = tiles.len().div_ceil(cols);
    let mut sheet = RgbF32::zeros(tw * cols, th * rows);
    for (idx, tile) in tiles.iter().enumerate() {
        let r = idx / cols;
        let c = idx % cols;
        let resized = if tile.width == tw && tile.height == th {
            tile.clone()
        } else {
            resize_rgb(tile, tw, th)
        };
        for y in 0..th {
            let src_row = y * tw * 3;
            let dst_row = ((r * th + y) * sheet.width + c * tw) * 3;
            sheet.data[dst_row..dst_row + tw * 3]
                .copy_from_slice(&resized.data[src_row..src_row + tw * 3]);
        }
    }
    sheet
}

/// Prepare a T2I-generated scientific illustration plate for seamless embedding into
/// academic LaTeX/TikZ/SVG figures:
/// 1. Flood-fills connected near-white outer border pixels (`min(r,g,b) >= 242`) cleanly
///    to pure `#FFFFFF` (or transparent RGBA when `transparent_bg == true`) so no ugly
///    off-white rectangular box edge appears on paper or tinted cards.
/// 2. Tightly crops excess outer background margins to the artwork bounding box plus a
///    clean uniform `padding_px` border (honoring C4 in `PAPER_FIGURE_STYLE_REFERENCE.md`).
/// 3. Writes the resulting PNG atomically to `output_path` and returns JSON metrics.
pub fn prepare_paper_illustration_png(
    input_path: &Path,
    output_path: &Path,
    padding_px: u32,
    transparent_bg: bool,
) -> io::Result<Value> {
    let img = image::open(input_path).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot open illustration image: {e}"),
        )
    })?;
    let mut rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    if w == 0 || h == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "illustration image has zero dimension",
        ));
    }
    let w_us = w as usize;
    let h_us = h as usize;
    let is_near_white =
        |p: &image::Rgba<u8>| -> bool { p[3] < 24 || (p[0] >= 242 && p[1] >= 242 && p[2] >= 242) };

    // BFS flood-fill from outer border pixels so interior white highlights of artwork are preserved.
    let mut visited = vec![false; w_us * h_us];
    let mut queue = std::collections::VecDeque::new();
    for x in 0..w_us {
        for y in [0, h_us.saturating_sub(1)] {
            let idx = y * w_us + x;
            if !visited[idx] && is_near_white(rgba.get_pixel(x as u32, y as u32)) {
                visited[idx] = true;
                queue.push_back((x, y));
            }
        }
    }
    for y in 0..h_us {
        for x in [0, w_us.saturating_sub(1)] {
            let idx = y * w_us + x;
            if !visited[idx] && is_near_white(rgba.get_pixel(x as u32, y as u32)) {
                visited[idx] = true;
                queue.push_back((x, y));
            }
        }
    }
    let mut cleaned_bg_pixels = 0usize;
    while let Some((x, y)) = queue.pop_front() {
        let px = rgba.get_pixel_mut(x as u32, y as u32);
        if transparent_bg {
            *px = image::Rgba([255, 255, 255, 0]);
        } else {
            *px = image::Rgba([255, 255, 255, 255]);
        }
        cleaned_bg_pixels += 1;
        let neighbors = [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ];
        for (nx, ny) in neighbors {
            if nx < w_us && ny < h_us {
                let nidx = ny * w_us + nx;
                if !visited[nidx] && is_near_white(rgba.get_pixel(nx as u32, ny as u32)) {
                    visited[nidx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }

    // Find tight bounding box of non-background pixels.
    let mut min_x = w_us;
    let mut min_y = h_us;
    let mut max_x = 0usize;
    let mut max_y = 0usize;
    let mut found = false;
    for y in 0..h_us {
        for x in 0..w_us {
            if !visited[y * w_us + x] {
                found = true;
                min_x = min_x.min(x);
                min_y = min_y.min(y);
                max_x = max_x.max(x);
                max_y = max_y.max(y);
            }
        }
    }

    let (crop_x, crop_y, crop_w, crop_h) = if found {
        let pad = padding_px as usize;
        let x0 = min_x.saturating_sub(pad);
        let y0 = min_y.saturating_sub(pad);
        let x1 = (max_x + 1 + pad).min(w_us);
        let y1 = (max_y + 1 + pad).min(h_us);
        (x0 as u32, y0 as u32, (x1 - x0) as u32, (y1 - y0) as u32)
    } else {
        (0, 0, w, h)
    };

    let cropped = image::imageops::crop_imm(&rgba, crop_x, crop_y, crop_w, crop_h).to_image();
    let out_dyn = if transparent_bg {
        DynamicImage::ImageRgba8(cropped)
    } else {
        DynamicImage::ImageRgb8(DynamicImage::ImageRgba8(cropped).to_rgb8())
    };
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = output_path.with_extension("png.tmp");
    out_dyn
        .save_with_format(&tmp, ImageFormat::Png)
        .map_err(|e| io::Error::other(format!("failed to save prepared illustration PNG: {e}")))?;
    std::fs::rename(&tmp, output_path)?;

    let content_area_fraction = if crop_w > 0 && crop_h > 0 && found {
        let cw = (max_x - min_x + 1) as f64;
        let ch = (max_y - min_y + 1) as f64;
        ((cw * ch) / ((crop_w as f64) * (crop_h as f64))).clamp(0.0, 1.0)
    } else {
        0.0
    };
    Ok(json!({
        "orig_width_px": w,
        "orig_height_px": h,
        "width_px": crop_w,
        "height_px": crop_h,
        "trimmed": crop_w < w || crop_h < h,
        "transparent_bg": transparent_bg,
        "cleaned_bg_pixels": cleaned_bg_pixels,
        "content_area_fraction": (content_area_fraction * 1000.0).round() / 1000.0,
    }))
}

/// Decode a downloaded or workspace-provided raster image (PNG/JPEG), scale it
/// down so its longest side is at most `max_side_px`, and save it atomically as
/// PNG. Returns the final `(width, height)`. Used by the paper-figure visual
/// asset scout so embedded data URIs stay a bounded size for Chromium/PDF.
pub fn normalize_figure_asset_raster(
    input_bytes: &[u8],
    output_path: &Path,
    max_side_px: u32,
) -> io::Result<(u32, u32)> {
    let img = image::load_from_memory(input_bytes).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot decode raster image asset: {e}"),
        )
    })?;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "raster image asset has zero dimension",
        ));
    }
    let max_side = max_side_px.max(1);
    let normalized = if w.max(h) > max_side {
        let scale = max_side as f64 / w.max(h) as f64;
        let nw = ((w as f64 * scale).round() as u32).max(1);
        let nh = ((h as f64 * scale).round() as u32).max(1);
        img.resize_exact(nw, nh, image::imageops::FilterType::Lanczos3)
    } else {
        img
    };
    if let Some(parent) = output_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let mut png_bytes = Vec::new();
    normalized
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), ImageFormat::Png)
        .map_err(|e| io::Error::other(format!("failed to encode normalized asset PNG: {e}")))?;
    tofu_bytes_util::fs_safe::write_file_atomic(output_path, &png_bytes)?;
    Ok(normalized.dimensions())
}

/// Read-only source-resolution visual inspection transform (`inspect_image`).
/// Supports normalized crop `[x0, y0, x1, y1]`, zoom factor, 90-deg rotation,
/// coordinate grid overlay, and optional horizontal anchor line (e.g. `0.505`).
pub fn transform_for_inspection(
    path: &Path,
    crop: Option<[f64; 4]>,
    zoom: Option<f64>,
    rotate_deg: Option<i64>,
    grid: bool,
    anchor_y: Option<f64>,
) -> io::Result<(Vec<u8>, Value)> {
    let mut img = image::open(path).map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("cannot open image: {e}"),
        )
    })?;
    let (orig_w, orig_h) = img.dimensions();
    if let Some(deg) = rotate_deg {
        img = match deg.rem_euclid(360) {
            90 => img.rotate90(),
            180 => img.rotate180(),
            270 => img.rotate270(),
            _ => img,
        };
    }
    let (cur_w, cur_h) = img.dimensions();
    let mut crop_px = [0u32, 0u32, cur_w, cur_h];
    if let Some([x0, y0, x1, y1]) = crop {
        let fx0 = x0.clamp(0.0, 1.0);
        let fy0 = y0.clamp(0.0, 1.0);
        let fx1 = x1.clamp(0.0, 1.0);
        let fy1 = y1.clamp(0.0, 1.0);
        if fx1 <= fx0 || fy1 <= fy0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "crop must satisfy 0 <= x0 < x1 <= 1 and 0 <= y0 < y1 <= 1",
            ));
        }
        let px0 = (fx0 * cur_w as f64).floor() as u32;
        let py0 = (fy0 * cur_h as f64).floor() as u32;
        let pw = ((fx1 - fx0) * cur_w as f64).ceil().max(1.0) as u32;
        let ph = ((fy1 - fy0) * cur_h as f64).ceil().max(1.0) as u32;
        let pw = pw.min(cur_w.saturating_sub(px0)).max(1);
        let ph = ph.min(cur_h.saturating_sub(py0)).max(1);
        img = img.crop_imm(px0, py0, pw, ph);
        crop_px = [px0, py0, px0 + pw, py0 + ph];
    }
    let mut f32_img = RgbF32::from_rgb_image(&img.to_rgb8());
    if let Some(z) = zoom {
        if z.is_finite() && z > 0.05 && (z - 1.0).abs() > 1e-3 {
            let nw = ((f32_img.width as f64 * z).round() as usize).clamp(16, 4096);
            let nh = ((f32_img.height as f64 * z).round() as usize).clamp(16, 4096);
            f32_img = resize_rgb(&f32_img, nw, nh);
        }
    }
    if grid {
        let w = f32_img.width as i32;
        let h = f32_img.height as i32;
        for step in 1..10 {
            let gx = (w * step) / 10;
            let gy = (h * step) / 10;
            draw_line(&mut f32_img, gx, 0, gx, h - 1, [0.0, 0.9, 0.9], 1);
            draw_line(&mut f32_img, 0, gy, w - 1, gy, [0.0, 0.9, 0.9], 1);
            draw_label(
                &mut f32_img,
                gx + 2,
                4,
                &format!(".{step}"),
                1,
                [0.0, 1.0, 1.0],
            );
            draw_label(
                &mut f32_img,
                4,
                gy + 2,
                &format!(".{step}"),
                1,
                [0.0, 1.0, 1.0],
            );
        }
    }
    if let Some(ay) = anchor_y {
        if ay.is_finite() && (0.0..=1.0).contains(&ay) {
            let y = (ay * f32_img.height as f64).round() as i32;
            let x_max = f32_img.width as i32 - 1;
            draw_line(&mut f32_img, 0, y, x_max, y, [1.0, 0.92, 0.0], 2);
            draw_label(
                &mut f32_img,
                6,
                (y - 14).max(2),
                &format!("ANCHOR {:.1}%", ay * 100.0),
                1,
                [1.0, 0.92, 0.0],
            );
        }
    }
    let out_w = f32_img.width;
    let out_h = f32_img.height;
    let bytes = encode_png_bytes(&f32_img)?;
    let meta = json!({
        "source_width": orig_w,
        "source_height": orig_h,
        "output_width": out_w,
        "output_height": out_h,
        "crop_px": crop_px,
        "bytes": bytes.len(),
        "mime": "image/png",
        "grid": grid,
        "anchor_y": anchor_y,
    });
    Ok((bytes, meta))
}

/// Linearly blend two RGB images of matching size (`alpha = 0` → `a`, `1` → `b`).
pub(super) fn blend_rgb(a: &RgbF32, b: &RgbF32, alpha: f32) -> RgbF32 {
    let t = alpha.clamp(0.0, 1.0);
    let inv = 1.0 - t;
    let mut out = RgbF32::zeros(b.width, b.height);
    let len = a.data.len().min(b.data.len());
    for i in 0..len {
        out.data[i] = a.data[i] * inv + b.data[i] * t;
    }
    out
}

/// Uniformly scale RGB brightness in `[0, 1]` (used for fade-to-black transitions).
pub(super) fn scale_rgb_brightness(src: &RgbF32, factor: f32) -> RgbF32 {
    let f = factor.clamp(0.0, 1.0);
    let mut out = src.clone();
    for v in &mut out.data {
        *v *= f;
    }
    out
}

/// Copy `src` onto `dst` at top-left offset `(ox, oy)`, clipping at canvas bounds.
pub(super) fn blit_rgb(dst: &mut RgbF32, src: &RgbF32, ox: usize, oy: usize) {
    let w = src.width.min(dst.width.saturating_sub(ox));
    let h = src.height.min(dst.height.saturating_sub(oy));
    for y in 0..h {
        for x in 0..w {
            dst.set(ox + x, oy + y, src.get(x, y));
        }
    }
}
