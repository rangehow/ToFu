//! Pure-Rust wrap-time NSIS wizard header-band art renderer (`lib/desktop_dist/installer_art.py`).

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::BufReader;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::error::{OpsError, OpsResult};

const PAGE_DU_W: f64 = 266.0;
const PAGE_DU_H: f64 = 130.0;
const BAND_HEIGHT_DU: f64 = 38.0;
const LOGO_DU: (f64, f64, f64, f64) = (14.0, 3.0, 46.0, 32.5);
const NAME_X_DU: f64 = 52.0;

const PAGE_PX_W: usize = 798;
const PAGE_PX_H: usize = 422;
const BAND_LINE_PX: usize = 4;

const BAND_TOP: [u8; 3] = [0x7c, 0x66, 0xd4];
const BAND_BOTTOM: [u8; 3] = [0x55, 0x3c, 0xa8];
const BAND_LINE: [u8; 3] = [0xe6, 0xe1, 0xf7];

const FLOODFILL_THRESH: i32 = 24;
const PAGES: [&str; 4] = ["welcome", "directory", "progress", "finish"];

#[inline]
fn round_py(v: f64) -> i32 {
    v.round_ties_even() as i32
}

#[inline]
fn band_geometry() -> (usize, usize, usize) {
    let band_h = round_py(BAND_HEIGHT_DU / PAGE_DU_H * PAGE_PX_H as f64) as usize;
    (PAGE_PX_W, band_h, band_h + BAND_LINE_PX)
}

#[inline]
fn blend_over_rgb(dst: &mut [u8], sr: u8, sg: u8, sb: u8, sa: u8) {
    if sa == 0 {
        return;
    }
    if sa == 255 {
        dst[0] = sr;
        dst[1] = sg;
        dst[2] = sb;
        return;
    }
    let a = sa as u32;
    let inv = 255 - a;
    dst[0] = ((sr as u32 * a + dst[0] as u32 * inv + 127) / 255) as u8;
    dst[1] = ((sg as u32 * a + dst[1] as u32 * inv + 127) / 255) as u8;
    dst[2] = ((sb as u32 * a + dst[2] as u32 * inv + 127) / 255) as u8;
}

struct RgbaImage {
    width: usize,
    height: usize,
    data: Vec<u8>, // RGBA, 4 bytes per pixel
}

fn decode_png_rgba(path: &Path) -> Option<RgbaImage> {
    let file = File::open(path).ok()?;
    let mut decoder = png::Decoder::new(BufReader::new(file));
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let buf_len = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buf_len];
    let info = reader.next_frame(&mut buf).ok()?;
    let raw = &buf[..info.buffer_size()];
    let w = info.width as usize;
    let h = info.height as usize;
    let mut rgba = Vec::with_capacity(w * h * 4);
    match info.color_type {
        png::ColorType::Rgba => rgba.extend_from_slice(raw),
        png::ColorType::Rgb => {
            for px in raw.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
        }
        png::ColorType::GrayscaleAlpha => {
            for px in raw.chunks_exact(2) {
                rgba.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
        }
        png::ColorType::Grayscale => {
            for &g in raw {
                rgba.extend_from_slice(&[g, g, g, 255]);
            }
        }
        png::ColorType::Indexed => return None,
    }
    if rgba.len() != w * h * 4 {
        return None;
    }
    Some(RgbaImage {
        width: w,
        height: h,
        data: rgba,
    })
}

/// 4-corner BFS flood-fill background cutout matching Pillow `ImageDraw.floodfill(..., thresh=24)`.
fn cut_out_background(src: &RgbaImage) -> RgbaImage {
    let w = src.width;
    let h = src.height;
    if w == 0 || h == 0 {
        return RgbaImage {
            width: w,
            height: h,
            data: Vec::new(),
        };
    }
    let mut cut = vec![false; w * h];
    let mut visited = vec![false; w * h];
    let mut queue = VecDeque::new();

    for &(sx, sy) in &[(0usize, 0usize), (w - 1, 0), (0, h - 1), (w - 1, h - 1)] {
        let sidx = sy * w + sx;
        if cut[sidx] {
            continue;
        }
        visited.fill(false);
        let base = &src.data[sidx * 4..sidx * 4 + 3];
        let (br, bg, bb) = (base[0] as i32, base[1] as i32, base[2] as i32);
        visited[sidx] = true;
        cut[sidx] = true;
        queue.clear();
        queue.push_back((sx, sy));

        while let Some((x, y)) = queue.pop_front() {
            let neighbors = [
                (x.wrapping_add(1), y),
                (x.wrapping_sub(1), y),
                (x, y.wrapping_add(1)),
                (x, y.wrapping_sub(1)),
            ];
            for (nx, ny) in neighbors {
                if nx >= w || ny >= h {
                    continue;
                }
                let nidx = ny * w + nx;
                if visited[nidx] || cut[nidx] {
                    continue;
                }
                visited[nidx] = true;
                let p = &src.data[nidx * 4..nidx * 4 + 3];
                let diff =
                    (p[0] as i32 - br).abs() + (p[1] as i32 - bg).abs() + (p[2] as i32 - bb).abs();
                if diff <= FLOODFILL_THRESH {
                    cut[nidx] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }

    let mut out = vec![0u8; w * h * 4];
    for (i, &is_cut) in cut.iter().enumerate() {
        let off = i * 4;
        if is_cut {
            out[off] = 0;
            out[off + 1] = 0;
            out[off + 2] = 0;
            out[off + 3] = 0;
        } else {
            out[off] = src.data[off];
            out[off + 1] = src.data[off + 1];
            out[off + 2] = src.data[off + 2];
            out[off + 3] = 255;
        }
    }
    RgbaImage {
        width: w,
        height: h,
        data: out,
    }
}

#[inline]
fn lanczos3(x: f64) -> f64 {
    let ax = x.abs();
    if ax < 1e-9 {
        return 1.0;
    }
    if ax >= 3.0 {
        return 0.0;
    }
    let pi_x = std::f64::consts::PI * ax;
    let pi_x_3 = pi_x / 3.0;
    (pi_x.sin() / pi_x) * (pi_x_3.sin() / pi_x_3)
}

/// High-quality separable Lanczos-3 resize on premultiplied RGBA.
fn resize_lanczos3(src: &RgbaImage, dst_w: usize, dst_h: usize) -> RgbaImage {
    if src.width == 0 || src.height == 0 || dst_w == 0 || dst_h == 0 {
        return RgbaImage {
            width: dst_w,
            height: dst_h,
            data: vec![0u8; dst_w * dst_h * 4],
        };
    }

    // Horizontal pass into f32 premultiplied buffer (dst_w x src.height)
    let scale_x = src.width as f64 / dst_w as f64;
    let support_x = 3.0 * scale_x.max(1.0);
    let filter_scale_x = 1.0 / scale_x.max(1.0);
    let mut horiz = vec![0.0f32; dst_w * src.height * 4];

    for dx in 0..dst_w {
        let center = (dx as f64 + 0.5) * scale_x - 0.5;
        let left = (center - support_x).floor().max(0.0) as usize;
        let right = (center + support_x).ceil().min((src.width - 1) as f64) as usize;
        let mut weights = Vec::with_capacity(right - left + 1);
        let mut wsum = 0.0;
        for sx in left..=right {
            let w = lanczos3((sx as f64 - center) * filter_scale_x);
            weights.push(w);
            wsum += w;
        }
        let inv_wsum = if wsum.abs() > 1e-12 { 1.0 / wsum } else { 1.0 };

        for y in 0..src.height {
            let mut acc = [0.0f64; 4];
            for (i, sx) in (left..=right).enumerate() {
                let wt = weights[i] * inv_wsum;
                let off = (y * src.width + sx) * 4;
                let a = src.data[off + 3] as f64 / 255.0;
                acc[0] += src.data[off] as f64 * a * wt;
                acc[1] += src.data[off + 1] as f64 * a * wt;
                acc[2] += src.data[off + 2] as f64 * a * wt;
                acc[3] += a * wt;
            }
            let doff = (y * dst_w + dx) * 4;
            horiz[doff] = acc[0] as f32;
            horiz[doff + 1] = acc[1] as f32;
            horiz[doff + 2] = acc[2] as f32;
            horiz[doff + 3] = acc[3] as f32;
        }
    }

    // Vertical pass into final RGBA8 (dst_w x dst_h)
    let scale_y = src.height as f64 / dst_h as f64;
    let support_y = 3.0 * scale_y.max(1.0);
    let filter_scale_y = 1.0 / scale_y.max(1.0);
    let mut out = vec![0u8; dst_w * dst_h * 4];

    for dy in 0..dst_h {
        let center = (dy as f64 + 0.5) * scale_y - 0.5;
        let top = (center - support_y).floor().max(0.0) as usize;
        let bottom = (center + support_y).ceil().min((src.height - 1) as f64) as usize;
        let mut weights = Vec::with_capacity(bottom - top + 1);
        let mut wsum = 0.0;
        for sy in top..=bottom {
            let w = lanczos3((sy as f64 - center) * filter_scale_y);
            weights.push(w);
            wsum += w;
        }
        let inv_wsum = if wsum.abs() > 1e-12 { 1.0 / wsum } else { 1.0 };

        for dx in 0..dst_w {
            let mut acc = [0.0f64; 4];
            for (i, sy) in (top..=bottom).enumerate() {
                let wt = weights[i] * inv_wsum;
                let off = (sy * dst_w + dx) * 4;
                acc[0] += horiz[off] as f64 * wt;
                acc[1] += horiz[off + 1] as f64 * wt;
                acc[2] += horiz[off + 2] as f64 * wt;
                acc[3] += horiz[off + 3] as f64 * wt;
            }
            let a = acc[3].clamp(0.0, 1.0);
            let doff = (dy * dst_w + dx) * 4;
            if a > 1e-5 {
                out[doff] = (acc[0] / a).round().clamp(0.0, 255.0) as u8;
                out[doff + 1] = (acc[1] / a).round().clamp(0.0, 255.0) as u8;
                out[doff + 2] = (acc[2] / a).round().clamp(0.0, 255.0) as u8;
                out[doff + 3] = (a * 255.0).round().clamp(0.0, 255.0) as u8;
            }
        }
    }

    RgbaImage {
        width: dst_w,
        height: dst_h,
        data: out,
    }
}

/// Pure-Rust proportional bold sans-serif vector stroke glyph specification (ASCII 32..=126).
/// Coordinate grid: x in 0..=10, y in 0..=14 (cap height 1..=11, x-height 4..=11, descender 14).
struct GlyphSpec {
    advance: f64,
    strokes: &'static [&'static [(u8, u8)]],
}

fn glyph_for(ch: char) -> GlyphSpec {
    match ch {
        ' ' => GlyphSpec {
            advance: 4.5,
            strokes: &[],
        },
        '!' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 1), (2, 8)], &[(2, 11), (2, 11)]],
        },
        '"' => GlyphSpec {
            advance: 6.0,
            strokes: &[&[(2, 1), (2, 4)], &[(4, 1), (4, 4)]],
        },
        '#' => GlyphSpec {
            advance: 9.0,
            strokes: &[
                &[(3, 1), (2, 11)],
                &[(7, 1), (6, 11)],
                &[(1, 4), (8, 4)],
                &[(1, 8), (8, 8)],
            ],
        },
        '$' => GlyphSpec {
            advance: 8.5,
            strokes: &[
                &[(4, 0), (4, 12)],
                &[
                    (7, 3),
                    (6, 2),
                    (3, 2),
                    (1, 3),
                    (1, 5),
                    (3, 6),
                    (6, 7),
                    (7, 8),
                    (7, 10),
                    (5, 11),
                    (2, 11),
                    (1, 10),
                ],
            ],
        },
        '%' => GlyphSpec {
            advance: 10.0,
            strokes: &[
                &[(8, 1), (2, 11)],
                &[(2, 2), (3, 2), (3, 3), (2, 3), (2, 2)],
                &[(7, 9), (8, 9), (8, 10), (7, 10), (7, 9)],
            ],
        },
        '&' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[
                (8, 11),
                (2, 4),
                (2, 2),
                (4, 1),
                (6, 2),
                (6, 4),
                (2, 7),
                (1, 9),
                (2, 11),
                (5, 11),
                (8, 8),
            ]],
        },
        '\'' => GlyphSpec {
            advance: 3.5,
            strokes: &[&[(2, 1), (2, 4)]],
        },
        '(' => GlyphSpec {
            advance: 5.0,
            strokes: &[&[(4, 1), (2, 4), (2, 8), (4, 11)]],
        },
        ')' => GlyphSpec {
            advance: 5.0,
            strokes: &[&[(1, 1), (3, 4), (3, 8), (1, 11)]],
        },
        '*' => GlyphSpec {
            advance: 7.0,
            strokes: &[&[(3, 2), (3, 8)], &[(1, 3), (5, 7)], &[(5, 3), (1, 7)]],
        },
        '+' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[(4, 3), (4, 9)], &[(1, 6), (7, 6)]],
        },
        ',' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 10), (2, 11), (1, 13)]],
        },
        '-' => GlyphSpec {
            advance: 6.5,
            strokes: &[&[(1, 6), (5, 6)]],
        },
        '.' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 11), (2, 11)]],
        },
        '/' => GlyphSpec {
            advance: 6.5,
            strokes: &[&[(5, 1), (1, 11)]],
        },
        '0' => GlyphSpec {
            advance: 8.5,
            strokes: &[
                &[
                    (4, 1),
                    (6, 1),
                    (7, 3),
                    (7, 9),
                    (6, 11),
                    (4, 11),
                    (2, 11),
                    (1, 9),
                    (1, 3),
                    (2, 1),
                    (4, 1),
                ],
                &[(2, 9), (6, 3)],
            ],
        },
        '1' => GlyphSpec {
            advance: 7.0,
            strokes: &[&[(2, 3), (4, 1), (4, 11)], &[(2, 11), (6, 11)]],
        },
        '2' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(1, 3), (2, 1), (6, 1), (7, 3), (7, 5), (1, 11), (7, 11)]],
        },
        '3' => GlyphSpec {
            advance: 8.5,
            strokes: &[
                &[(1, 2), (3, 1), (6, 1), (7, 3), (7, 4), (5, 6), (3, 6)],
                &[(5, 6), (7, 7), (7, 9), (6, 11), (3, 11), (1, 10)],
            ],
        },
        '4' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(6, 11), (6, 1), (1, 8), (8, 8)]],
        },
        '5' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[
                (7, 1),
                (2, 1),
                (1, 5),
                (5, 5),
                (7, 6),
                (7, 9),
                (5, 11),
                (2, 11),
                (1, 10),
            ]],
        },
        '6' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[
                (6, 2),
                (5, 1),
                (3, 1),
                (1, 3),
                (1, 9),
                (3, 11),
                (5, 11),
                (7, 9),
                (7, 7),
                (5, 5),
                (3, 5),
                (1, 7),
            ]],
        },
        '7' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(1, 1), (7, 1), (3, 11)]],
        },
        '8' => GlyphSpec {
            advance: 8.5,
            strokes: &[
                &[
                    (3, 6),
                    (1, 4),
                    (1, 2),
                    (3, 1),
                    (5, 1),
                    (7, 2),
                    (7, 4),
                    (5, 6),
                    (3, 6),
                ],
                &[
                    (3, 6),
                    (1, 7),
                    (1, 10),
                    (3, 11),
                    (5, 11),
                    (7, 10),
                    (7, 7),
                    (5, 6),
                ],
            ],
        },
        '9' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[
                (2, 10),
                (3, 11),
                (5, 11),
                (7, 9),
                (7, 3),
                (5, 1),
                (3, 1),
                (1, 3),
                (1, 5),
                (3, 6),
                (5, 6),
                (7, 5),
            ]],
        },
        ':' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 5), (2, 5)], &[(2, 10), (2, 10)]],
        },
        ';' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 5), (2, 5)], &[(2, 10), (2, 11), (1, 13)]],
        },
        '<' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(6, 2), (1, 6), (6, 10)]],
        },
        '=' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[(1, 4), (7, 4)], &[(1, 8), (7, 8)]],
        },
        '>' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 2), (6, 6), (1, 10)]],
        },
        '?' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 3), (2, 1), (5, 1), (7, 3), (7, 5), (4, 7), (4, 8)],
                &[(4, 11), (4, 11)],
            ],
        },
        '@' => GlyphSpec {
            advance: 10.5,
            strokes: &[&[
                (7, 9),
                (5, 11),
                (2, 10),
                (1, 7),
                (1, 4),
                (3, 1),
                (6, 1),
                (9, 3),
                (9, 7),
                (7, 9),
                (6, 8),
                (6, 4),
                (4, 4),
                (3, 6),
                (4, 8),
                (6, 8),
            ]],
        },
        'A' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[(1, 11), (4, 1), (5, 1), (8, 11)], &[(2, 8), (7, 8)]],
        },
        'B' => GlyphSpec {
            advance: 9.0,
            strokes: &[
                &[(1, 11), (1, 1), (5, 1), (7, 2), (7, 4), (5, 6), (1, 6)],
                &[(5, 6), (7, 7), (7, 10), (5, 11), (1, 11)],
            ],
        },
        'C' => GlyphSpec {
            advance: 9.0,
            strokes: &[&[
                (7, 3),
                (5, 1),
                (3, 1),
                (1, 3),
                (1, 9),
                (3, 11),
                (5, 11),
                (7, 9),
            ]],
        },
        'D' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[(1, 11), (1, 1), (5, 1), (7, 3), (7, 9), (5, 11), (1, 11)]],
        },
        'E' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(7, 1), (1, 1), (1, 11), (7, 11)], &[(1, 6), (6, 6)]],
        },
        'F' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[(7, 1), (1, 1), (1, 11)], &[(1, 6), (6, 6)]],
        },
        'G' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[
                (7, 3),
                (5, 1),
                (3, 1),
                (1, 3),
                (1, 9),
                (3, 11),
                (6, 11),
                (7, 9),
                (7, 6),
                (4, 6),
            ]],
        },
        'H' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[(1, 1), (1, 11)], &[(7, 1), (7, 11)], &[(1, 6), (7, 6)]],
        },
        'I' => GlyphSpec {
            advance: 5.0,
            strokes: &[&[(2, 1), (2, 11)], &[(1, 1), (3, 1)], &[(1, 11), (3, 11)]],
        },
        'J' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(6, 1), (6, 9), (4, 11), (2, 11), (1, 9)]],
        },
        'K' => GlyphSpec {
            advance: 9.0,
            strokes: &[&[(1, 1), (1, 11)], &[(7, 1), (1, 7)], &[(3, 5), (7, 11)]],
        },
        'L' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[(1, 1), (1, 11), (7, 11)]],
        },
        'M' => GlyphSpec {
            advance: 11.0,
            strokes: &[&[(1, 11), (1, 1), (5, 7), (9, 1), (9, 11)]],
        },
        'N' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[(1, 11), (1, 1), (7, 11), (7, 1)]],
        },
        'O' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[
                (3, 1),
                (5, 1),
                (7, 3),
                (7, 9),
                (5, 11),
                (3, 11),
                (1, 9),
                (1, 3),
                (3, 1),
            ]],
        },
        'P' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(1, 11), (1, 1), (5, 1), (7, 2), (7, 5), (5, 6), (1, 6)]],
        },
        'Q' => GlyphSpec {
            advance: 9.5,
            strokes: &[
                &[
                    (3, 1),
                    (5, 1),
                    (7, 3),
                    (7, 9),
                    (5, 11),
                    (3, 11),
                    (1, 9),
                    (1, 3),
                    (3, 1),
                ],
                &[(5, 8), (8, 12)],
            ],
        },
        'R' => GlyphSpec {
            advance: 9.0,
            strokes: &[
                &[(1, 11), (1, 1), (5, 1), (7, 2), (7, 5), (5, 6), (1, 6)],
                &[(4, 6), (7, 11)],
            ],
        },
        'S' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[
                (7, 3),
                (5, 1),
                (3, 1),
                (1, 2),
                (1, 4),
                (3, 6),
                (5, 6),
                (7, 8),
                (7, 10),
                (5, 11),
                (3, 11),
                (1, 9),
            ]],
        },
        'T' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(1, 1), (7, 1)], &[(4, 1), (4, 11)]],
        },
        'U' => GlyphSpec {
            advance: 9.5,
            strokes: &[&[(1, 1), (1, 9), (3, 11), (5, 11), (7, 9), (7, 1)]],
        },
        'V' => GlyphSpec {
            advance: 9.0,
            strokes: &[&[(1, 1), (4, 11), (7, 1)]],
        },
        'W' => GlyphSpec {
            advance: 11.5,
            strokes: &[&[(1, 1), (3, 11), (5, 4), (7, 11), (9, 1)]],
        },
        'X' => GlyphSpec {
            advance: 9.0,
            strokes: &[&[(1, 1), (7, 11)], &[(7, 1), (1, 11)]],
        },
        'Y' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(1, 1), (4, 6), (7, 1)], &[(4, 6), (4, 11)]],
        },
        'Z' => GlyphSpec {
            advance: 8.5,
            strokes: &[&[(1, 1), (7, 1), (1, 11), (7, 11)]],
        },
        '[' => GlyphSpec {
            advance: 5.5,
            strokes: &[&[(4, 1), (2, 1), (2, 11), (4, 11)]],
        },
        '\\' => GlyphSpec {
            advance: 6.5,
            strokes: &[&[(1, 1), (5, 11)]],
        },
        ']' => GlyphSpec {
            advance: 5.5,
            strokes: &[&[(1, 1), (3, 1), (3, 11), (1, 11)]],
        },
        '^' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 5), (4, 1), (7, 5)]],
        },
        '_' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[(1, 12), (7, 12)]],
        },
        '`' => GlyphSpec {
            advance: 4.5,
            strokes: &[&[(1, 1), (3, 3)]],
        },
        'a' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 5), (3, 4), (5, 4), (6, 5), (6, 11)],
                &[(6, 7), (3, 7), (1, 8), (1, 10), (3, 11), (5, 11), (6, 10)],
            ],
        },
        'b' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 1), (1, 11)],
                &[
                    (1, 6),
                    (3, 4),
                    (5, 4),
                    (6, 6),
                    (6, 9),
                    (5, 11),
                    (3, 11),
                    (1, 9),
                ],
            ],
        },
        'c' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[
                (6, 5),
                (5, 4),
                (3, 4),
                (1, 6),
                (1, 9),
                (3, 11),
                (5, 11),
                (6, 10),
            ]],
        },
        'd' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(6, 1), (6, 11)],
                &[
                    (6, 6),
                    (4, 4),
                    (2, 4),
                    (1, 6),
                    (1, 9),
                    (2, 11),
                    (4, 11),
                    (6, 9),
                ],
            ],
        },
        'e' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[
                (1, 7),
                (6, 7),
                (6, 6),
                (5, 4),
                (2, 4),
                (1, 6),
                (1, 9),
                (2, 11),
                (5, 11),
                (6, 10),
            ]],
        },
        'f' => GlyphSpec {
            advance: 5.5,
            strokes: &[&[(5, 1), (3, 1), (2, 2), (2, 11)], &[(1, 5), (5, 5)]],
        },
        'g' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(6, 4), (6, 12), (4, 14), (2, 14), (1, 13)],
                &[
                    (6, 6),
                    (4, 4),
                    (2, 4),
                    (1, 6),
                    (1, 9),
                    (2, 11),
                    (4, 11),
                    (6, 9),
                ],
            ],
        },
        'h' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 1), (1, 11)],
                &[(1, 6), (3, 4), (5, 4), (6, 6), (6, 11)],
            ],
        },
        'i' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 4), (2, 11)], &[(2, 1), (2, 1)]],
        },
        'j' => GlyphSpec {
            advance: 4.5,
            strokes: &[&[(3, 4), (3, 12), (2, 14), (1, 14)], &[(3, 1), (3, 1)]],
        },
        'k' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 1), (1, 11)], &[(6, 4), (1, 8)], &[(3, 7), (6, 11)]],
        },
        'l' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 1), (2, 10), (3, 11)]],
        },
        'm' => GlyphSpec {
            advance: 11.0,
            strokes: &[
                &[(1, 4), (1, 11)],
                &[(1, 6), (3, 4), (4, 4), (5, 6), (5, 11)],
                &[(5, 6), (7, 4), (8, 4), (9, 6), (9, 11)],
            ],
        },
        'n' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 4), (1, 11)],
                &[(1, 6), (3, 4), (5, 4), (6, 6), (6, 11)],
            ],
        },
        'o' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[
                (3, 4),
                (4, 4),
                (6, 6),
                (6, 9),
                (4, 11),
                (3, 11),
                (1, 9),
                (1, 6),
                (3, 4),
            ]],
        },
        'p' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 4), (1, 14)],
                &[
                    (1, 6),
                    (3, 4),
                    (5, 4),
                    (6, 6),
                    (6, 9),
                    (5, 11),
                    (3, 11),
                    (1, 9),
                ],
            ],
        },
        'q' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(6, 4), (6, 14)],
                &[
                    (6, 6),
                    (4, 4),
                    (2, 4),
                    (1, 6),
                    (1, 9),
                    (2, 11),
                    (4, 11),
                    (6, 9),
                ],
            ],
        },
        'r' => GlyphSpec {
            advance: 6.0,
            strokes: &[&[(1, 4), (1, 11)], &[(1, 6), (3, 4), (5, 4)]],
        },
        's' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[
                (6, 5),
                (5, 4),
                (2, 4),
                (1, 5),
                (1, 6),
                (3, 7),
                (5, 8),
                (6, 9),
                (6, 10),
                (5, 11),
                (2, 11),
                (1, 10),
            ]],
        },
        't' => GlyphSpec {
            advance: 5.5,
            strokes: &[&[(2, 2), (2, 10), (3, 11), (5, 11)], &[(1, 5), (5, 5)]],
        },
        'u' => GlyphSpec {
            advance: 8.0,
            strokes: &[
                &[(1, 4), (1, 9), (2, 11), (4, 11), (6, 9)],
                &[(6, 4), (6, 11)],
            ],
        },
        'v' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 4), (3, 11), (6, 4)]],
        },
        'w' => GlyphSpec {
            advance: 10.5,
            strokes: &[&[(1, 4), (3, 11), (5, 6), (7, 11), (9, 4)]],
        },
        'x' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 4), (6, 11)], &[(6, 4), (1, 11)]],
        },
        'y' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 4), (3, 11)], &[(6, 4), (2, 14), (1, 14)]],
        },
        'z' => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 4), (6, 4), (1, 11), (6, 11)]],
        },
        '{' => GlyphSpec {
            advance: 5.5,
            strokes: &[&[(4, 1), (3, 2), (3, 5), (1, 6), (3, 7), (3, 10), (4, 11)]],
        },
        '|' => GlyphSpec {
            advance: 4.0,
            strokes: &[&[(2, 1), (2, 12)]],
        },
        '}' => GlyphSpec {
            advance: 5.5,
            strokes: &[&[(1, 1), (2, 2), (2, 5), (4, 6), (2, 7), (2, 10), (1, 11)]],
        },
        '~' => GlyphSpec {
            advance: 8.0,
            strokes: &[&[(1, 7), (2, 5), (4, 5), (5, 7), (7, 7), (8, 5)]],
        },
        _ => GlyphSpec {
            advance: 7.5,
            strokes: &[&[(1, 2), (6, 2), (6, 10), (1, 10), (1, 2)]],
        },
    }
}

#[inline]
fn point_to_segment_dist(px: f64, py: f64, ax: f64, ay: f64, bx: f64, by: f64) -> f64 {
    let dx = bx - ax;
    let dy = by - ay;
    let len_sq = dx * dx + dy * dy;
    if len_sq < 1e-12 {
        return (px - ax).hypot(py - ay);
    }
    let t = (((px - ax) * dx + (py - ay) * dy) / len_sq).clamp(0.0, 1.0);
    let cx = ax + t * dx;
    let cy = ay + t * dy;
    (px - cx).hypot(py - cy)
}

#[allow(clippy::too_many_arguments)]
fn draw_text_rgb(
    rgb: &mut [u8],
    img_w: usize,
    img_h: usize,
    x0: f64,
    y0: f64,
    text: &str,
    size_px: f64,
    stroke_ratio: f64,
    color: [u8; 4],
) {
    let scale = size_px / 11.5;
    let radius = (size_px * stroke_ratio).max(0.9);
    let mut cursor_x = x0;

    for ch in text.chars() {
        let g = glyph_for(ch);
        if !g.strokes.is_empty() {
            // Collect scaled segments for this glyph.
            let mut segs: Vec<(f64, f64, f64, f64)> = Vec::new();
            let mut min_x = f64::INFINITY;
            let mut max_x = f64::NEG_INFINITY;
            let mut min_y = f64::INFINITY;
            let mut max_y = f64::NEG_INFINITY;
            for poly in g.strokes {
                if poly.len() == 1 {
                    let sx = cursor_x + poly[0].0 as f64 * scale;
                    let sy = y0 + poly[0].1 as f64 * scale;
                    segs.push((sx, sy, sx, sy));
                    min_x = min_x.min(sx);
                    max_x = max_x.max(sx);
                    min_y = min_y.min(sy);
                    max_y = max_y.max(sy);
                } else {
                    for win in poly.windows(2) {
                        let ax = cursor_x + win[0].0 as f64 * scale;
                        let ay = y0 + win[0].1 as f64 * scale;
                        let bx = cursor_x + win[1].0 as f64 * scale;
                        let by = y0 + win[1].1 as f64 * scale;
                        segs.push((ax, ay, bx, by));
                        min_x = min_x.min(ax).min(bx);
                        max_x = max_x.max(ax).max(bx);
                        min_y = min_y.min(ay).min(by);
                        max_y = max_y.max(ay).max(by);
                    }
                }
            }
            let pad = radius + 1.5;
            let ix0 = (min_x - pad).floor().max(0.0) as usize;
            let iy0 = (min_y - pad).floor().max(0.0) as usize;
            let ix1 = (max_x + pad).ceil().min((img_w - 1) as f64) as usize;
            let iy1 = (max_y + pad).ceil().min((img_h - 1) as f64) as usize;

            for py in iy0..=iy1 {
                let fy = py as f64 + 0.5;
                for px in ix0..=ix1 {
                    let fx = px as f64 + 0.5;
                    let mut dmin = f64::INFINITY;
                    for &(ax, ay, bx, by) in &segs {
                        let d = point_to_segment_dist(fx, fy, ax, ay, bx, by);
                        if d < dmin {
                            dmin = d;
                        }
                    }
                    let cov = (radius + 0.5 - dmin).clamp(0.0, 1.0);
                    if cov > 0.0 {
                        let sa = (color[3] as f64 * cov).round().clamp(0.0, 255.0) as u8;
                        let off = (py * img_w + px) * 3;
                        blend_over_rgb(&mut rgb[off..off + 3], color[0], color[1], color[2], sa);
                    }
                }
            }
        }
        cursor_x += g.advance * scale;
    }
}

fn encode_bmp_24(width: usize, height: usize, rgb: &[u8]) -> Vec<u8> {
    let row_bytes = width * 3;
    let stride = (row_bytes + 3) & !3;
    let pixel_data_size = stride * height;
    let file_size = 54 + pixel_data_size;
    let mut out = Vec::with_capacity(file_size);

    // BITMAPFILEHEADER (14 bytes)
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&(file_size as u32).to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&54u32.to_le_bytes());

    // BITMAPINFOHEADER (40 bytes)
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(width as i32).to_le_bytes());
    out.extend_from_slice(&(height as i32).to_le_bytes()); // positive = bottom-up
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // BI_RGB
    out.extend_from_slice(&(pixel_data_size as u32).to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&2835i32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());

    let pad = stride - row_bytes;
    for y in (0..height).rev() {
        let row = &rgb[y * row_bytes..(y + 1) * row_bytes];
        for px in row.chunks_exact(3) {
            out.push(px[2]); // B
            out.push(px[1]); // G
            out.push(px[0]); // R
        }
        out.extend(std::iter::repeat_n(0u8, pad));
    }
    out
}

pub fn render_band_bmp(app_name: &str, version: &str, logo_path: Option<&Path>) -> Vec<u8> {
    let (w, band_h, total_h) = band_geometry();
    let mut rgb = vec![0u8; w * total_h * 3];

    // 1. Purple vertical gradient across 0..band_h
    let denom = (band_h.saturating_sub(1)).max(1) as f64;
    for y in 0..band_h {
        let t = y as f64 / denom;
        let r = round_py(BAND_TOP[0] as f64 + (BAND_BOTTOM[0] as f64 - BAND_TOP[0] as f64) * t)
            .clamp(0, 255) as u8;
        let g = round_py(BAND_TOP[1] as f64 + (BAND_BOTTOM[1] as f64 - BAND_TOP[1] as f64) * t)
            .clamp(0, 255) as u8;
        let b = round_py(BAND_TOP[2] as f64 + (BAND_BOTTOM[2] as f64 - BAND_TOP[2] as f64) * t)
            .clamp(0, 255) as u8;
        for x in 0..w {
            let off = (y * w + x) * 3;
            rgb[off] = r;
            rgb[off + 1] = g;
            rgb[off + 2] = b;
        }
    }

    // 2. 4px hairline across band_h..total_h
    for y in band_h..total_h {
        for x in 0..w {
            let off = (y * w + x) * 3;
            rgb[off] = BAND_LINE[0];
            rgb[off + 1] = BAND_LINE[1];
            rgb[off + 2] = BAND_LINE[2];
        }
    }

    // 3. Logo cutout + translucent white halo disc + composite
    let lx0 = round_py(LOGO_DU.0 / PAGE_DU_W * PAGE_PX_W as f64);
    let ly0 = round_py(LOGO_DU.1 / PAGE_DU_H * PAGE_PX_H as f64);
    let lx1 = round_py(LOGO_DU.2 / PAGE_DU_W * PAGE_PX_W as f64);
    let ly1 = round_py(LOGO_DU.3 / PAGE_DU_H * PAGE_PX_H as f64);
    let logo_side = (lx1 - lx0).min(ly1 - ly0).max(1);

    if let Some(lp) = logo_path {
        if lp.is_file() {
            if let Some(src) = decode_png_rgba(lp) {
                let cut = cut_out_background(&src);
                let logo = resize_lanczos3(&cut, logo_side as usize, logo_side as usize);
                let cx = lx0 + logo_side / 2;
                let cy = ly0 + logo_side / 2;
                let radius = round_py(logo_side as f64 * 0.68) as f64;

                let dy0 = ((cy as f64 - radius - 1.0).floor().max(0.0)) as usize;
                let dy1 = ((cy as f64 + radius + 1.0).ceil().min((total_h - 1) as f64)) as usize;
                let dx0 = ((cx as f64 - radius - 1.0).floor().max(0.0)) as usize;
                let dx1 = ((cx as f64 + radius + 1.0).ceil().min((w - 1) as f64)) as usize;
                for y in dy0..=dy1 {
                    for x in dx0..=dx1 {
                        let d = (x as f64 - cx as f64).hypot(y as f64 - cy as f64);
                        let cov = (radius + 0.5 - d).clamp(0.0, 1.0);
                        if cov > 0.0 {
                            let sa = (46.0 * cov).round().clamp(0.0, 255.0) as u8;
                            let off = (y * w + x) * 3;
                            blend_over_rgb(&mut rgb[off..off + 3], 255, 255, 255, sa);
                        }
                    }
                }

                let paste_y = cy - logo_side / 2;
                for ly in 0..logo.height {
                    let dst_y = paste_y + ly as i32;
                    if dst_y < 0 || dst_y >= total_h as i32 {
                        continue;
                    }
                    for lx in 0..logo.width {
                        let dst_x = lx0 + lx as i32;
                        if dst_x < 0 || dst_x >= w as i32 {
                            continue;
                        }
                        let soff = (ly * logo.width + lx) * 4;
                        let sa = logo.data[soff + 3];
                        if sa > 0 {
                            let doff = (dst_y as usize * w + dst_x as usize) * 3;
                            blend_over_rgb(
                                &mut rgb[doff..doff + 3],
                                logo.data[soff],
                                logo.data[soff + 1],
                                logo.data[soff + 2],
                                sa,
                            );
                        }
                    }
                }
            }
        }
    }

    // 4. Baked product name + version text
    let name_x = round_py(NAME_X_DU / PAGE_DU_W * PAGE_PX_W as f64) as f64;
    let name_size = round_py(band_h as f64 * 0.34) as f64;
    let ver_size = round_py(band_h as f64 * 0.20) as f64;
    let name_h = name_size;
    let ver_h = ver_size;
    let total_text_h = name_h + 6.0 + ver_h;
    let top =
        ((band_h as f64 - total_text_h) / 2.0).floor() + round_py(band_h as f64 * 0.04) as f64;

    draw_text_rgb(
        &mut rgb,
        w,
        total_h,
        name_x,
        top,
        app_name,
        name_size,
        0.085,
        [255, 255, 255, 255],
    );
    let ver_text = format!("v{version}");
    draw_text_rgb(
        &mut rgb,
        w,
        total_h,
        name_x + 2.0,
        top + name_h + 6.0,
        &ver_text,
        ver_size,
        0.075,
        [255, 255, 255, 191],
    );

    encode_bmp_24(w, total_h, &rgb)
}

pub fn op_render(payload: &Value) -> OpsResult<Value> {
    let out_dir = payload
        .get("out_dir")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing out_dir"))?;
    let app_name = payload
        .get("app_name")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing app_name"))?;
    let version = payload
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| OpsError::value_error("missing version"))?;
    let logo_path = payload
        .get("logo_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(Path::new);

    let out_path = Path::new(out_dir);
    fs::create_dir_all(out_path)
        .map_err(|e| OpsError::os_error(format!("failed to create out_dir {out_dir}: {e}")))?;

    let bmp_bytes = render_band_bmp(app_name, version, logo_path);
    let mut pages = Map::new();
    for page in PAGES {
        let file_path = out_path.join(format!("{page}.bmp"));
        fs::write(&file_path, &bmp_bytes).map_err(|e| {
            OpsError::os_error(format!("failed to write {}: {e}", file_path.display()))
        })?;
        pages.insert(
            page.to_owned(),
            Value::String(file_path.to_string_lossy().into_owned()),
        );
    }
    Ok(json!(pages))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_valid_24bit_bmp_at_contract_geometry() {
        let bmp_a = render_band_bmp("Tofu", "0.16.0", None);
        let bmp_b = render_band_bmp("Tofu Nightly", "0.16.0", None);
        assert_eq!(&bmp_a[0..2], b"BM");
        let w = i32::from_le_bytes(bmp_a[18..22].try_into().unwrap());
        let h = i32::from_le_bytes(bmp_a[22..26].try_into().unwrap());
        let bpp = u16::from_le_bytes(bmp_a[28..30].try_into().unwrap());
        assert_eq!((w, h, bpp), (798, 127, 24));
        assert_ne!(bmp_a, bmp_b);

        // Check purple gradient pixel at (0.7*w, 0.4*h)
        let stride = (798 * 3 + 3) & !3;
        let px = (798.0 * 0.7) as usize;
        let py = (127.0 * 0.4) as usize;
        let bmp_row = 127 - 1 - py;
        let off = 54 + bmp_row * stride + px * 3;
        let (b, g, r) = (bmp_a[off], bmp_a[off + 1], bmp_a[off + 2]);
        assert!(b > 150 && r > 70 && g < 130, "got ({r}, {g}, {b})");

        // Check hairline near bottom (y = 125 -> bmp_row = 1)
        let h_off = 54 + stride + (798 / 2) * 3;
        assert_eq!(
            (bmp_a[h_off + 2], bmp_a[h_off + 1], bmp_a[h_off]),
            (0xe6, 0xe1, 0xf7)
        );
    }
}
