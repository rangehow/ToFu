//! Vector / TrueType CJK+Latin typography overlay renderer for Cinema Director
//! and Narrated Slide Videos.
//!
//! Replaces ASCII-only 5×7 bitmap blocks with crisp TrueType/OpenType/HarfBuzz
//! rendering (full Chinese/Japanese/Korean + Latin shaping, curved SVG `<textPath>`
//! titles, broadcast frosted lower-thirds, high-contrast subtitle pills, and clean
//! credit watermarks) rasterized once per unique text layer into RGBA PNGs and
//! alpha-composited onto video frames in pure Rust.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, BufReader, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::cutlist::{CreditWatermarkSpec, CurvedTitleSpec, LowerThirdSpec};
use super::image_ops::RgbF32;
use super::RAW_VIDEO_CAPTURE_MAX_BYTES;
use crate::common::html_escape;
use crate::motion::subtitle::wrap_line_fallback;

/// Caller-supplied batch HTML->PNG rasterizer (`(html, width, height, omit_background)`).
pub type HtmlBatchRasterizer<'a> =
    &'a dyn Fn(&[(String, u32, u32, bool)]) -> io::Result<Vec<Vec<u8>>>;

const CJK_LATIN_FONT_STACK: &str =
    "'Noto Sans CJK SC', 'Noto Sans SC', 'MiSans', 'PingFang SC', 'Hiragino Sans GB', 'Microsoft YaHei', 'Inter', 'Helvetica Neue', Arial, sans-serif";

/// Decoded RGBA8 bitmap layer ready for fast pure-Rust alpha compositing onto `RgbF32`.
#[derive(Clone, Debug)]
pub struct RgbaLayer {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
}

impl RgbaLayer {
    pub fn from_png_bytes(bytes: &[u8]) -> io::Result<Self> {
        let rgba = image::load_from_memory(bytes)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid PNG layer: {e}"),
                )
            })?
            .into_rgba8();
        Ok(Self {
            width: rgba.width() as usize,
            height: rgba.height() as usize,
            data: rgba.into_raw(),
        })
    }

    /// The compositor knows the canvas size for the lifetime of a cutlist.
    /// Keep one contiguous span per painted row, including faint antialiased
    /// edges and any transparent gaps between glyphs.
    pub(super) fn prepare(self, width: usize, height: usize) -> PreparedLayer {
        if self.width != width || self.height != height || width == 0 {
            return PreparedLayer::Full(self);
        }
        let mut spans = Vec::new();
        let mut bytes = 0;
        for (y, row) in self.data.chunks_exact(width * 4).enumerate() {
            let Some(left) = row.chunks_exact(4).position(|px| px[3] != 0) else {
                continue;
            };
            let right = row
                .chunks_exact(4)
                .rposition(|px| px[3] != 0)
                .unwrap_or(left);
            let span = y * width + left..y * width + right + 1;
            bytes += span.len() * 4;
            spans.push(span);
        }
        // Dense overlays can cost more to index than to keep intact.
        let spans = spans.into_boxed_slice();
        if bytes + std::mem::size_of_val(&*spans) >= self.data.len() {
            return PreparedLayer::Full(self);
        }
        let mut rgba = Vec::with_capacity(bytes);
        for span in &spans {
            rgba.extend_from_slice(&self.data[span.start * 4..span.end * 4]);
        }
        PreparedLayer::Rows { spans, rgba }
    }

    /// Composite this RGBA layer over `dst` with global `opacity` (`0.0..=1.0`).
    /// Scales cleanly if layer dimensions differ from `dst`.
    pub fn composite_onto(&self, dst: &mut RgbF32, opacity: f32) {
        let op = opacity.clamp(0.0, 1.0);
        if op <= 1e-4 || self.width == 0 || self.height == 0 || dst.width == 0 || dst.height == 0 {
            return;
        }
        if self.width == dst.width && self.height == dst.height {
            composite_rgba(&mut dst.data, &self.data, op);
            return;
        }
        let sx_ratio = self.width as f32 / dst.width as f32;
        let sy_ratio = self.height as f32 / dst.height as f32;
        for y in 0..dst.height {
            let sy = ((y as f32 * sy_ratio) as usize).min(self.height - 1);
            for x in 0..dst.width {
                let sx = ((x as f32 * sx_ratio) as usize).min(self.width - 1);
                let si = (sy * self.width + sx) * 4;
                let a = (self.data[si + 3] as f32 / 255.0) * op;
                if a <= 1e-4 {
                    continue;
                }
                let inv = 1.0 - a;
                let sr = self.data[si] as f32 / 255.0;
                let sg = self.data[si + 1] as f32 / 255.0;
                let sb = self.data[si + 2] as f32 / 255.0;
                let di = (y * dst.width + x) * 3;
                dst.data[di] = dst.data[di] * inv + sr * a;
                dst.data[di + 1] = dst.data[di + 1] * inv + sg * a;
                dst.data[di + 2] = dst.data[di + 2] * inv + sb * a;
            }
        }
    }
}

pub(super) enum PreparedLayer {
    Full(RgbaLayer),
    /// Linear pixel ranges in the canvas and their concatenated RGBA bytes.
    Rows {
        spans: Box<[Range<usize>]>,
        rgba: Vec<u8>,
    },
}

impl PreparedLayer {
    pub(super) fn composite_onto(&self, dst: &mut RgbF32, opacity: f32) {
        match self {
            Self::Full(layer) => layer.composite_onto(dst, opacity),
            Self::Rows { spans, rgba } => {
                let op = opacity.clamp(0.0, 1.0);
                if op <= 1e-4 {
                    return;
                }
                let dst_pixels = dst.width.saturating_mul(dst.height);
                debug_assert_eq!(
                    dst.data.len(),
                    dst_pixels.saturating_mul(3),
                    "PreparedLayer destination buffer length must match width * height * 3"
                );
                let mut src = rgba.as_slice();
                for span in spans {
                    debug_assert!(
                        span.start <= span.end && span.end <= dst_pixels,
                        "PreparedLayer span {:?} exceeds destination dimensions ({}x{})",
                        span,
                        dst.width,
                        dst.height
                    );
                    let (Some(dst_start), Some(dst_end), Some(src_bytes)) = (
                        span.start.checked_mul(3),
                        span.end.checked_mul(3),
                        span.len().checked_mul(4),
                    ) else {
                        break;
                    };
                    if src_bytes > src.len() {
                        break;
                    }
                    let Some(dst_row) = dst.data.get_mut(dst_start..dst_end) else {
                        break;
                    };
                    let (row, rest) = src.split_at(src_bytes);
                    composite_rgba(dst_row, row, op);
                    src = rest;
                }
            }
        }
    }
}

fn composite_rgba(dst: &mut [f32], src: &[u8], opacity: f32) {
    for (rgb, rgba) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
        let a = (rgba[3] as f32 / 255.0) * opacity;
        if a <= 1e-4 {
            continue;
        }
        let inv = 1.0 - a;
        for c in 0..3 {
            rgb[c] = rgb[c] * inv + (rgba[c] as f32 / 255.0) * a;
        }
    }
}

fn rgb_f32_to_css(rgb: [f32; 3]) -> String {
    let r = (rgb[0].clamp(0.0, 1.0) * 255.0).round() as u8;
    let g = (rgb[1].clamp(0.0, 1.0) * 255.0).round() as u8;
    let b = (rgb[2].clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("rgb({r},{g},{b})")
}

/// Build an SVG `<textPath>` curved title document matching the exact clamped
/// screen anchor parabola `arc_y(x)` with CJK+Latin TrueType shaping and soft drop shadow.
pub fn build_curved_title_html(
    width: usize,
    height: usize,
    spec: &CurvedTitleSpec,
    arc_y: &dyn Fn(f64) -> f64,
) -> String {
    let max_slope = spec.max_tilt_slope.clamp(0.0, 0.5) as f64;
    let x_pad = (width as f64 * 0.08).round() as usize;
    let x_start = x_pad.min(width.saturating_sub(2));
    let x_end = width.saturating_sub(x_pad).max(x_start + 1);
    let mid_col = width / 2;

    let mut curve_y = vec![height as f64 * 0.5; width];
    let clamped_mid = mid_col.clamp(x_start, x_end - 1);
    curve_y[clamped_mid] = arc_y(clamped_mid as f64);
    for x in (clamped_mid + 1)..x_end {
        let raw_dy = arc_y(x as f64) - arc_y((x - 1) as f64);
        curve_y[x] = curve_y[x - 1] + raw_dy.clamp(-max_slope, max_slope);
    }
    for x in (x_start..clamped_mid).rev() {
        let raw_dy = arc_y(x as f64) - arc_y((x + 1) as f64);
        curve_y[x] = curve_y[x + 1] + raw_dy.clamp(-max_slope, max_slope);
    }

    let step = ((x_end - x_start) / 36).max(1);
    let mut path_d = String::new();
    let mut x = x_start;
    let mut first = true;
    loop {
        let px = x.min(x_end - 1);
        let py = (curve_y[px] + spec.y_offset_px as f64).clamp(24.0, (height as f64) - 24.0);
        if first {
            path_d.push_str(&format!("M {px:.1} {py:.1}"));
            first = false;
        } else {
            path_d.push_str(&format!(" L {px:.1} {py:.1}"));
        }
        if px >= x_end - 1 {
            break;
        }
        x = (x + step).min(x_end - 1);
    }

    let font_px = ((spec.scale.max(2) as f64) * 9.5).clamp(26.0, 128.0);
    let fill = rgb_f32_to_css(spec.color_rgb);
    let shadow_a = spec.shadow_alpha.clamp(0.0, 1.0);
    let safe_text = html_escape(spec.text.trim(), true);

    format!(
        r##"<!doctype html><html><head><meta charset="utf-8"><style>
*{{margin:0;padding:0;box-sizing:border-box}}
html,body{{width:{width}px;height:{height}px;background:transparent;overflow:hidden;}}
</style></head><body>
<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" viewBox="0 0 {width} {height}">
  <defs>
    <path id="tofuTitleArc" d="{path_d}" fill="none"/>
    <filter id="tofuTitleShadow" x="-15%" y="-25%" width="130%" height="160%">
      <feDropShadow dx="0" dy="4" stdDeviation="6" flood-color="rgba(0,0,0,{shadow_a:.2})"/>
    </filter>
  </defs>
  <text fill="{fill}" font-family="{CJK_LATIN_FONT_STACK}" font-size="{font_px:.1}px" font-weight="700" letter-spacing="0.04em" filter="url(#tofuTitleShadow)">
    <textPath href="#tofuTitleArc" startOffset="50%" text-anchor="middle">{safe_text}</textPath>
  </text>
</svg>
</body></html>"##
    )
}

/// Build a broadcast-grade frosted lower-third title card with theme accent bar
/// and CJK+Latin TrueType typography.
pub fn build_lower_third_html(width: usize, height: usize, spec: &LowerThirdSpec) -> String {
    let title = html_escape(spec.title.trim(), true);
    let subtitle_html = spec
        .subtitle
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| format!(r#"<div class="lt-sub">{}</div>"#, html_escape(s, true)))
        .unwrap_or_default();
    let accent = spec
        .accent_hex
        .as_deref()
        .filter(|s| s.starts_with('#') && s.len() <= 9)
        .unwrap_or("#38BDF8");
    let scale = (height as f64 / 720.0).clamp(0.75, 2.0);
    let pad_x = (width as f64 * 0.045).round();
    let pad_b = (height as f64 * 0.14).round();
    let title_px = (24.0 * scale).round();
    let sub_px = (15.0 * scale).round();

    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>
*{{margin:0;padding:0;box-sizing:border-box}}
html,body{{width:100%;height:100%;background:transparent;overflow:hidden;position:relative;font-family:{CJK_LATIN_FONT_STACK};}}
.lt-card{{
  position:absolute;left:{pad_x}px;bottom:{pad_b}px;max-width:66%;
  display:flex;align-items:stretch;gap:14px;
  padding:{py:.0}px {px:.0}px;border-radius:12px;
  background:rgba(11,18,32,0.82);border:1px solid rgba(255,255,255,0.14);
  box-shadow:0 10px 28px rgba(0,0,0,0.34);
}}
.lt-bar{{width:5px;border-radius:999px;background:{accent};flex-shrink:0;}}
.lt-copy{{display:flex;flex-direction:column;gap:4px;min-width:0;}}
.lt-title{{color:#F8FAFC;font-size:{title_px}px;font-weight:700;line-height:1.25;letter-spacing:0.01em;}}
.lt-sub{{color:#CBD5E1;font-size:{sub_px}px;font-weight:500;line-height:1.35;}}
</style></head><body>
<div class="lt-card"><div class="lt-bar"></div><div class="lt-copy"><div class="lt-title">{title}</div>{subtitle_html}</div></div>
</body></html>"#,
        py = 12.0 * scale,
        px = 18.0 * scale,
    )
}

/// Build a broadcast-grade CJK+Latin subtitle bar rendered into a transparent overlay PNG.
pub fn build_subtitle_cue_html(width: usize, height: usize, text: &str) -> String {
    let scale = (height as f64 / 720.0).clamp(0.75, 2.0);
    let font_px = (26.0 * scale).round() as i64;
    let usable_px = (width as f64) * 0.82;
    let wrapped = wrap_line_fallback(text.trim(), font_px, usable_px);
    let lines_html = wrapped
        .iter()
        .map(|line| html_escape(line, true))
        .collect::<Vec<_>>()
        .join("<br/>");
    let bottom_px = (height as f64 * 0.042).round();
    let pad_y = (9.0 * scale).round();
    let pad_x = (20.0 * scale).round();

    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>
*{{margin:0;padding:0;box-sizing:border-box}}
html,body{{width:100%;height:100%;background:transparent;overflow:hidden;position:relative;font-family:{CJK_LATIN_FONT_STACK};}}
.sub-wrap{{
  position:absolute;left:6%;right:6%;bottom:{bottom_px}px;
  display:flex;justify-content:center;align-items:flex-end;
}}
.sub-pill{{
  display:inline-block;max-width:100%;text-align:center;
  padding:{pad_y}px {pad_x}px;border-radius:10px;
  background:rgba(10,15,28,0.82);border:1px solid rgba(255,255,255,0.12);
  color:#FFFFFF;font-size:{font_px}px;font-weight:600;line-height:1.42;
  text-shadow:0 2px 6px rgba(0,0,0,0.65);
  box-shadow:0 6px 20px rgba(0,0,0,0.32);
}}
</style></head><body>
<div class="sub-wrap"><div class="sub-pill">{lines_html}</div></div>
</body></html>"#
    )
}

/// Build a crisp TrueType credit watermark overlay in the bottom-right safe area.
pub fn build_credit_watermark_html(
    _width: usize,
    _height: usize,
    spec: &CreditWatermarkSpec,
) -> String {
    let font_px = ((spec.scale.max(1) as f64) * 8.0).clamp(13.0, 32.0);
    let text = html_escape(spec.text.trim(), true);
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>
*{{margin:0;padding:0;box-sizing:border-box}}
html,body{{width:100%;height:100%;background:transparent;overflow:hidden;position:relative;font-family:{CJK_LATIN_FONT_STACK};}}
.wm{{
  position:absolute;right:24px;bottom:18px;
  color:rgba(244,242,236,0.92);font-size:{font_px:.1}px;font-weight:600;
  letter-spacing:0.04em;text-shadow:0 2px 6px rgba(0,0,0,0.55);
}}
</style></head><body><div class="wm">{text}</div></body></html>"#
    )
}

/// Discover an installed headless Chromium binary for vector typography & slide frame
/// rasterization when no caller-injected `tofu-browser` rasterizer is provided.
pub fn find_headless_chromium() -> Option<PathBuf> {
    for env_key in ["TOFU_CHROMIUM_PATH", "HYPERFRAMES_BROWSER_PATH"] {
        if let Ok(raw) = std::env::var(env_key) {
            let p = PathBuf::from(raw.trim());
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let mut cache_roots = Vec::new();
    if let Ok(pw) = std::env::var("PLAYWRIGHT_BROWSERS_PATH") {
        let t = pw.trim();
        if !t.is_empty() && t != "0" {
            cache_roots.push(PathBuf::from(t));
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        cache_roots.push(PathBuf::from(home).join(".cache/ms-playwright"));
    }
    for root in cache_roots {
        if let Ok(rd) = std::fs::read_dir(&root) {
            let mut dirs: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|x| x.path())).collect();
            dirs.sort_unstable();
            for dir in dirs.into_iter().rev() {
                let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let cands: &[&str] = if name.starts_with("chromium_headless_shell-") {
                    &[
                        "chrome-headless-shell-linux64/chrome-headless-shell",
                        "chrome-linux/headless_shell",
                    ]
                } else if name.starts_with("chromium-") {
                    &["chrome-linux/chrome"]
                } else {
                    continue;
                };
                for rel in cands {
                    let full = dir.join(rel);
                    if full.is_file() {
                        return Some(full);
                    }
                }
            }
        }
    }
    for bin in [
        "chrome-headless-shell",
        "chromium",
        "chromium-browser",
        "google-chrome",
    ] {
        if let Some(p) = super::resolve_binary(None, "", bin) {
            return Some(p);
        }
    }
    ["/usr/local/bin/chrome-headless-shell", "/opt/chrome/chrome"]
        .iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

const PROFILE_DIR_RANDOM_BYTES: usize = 16;
const PROFILE_DIR_MAX_ATTEMPTS: usize = 64;
/// Matches `super::REAP_GRACE` (`tofu_core_rs::engine::tools::command::REAP_GRACE_MS`, 200 ms),
/// which is private in `cinema/mod.rs`.
const CDP_REAP_GRACE: Duration = Duration::from_millis(200);
/// Matches `super::POLL_INTERVAL` (`tofu_core_rs::engine::tools::command::COMMAND_POLL_MS`, 10 ms),
/// which is private in `cinema/mod.rs`.
const CDP_POLL_INTERVAL: Duration = Duration::from_millis(10);

struct CdpProfileDir {
    path: PathBuf,
}

impl CdpProfileDir {
    fn create() -> io::Result<Self> {
        Self::create_in(&std::env::temp_dir())
    }

    fn create_in(base: &Path) -> io::Result<Self> {
        let mut next = || {
            let mut entropy = [0u8; PROFILE_DIR_RANDOM_BYTES];
            std::fs::File::open("/dev/urandom")?.read_exact(&mut entropy)?;
            Ok(format!("tofu-media-cdp-{}", hex::encode(entropy)))
        };
        Self::create_with_names(base, &mut next)
    }

    fn create_with_names(
        base: &Path,
        next_name: &mut impl FnMut() -> io::Result<String>,
    ) -> io::Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..PROFILE_DIR_MAX_ATTEMPTS {
            let path = base.join(next_name()?);
            match builder.create(&path) {
                Ok(()) => {
                    let guard = Self { path };
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        std::fs::set_permissions(
                            &guard.path,
                            std::fs::Permissions::from_mode(0o700),
                        )?;
                    }
                    return Ok(guard);
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "failed to create unique CDP profile directory after {PROFILE_DIR_MAX_ATTEMPTS} attempts"
            ),
        ))
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for CdpProfileDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn reap_child_bounded(child: &mut Child, context: &str) {
    let deadline = Instant::now() + CDP_REAP_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    eprintln!(
                        "tofu-media-studio {context}: child pid={} did not exit within {}ms after kill; leaving unreaped",
                        child.id(),
                        CDP_REAP_GRACE.as_millis()
                    );
                    return;
                }
                thread::sleep(remaining.min(CDP_POLL_INTERVAL));
            }
        }
    }
}

struct CdpChildGuard {
    child: Child,
    terminated: bool,
}

impl CdpChildGuard {
    fn new(child: Child) -> Self {
        Self {
            child,
            terminated: false,
        }
    }

    fn terminate(&mut self) {
        if self.terminated {
            return;
        }
        self.terminated = true;
        let _ = self.child.kill();
        reap_child_bounded(
            &mut self.child,
            "cinema::rasterize_html_batch_with_chromium",
        );
    }
}

impl Drop for CdpChildGuard {
    fn drop(&mut self) {
        self.terminate();
    }
}

struct CdpSessionGuard {
    tx_cmd: Option<mpsc::Sender<Vec<u8>>>,
    child: CdpChildGuard,
}

impl Drop for CdpSessionGuard {
    fn drop(&mut self) {
        // Close the command sender before killing and reaping Chromium so both
        // the writer thread (`rx_cmd`) and reader thread (`stdout`) unblock
        // before `thread::scope` joins them.
        drop(self.tx_cmd.take());
        self.child.terminate();
    }
}

enum CdpEvent {
    Message(Value),
    Closed,
    Error(io::Error),
}

fn read_nul_frame_bounded<R: BufRead>(
    reader: &mut R,
    max_bytes: usize,
) -> io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        if available.is_empty() {
            return Ok(None);
        }
        if let Some(pos) = available.iter().position(|&b| b == 0) {
            let exceeds = out
                .len()
                .checked_add(pos)
                .is_none_or(|total| total > max_bytes);
            if exceeds {
                reader.consume(pos + 1);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("chromium CDP frame exceeded {max_bytes} byte limit"),
                ));
            }
            out.extend_from_slice(&available[..pos]);
            reader.consume(pos + 1);
            return Ok(Some(out));
        }
        let remaining = max_bytes.saturating_sub(out.len());
        if available.len() > remaining {
            reader.consume(remaining + 1);
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("chromium CDP frame exceeded {max_bytes} byte limit"),
            ));
        }
        out.extend_from_slice(available);
        let len = available.len();
        reader.consume(len);
    }
}

/// Built-in single-session CDP pipe rasterizer (`--remote-debugging-pipe` with JS disabled
/// and all external URLs blocked) so `tofu-media-studio` renders crisp TrueType/CJK frames
/// and transparent overlays directly without external dependencies.
pub fn rasterize_html_batch_with_chromium(
    executable: &Path,
    items: &[(String, u32, u32, bool)],
) -> io::Result<Vec<Vec<u8>>> {
    let timeout =
        Duration::from_secs(30u64.saturating_add(6u64.saturating_mul(items.len() as u64)));
    rasterize_html_batch_with_limits(executable, items, timeout, RAW_VIDEO_CAPTURE_MAX_BYTES)
}

fn rasterize_html_batch_with_limits(
    executable: &Path,
    items: &[(String, u32, u32, bool)],
    timeout: Duration,
    max_frame_bytes: usize,
) -> io::Result<Vec<Vec<u8>>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let profile_dir = CdpProfileDir::create()?;

    let mut cmd = Command::new("/bin/sh");
    cmd.args([
        "-c",
        "exec \"$@\" 3<&0 4>&1 </dev/null >/dev/null",
        "tofu-media-chromium",
    ])
    .arg(executable)
    .args([
        "--remote-debugging-pipe",
        "--headless",
        "--no-sandbox",
        "--disable-extensions",
        "--disable-background-networking",
        "--disable-gpu",
        "--no-first-run",
        "--no-default-browser-check",
        "--no-proxy-server",
        "--disable-breakpad",
    ])
    .arg(format!("--user-data-dir={}", profile_dir.path().display()))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut child = CdpChildGuard::new(cmd.spawn()?);
    let stdin = child
        .child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("chromium pipe stdin unavailable"))?;
    let stdout = child
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("chromium pipe stdout unavailable"))?;

    thread::scope(|scope| {
        let (tx_cmd, rx_cmd) = mpsc::channel::<Vec<u8>>();
        let (tx_ev, rx_ev) = mpsc::channel::<CdpEvent>();
        let session_guard = CdpSessionGuard {
            tx_cmd: Some(tx_cmd),
            child,
        };

        scope.spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                match read_nul_frame_bounded(&mut reader, max_frame_bytes) {
                    Ok(Some(buf)) if !buf.is_empty() => {
                        if let Ok(val) = serde_json::from_slice::<Value>(&buf) {
                            if tx_ev.send(CdpEvent::Message(val)).is_err() {
                                break;
                            }
                        }
                    }
                    Ok(Some(_)) | Ok(None) => {
                        let _ = tx_ev.send(CdpEvent::Closed);
                        break;
                    }
                    Err(err) => {
                        let _ = tx_ev.send(CdpEvent::Error(err));
                        break;
                    }
                }
            }
        });
        scope.spawn(move || {
            let mut writer = stdin;
            for bytes in rx_cmd {
                if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });

        let session_result = (|| -> io::Result<Vec<Vec<u8>>> {
            let tx_cmd = session_guard
                .tx_cmd
                .as_ref()
                .ok_or_else(|| io::Error::other("chromium CDP command channel unavailable"))?;
            let deadline = Instant::now() + timeout;
            let mut next_id = 0u64;
            let mut call =
                |session: Option<&Value>, method: &str, params: Value| -> io::Result<Value> {
                    next_id += 1;
                    let id = next_id;
                    let mut req = json!({"id": id, "method": method, "params": params});
                    if let Some(s) = session {
                        req["sessionId"] = s.clone();
                    }
                    let mut raw = serde_json::to_vec(&req)
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
                    raw.push(0);
                    tx_cmd
                        .send(raw)
                        .map_err(|_| io::Error::other("chromium CDP writer disconnected"))?;
                    loop {
                        let rem =
                            deadline
                                .checked_duration_since(Instant::now())
                                .ok_or_else(|| {
                                    io::Error::new(io::ErrorKind::TimedOut, "chromium CDP timeout")
                                })?;
                        match rx_ev.recv_timeout(rem) {
                            Ok(CdpEvent::Message(mut msg)) if msg["id"] == id => {
                                return msg.get_mut("result").map(Value::take).ok_or_else(|| {
                                    io::Error::other(format!("CDP {method} returned error: {msg}"))
                                });
                            }
                            Ok(CdpEvent::Message(_)) => continue,
                            Ok(CdpEvent::Error(err)) => return Err(err),
                            Ok(CdpEvent::Closed) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                                return Err(io::Error::other("chromium CDP disconnected"));
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "chromium CDP timeout",
                                ));
                            }
                        }
                    }
                };

            let target = call(None, "Target.createTarget", json!({"url": "about:blank"}))?;
            let attached = call(
                None,
                "Target.attachToTarget",
                json!({"targetId": target["targetId"], "flatten": true}),
            )?;
            let session = attached["sessionId"].clone();
            call(
                Some(&session),
                "Emulation.setScriptExecutionDisabled",
                json!({"value": true}),
            )?;
            call(Some(&session), "Network.enable", json!({}))?;
            call(
                Some(&session),
                "Network.setBlockedURLs",
                json!({"urls": ["file://*", "http://*", "https://*", "ftp://*", "ws://*", "wss://*"]}),
            )?;

            let mut pngs = Vec::with_capacity(items.len());
            for (html, w, h, omit_bg) in items {
                call(
                    Some(&session),
                    "Emulation.setDeviceMetricsOverride",
                    json!({"width": w, "height": h, "deviceScaleFactor": 1.0, "mobile": false}),
                )?;
                if *omit_bg {
                    call(
                        Some(&session),
                        "Emulation.setDefaultBackgroundColorOverride",
                        json!({"color": {"r": 0, "g": 0, "b": 0, "a": 0}}),
                    )?;
                } else {
                    call(
                        Some(&session),
                        "Emulation.setDefaultBackgroundColorOverride",
                        json!({}),
                    )?;
                }
                let tree = call(Some(&session), "Page.getFrameTree", json!({}))?;
                call(
                    Some(&session),
                    "Page.setDocumentContent",
                    json!({"frameId": tree["frameTree"]["frame"]["id"], "html": html}),
                )?;
                let _ = call(
                    Some(&session),
                    "Runtime.evaluate",
                    json!({
                        "expression": "(async () => { await document.fonts.ready; await Promise.allSettled(Array.from(document.images, i => i.decode())); return true; })()",
                        "awaitPromise": true,
                        "returnByValue": true,
                    }),
                );
                let shot = call(
                    Some(&session),
                    "Page.captureScreenshot",
                    json!({"format": "png", "fromSurface": true}),
                )?;
                let b64 = shot["data"]
                    .as_str()
                    .ok_or_else(|| io::Error::other("CDP captureScreenshot missing data"))?;
                let decoded = decode_base64_std(b64)?;
                pngs.push(decoded);
            }

            Ok(pngs)
        })();
        drop(session_guard);
        session_result
    })
}

/// Convenience wrapper using the host's discovered Chromium headless binary.
pub fn rasterize_html_batch_default(
    items: &[(String, u32, u32, bool)],
) -> io::Result<Vec<Vec<u8>>> {
    let exe = find_headless_chromium().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "headless Chromium not found (install Playwright chromium or set TOFU_CHROMIUM_PATH)",
        )
    })?;
    rasterize_html_batch_with_chromium(&exe, items)
}

fn decode_base64_std(input: &str) -> io::Result<Vec<u8>> {
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let mut out = Vec::with_capacity(clean.len() * 3 / 4);
    for chunk in clean.chunks(4) {
        if chunk.len() < 2 {
            break;
        }
        let a = val(chunk[0])
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad base64"))?;
        let b = val(chunk[1])
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad base64"))?;
        out.push((a << 2) | (b >> 4));
        if chunk.len() > 2 && chunk[2] != b'=' {
            let c = val(chunk[2])
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad base64"))?;
            out.push((b << 4) | (c >> 2));
            if chunk.len() > 3 && chunk[3] != b'=' {
                let d = val(chunk[3])
                    .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "bad base64"))?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

#[cfg(all(test, unix))]
mod typography_tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_test_root(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-typography-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    fn write_script(path: &Path, body: &str) {
        std::fs::write(path, body).expect("write script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod script");
    }

    fn kill_pidfile(pidfile: &Path) {
        if let Ok(raw) = std::fs::read_to_string(pidfile) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let _ = Command::new("kill").args(["-9", pid]).status();
            }
        }
    }

    fn assert_pidfile_dead(pidfile: &Path) {
        if let Ok(raw) = std::fs::read_to_string(pidfile) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let alive = Command::new("kill")
                    .args(["-0", pid])
                    .status()
                    .is_ok_and(|s| s.success());
                assert!(!alive, "stub chromium pid {pid} survived session exit");
            }
        }
    }

    struct CountingReader {
        data: Vec<u8>,
        pos: usize,
        bytes_read: usize,
    }

    impl Read for CountingReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let avail = &self.data[self.pos..];
            let n = avail.len().min(buf.len());
            buf[..n].copy_from_slice(&avail[..n]);
            self.pos += n;
            self.bytes_read += n;
            Ok(n)
        }
    }

    #[test]
    fn cdp_profile_dir_is_private_unique_no_symlink_and_cleaned_on_drop() {
        let root = make_test_root("profile");
        let first = CdpProfileDir::create_in(&root).expect("create first profile");
        let second = CdpProfileDir::create_in(&root).expect("create second profile");
        assert_ne!(first.path(), second.path());
        for dir in [&first, &second] {
            let meta = std::fs::symlink_metadata(dir.path()).expect("stat profile");
            assert!(meta.file_type().is_dir());
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }
        let first_path = first.path().to_path_buf();
        let second_path = second.path().to_path_buf();
        drop(first);
        drop(second);
        assert!(!first_path.exists(), "first profile dir leaked on drop");
        assert!(!second_path.exists(), "second profile dir leaked on drop");

        let victim = root.join("victim");
        std::fs::create_dir(&victim).expect("create victim");
        let collide = root.join("collide");
        symlink(&victim, &collide).expect("symlink to victim");
        let missing_target = root.join("missing_target");
        let dangling = root.join("dangling");
        symlink(&missing_target, &dangling).expect("dangling symlink");

        let mut names = ["collide", "dangling", "fresh"].into_iter();
        let mut next = || {
            names
                .next()
                .map(str::to_owned)
                .ok_or_else(|| io::Error::other("exhausted test names"))
        };
        let created = CdpProfileDir::create_with_names(&root, &mut next)
            .expect("retry past existing symlinks");
        assert_eq!(created.path(), root.join("fresh"));
        assert!(
            !missing_target.exists(),
            "dangling symlink target must not be created"
        );
        let meta = std::fs::symlink_metadata(created.path()).expect("stat fresh profile");
        assert!(meta.file_type().is_dir());
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        let created_path = created.path().to_path_buf();
        drop(created);
        assert!(!created_path.exists(), "created profile dir leaked on drop");

        let mut attempts = 0usize;
        let mut always_collide = || {
            attempts += 1;
            Ok("collide".to_owned())
        };
        let err = match CdpProfileDir::create_with_names(&root, &mut always_collide) {
            Ok(_) => panic!("expected AlreadyExists after 64 collisions"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(attempts, 64);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cdp_frame_reader_rejects_oversized_frame_without_unbounded_read() {
        let mut exact = BufReader::with_capacity(2, &b"abcd\0next\0"[..]);
        assert_eq!(
            read_nul_frame_bounded(&mut exact, 4).expect("exact limit"),
            Some(b"abcd".to_vec())
        );
        assert_eq!(
            read_nul_frame_bounded(&mut exact, 4).expect("second frame"),
            Some(b"next".to_vec())
        );
        assert_eq!(read_nul_frame_bounded(&mut exact, 4).expect("eof"), None);

        let mut oversized = vec![b'a'; 128 * 1024];
        oversized.push(0);
        let mut reader = BufReader::with_capacity(
            4096,
            CountingReader {
                data: oversized,
                pos: 0,
                bytes_read: 0,
            },
        );
        let err = read_nul_frame_bounded(&mut reader, 64).expect_err("must reject >64 bytes");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(
            reader.into_inner().bytes_read <= 4096,
            "reader consumed past one buffer chunk on oversized frame"
        );

        let mut infinite = BufReader::with_capacity(4096, io::repeat(b'a'));
        let inf_err =
            read_nul_frame_bounded(&mut infinite, 128).expect_err("must reject infinite frame");
        assert_eq!(inf_err.kind(), io::ErrorKind::InvalidData);
    }

    fn run_stub_session_guarded(
        script: &Path,
        pidfile: &Path,
        timeout: Duration,
        max_frame_bytes: usize,
    ) -> io::Result<Vec<Vec<u8>>> {
        let script_clone = script.to_path_buf();
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let items = vec![("<html></html>".to_owned(), 64, 64, true)];
            let _ = tx.send(rasterize_html_batch_with_limits(
                &script_clone,
                &items,
                timeout,
                max_frame_bytes,
            ));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(res) => {
                let _ = handle.join();
                res
            }
            Err(_) => {
                kill_pidfile(pidfile);
                drop(handle);
                panic!("CDP session deadlocked instead of exiting promptly");
            }
        }
    }

    #[test]
    fn cdp_session_exits_promptly_on_timeout_without_deadlock() {
        let root = make_test_root("cdp-timeout");
        let script = root.join("stub-chrome.sh");
        let pidfile = root.join("chrome.pid");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                pidfile.display()
            ),
        );
        let err = run_stub_session_guarded(
            &script,
            &pidfile,
            Duration::from_millis(100),
            RAW_VIDEO_CAPTURE_MAX_BYTES,
        )
        .expect_err("hanging stub must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
        assert_pidfile_dead(&pidfile);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cdp_session_exits_promptly_on_cdp_error_without_deadlock() {
        let root = make_test_root("cdp-error");
        let script = root.join("stub-chrome.sh");
        let pidfile = root.join("chrome.pid");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nprintf '{{\"id\":1,\"error\":{{\"code\":-32000,\"message\":\"boom\"}}}}\\0' >&4\nexec sleep 30\n",
                pidfile.display()
            ),
        );
        let err = run_stub_session_guarded(
            &script,
            &pidfile,
            Duration::from_secs(2),
            RAW_VIDEO_CAPTURE_MAX_BYTES,
        )
        .expect_err("CDP error response must fail");
        assert!(err.to_string().contains("boom"), "err={err}");
        assert_pidfile_dead(&pidfile);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cdp_session_rejects_oversized_frame_promptly() {
        let root = make_test_root("cdp-oversized");
        let script = root.join("stub-chrome.sh");
        let pidfile = root.join("chrome.pid");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\ndd if=/dev/zero bs=1024 count=16 2>/dev/null | tr '\\0' 'x' >&4\nprintf '\\0' >&4\nexec sleep 30\n",
                pidfile.display()
            ),
        );
        let err = run_stub_session_guarded(&script, &pidfile, Duration::from_secs(2), 128)
            .expect_err("oversized CDP frame must fail");
        assert_eq!(err.kind(), io::ErrorKind::InvalidData, "err={err}");
        assert_pidfile_dead(&pidfile);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(debug_assertions)]
    #[should_panic(expected = "PreparedLayer")]
    fn prepared_layer_composite_debug_asserts_destination_bounds() {
        let mut data = vec![0u8; 64 * 64 * 4];
        let idx = (60 * 64 + 60) * 4;
        data[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
        let prepared = RgbaLayer {
            width: 64,
            height: 64,
            data,
        }
        .prepare(64, 64);
        assert!(matches!(prepared, PreparedLayer::Rows { .. }));
        let mut too_small = RgbF32::zeros(4, 4);
        prepared.composite_onto(&mut too_small, 1.0);
    }
}
