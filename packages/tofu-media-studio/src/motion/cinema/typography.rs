//! Vector / TrueType CJK+Latin typography overlay renderer for Cinema Director
//! and Narrated Slide Videos.
//!
//! Replaces ASCII-only 5×7 bitmap blocks with crisp TrueType/OpenType/HarfBuzz
//! rendering (full Chinese/Japanese/Korean + Latin shaping, curved SVG `<textPath>`
//! titles, broadcast frosted lower-thirds, high-contrast subtitle pills, and clean
//! credit watermarks) rasterized once per unique text layer into RGBA PNGs and
//! alpha-composited onto video frames in pure Rust.

#![forbid(unsafe_code)]

use std::io::{self, BufRead, BufReader, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::cutlist::{CreditWatermarkSpec, CurvedTitleSpec, LowerThirdSpec};
use super::image_ops::RgbF32;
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
                let mut src = rgba.as_slice();
                for span in spans {
                    let (row, rest) = src.split_at(span.len() * 4);
                    composite_rgba(&mut dst.data[span.start * 3..span.end * 3], row, op);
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

/// Built-in single-session CDP pipe rasterizer (`--remote-debugging-pipe` with JS disabled
/// and all external URLs blocked) so `tofu-media-studio` renders crisp TrueType/CJK frames
/// and transparent overlays directly without external dependencies.
pub fn rasterize_html_batch_with_chromium(
    executable: &Path,
    items: &[(String, u32, u32, bool)],
) -> io::Result<Vec<Vec<u8>>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let profile_dir = std::env::temp_dir().join(format!(
        "tofu-media-cdp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&profile_dir)?;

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
    .arg(format!("--user-data-dir={}", profile_dir.display()))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    let mut child = cmd.spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("chromium pipe stdin unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("chromium pipe stdout unavailable"))?;

    let (tx_cmd, rx_cmd) = mpsc::channel::<Vec<u8>>();
    let (tx_ev, rx_ev) = mpsc::channel::<Option<Value>>();

    let result = thread::scope(|scope| {
        let tx_ev_reader = tx_ev.clone();
        scope.spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut buf = Vec::new();
                match reader.read_until(0, &mut buf) {
                    Ok(n) if n > 1 && buf.pop() == Some(0) => {
                        if let Ok(val) = serde_json::from_slice::<Value>(&buf) {
                            if tx_ev_reader.send(Some(val)).is_err() {
                                break;
                            }
                        }
                    }
                    _ => break,
                }
            }
            let _ = tx_ev_reader.send(None);
        });
        scope.spawn(move || {
            let mut writer = stdin;
            for bytes in rx_cmd {
                if writer.write_all(&bytes).is_err() || writer.flush().is_err() {
                    break;
                }
            }
        });

        let deadline = Instant::now() + Duration::from_secs(30 + 6 * items.len() as u64);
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
                    let rem = deadline
                        .checked_duration_since(Instant::now())
                        .ok_or_else(|| {
                            io::Error::new(io::ErrorKind::TimedOut, "chromium CDP timeout")
                        })?;
                    match rx_ev.recv_timeout(rem) {
                        Ok(Some(mut msg)) if msg["id"] == id => {
                            return msg.get_mut("result").map(Value::take).ok_or_else(|| {
                                io::Error::other(format!("CDP {method} returned error: {msg}"))
                            });
                        }
                        Ok(Some(_)) => continue,
                        Ok(None) | Err(mpsc::RecvTimeoutError::Disconnected) => {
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

        drop(tx_cmd);
        let _ = child.kill();
        let _ = child.wait();
        Ok(pngs)
    });

    let _ = std::fs::remove_dir_all(&profile_dir);
    result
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
