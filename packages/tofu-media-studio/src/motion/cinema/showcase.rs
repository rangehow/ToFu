//! Streaming RGB24 video frame pipe and generalized Process-vs-Output split-screen
//! Showcase compositor (`cinema_compose_showcase`).
//!
//! Designed so long 1080p videos (e.g. 24 s / 576+ frames) stream frame-by-frame
//! with O(1) memory instead of buffering multi-gigabyte raw RGB arrays, while
//! compositing crisp Chromium TrueType HTML side-panels, transparent HUD overlays,
//! live geometric anchor-lock telemetry, and synchronized audio passthrough.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::cadence::{load_frame_sequence, probe_video_dimensions};
use super::compare::{fit_rgb_into_box, ComparisonFitMode};
use super::compositor::{probe_av_qa, FrameRate};
use super::cutlist::ShotTransition;
use super::finish::{
    apply_film_finish, apply_living_backdrop, blend_cinema_transition, FilmFinishSpec,
};
use super::image_ops::{
    blit_rgb, compose_grid, draw_label, draw_line, draw_polyline, load_rgb_f32, resize_rgb,
    save_rgb_f32, zoom_about, RgbF32,
};
use super::typography::{
    rasterize_html_batch_default, HtmlBatchRasterizer, PreparedLayer, RgbaLayer,
};
use super::{
    format_bounded_stderr, run_command_with_stdin_bounded, MEDIA_RENDER_TIMEOUT,
    PIPE_CAPTURE_MAX_BYTES,
};

const STREAM_POLL_MS: u64 = 10;
const STREAM_REAP_GRACE: Duration = Duration::from_millis(200);

/// Bounded streaming RGB24 frame reader over an `ffmpeg` subprocess.
/// Keeps only one decoded frame in memory regardless of clip length, drains
/// bounded stderr concurrently, and kills/reaps the child cleanly on drop.
pub(super) struct Rgb24FramePipe {
    child: Option<Child>,
    stdout: Option<ChildStdout>,
    stderr_rx: Option<Receiver<io::Result<(Vec<u8>, bool)>>>,
    stderr_handle: Option<JoinHandle<()>>,
    width: usize,
    height: usize,
    raw_buf: Vec<u8>,
    eof: bool,
    context: &'static str,
}

impl Rgb24FramePipe {
    pub(super) fn open(
        ffmpeg: &Path,
        video_path: &Path,
        target_size: Option<(usize, usize)>,
        max_frames_to_decode: Option<usize>,
        fps_override: Option<f64>,
        context: &'static str,
    ) -> io::Result<Self> {
        let (w, h) = match target_size {
            Some((w, h)) if w > 0 && h > 0 => (w, h),
            _ => probe_video_dimensions(ffmpeg, video_path)?,
        };
        let frame_bytes = w
            .checked_mul(h)
            .and_then(|n| n.checked_mul(3))
            .filter(|&n| n > 0)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid frame size"))?;

        let mut cmd = Command::new(ffmpeg);
        cmd.args(["-v", "error", "-nostdin", "-i"]).arg(video_path);
        let mut vfilters = Vec::new();
        if let Some(fps) = fps_override.filter(|f| f.is_finite() && *f >= 1.0) {
            vfilters.push(format!("fps={fps:.6}"));
        }
        if target_size.is_some() {
            vfilters.push(format!("scale={w}:{h}:flags=lanczos"));
        }
        if !vfilters.is_empty() {
            cmd.args(["-vf", &vfilters.join(",")]);
        }
        if let Some(limit) = max_frames_to_decode.filter(|&n| n > 0) {
            cmd.args(["-frames:v", &limit.to_string()]);
        }
        cmd.args(["-f", "rawvideo", "-pix_fmt", "rgb24", "pipe:1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = cmd.spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("missing ffmpeg stdout pipe"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| io::Error::other("missing ffmpeg stderr pipe"))?;

        let (tx, rx) = mpsc::sync_channel(1);
        let stderr_handle = thread::Builder::new().spawn(move || {
            let mut reader = stderr;
            let mut data = Vec::new();
            let mut truncated = false;
            let mut buf = [0u8; 4096];
            let res = loop {
                match reader.read(&mut buf) {
                    Ok(0) => break Ok((data, truncated)),
                    Ok(n) => {
                        let take = n.min(PIPE_CAPTURE_MAX_BYTES.saturating_sub(data.len()));
                        if take > 0 {
                            data.extend_from_slice(&buf[..take]);
                        }
                        truncated |= take < n;
                    }
                    Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                    Err(err) => break Err(err),
                }
            };
            let _ = tx.send(res);
        })?;

        Ok(Self {
            child: Some(child),
            stdout: Some(stdout),
            stderr_rx: Some(rx),
            stderr_handle: Some(stderr_handle),
            width: w,
            height: h,
            raw_buf: vec![0u8; frame_bytes],
            eof: false,
            context,
        })
    }

    pub(super) fn skip_frames(&mut self, count: usize) -> io::Result<usize> {
        let mut skipped = 0usize;
        for _ in 0..count {
            if !self.read_raw_frame()? {
                break;
            }
            skipped += 1;
        }
        Ok(skipped)
    }

    fn read_raw_frame(&mut self) -> io::Result<bool> {
        if self.eof {
            return Ok(false);
        }
        let Some(stdout) = self.stdout.as_mut() else {
            self.eof = true;
            return Ok(false);
        };
        let mut filled = 0usize;
        while filled < self.raw_buf.len() {
            match stdout.read(&mut self.raw_buf[filled..]) {
                Ok(0) => {
                    self.eof = true;
                    if filled == 0 {
                        return Ok(false);
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        format!(
                            "{}: partial RGB24 frame ({filled} / {} bytes)",
                            self.context,
                            self.raw_buf.len()
                        ),
                    ));
                }
                Ok(n) => filled += n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
        Ok(true)
    }

    pub(super) fn next_frame(&mut self) -> io::Result<Option<RgbF32>> {
        if !self.read_raw_frame()? {
            return Ok(None);
        }
        Ok(Some(RgbF32::from_raw_rgb24(
            self.width,
            self.height,
            &self.raw_buf,
        )?))
    }

    pub(super) fn finish(mut self, allow_early_close: bool) -> io::Result<()> {
        drop(self.stdout.take());
        let Some(mut child) = self.child.take() else {
            return Ok(());
        };
        if allow_early_close {
            let _ = child.kill();
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            match child.try_wait() {
                Ok(Some(st)) => break st,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            format!("{}: ffmpeg decoder timed out on close", self.context),
                        ));
                    }
                    thread::sleep(Duration::from_millis(STREAM_POLL_MS));
                }
                Err(err) => return Err(err),
            }
        };
        let stderr = self
            .stderr_rx
            .take()
            .and_then(|rx| rx.recv_timeout(STREAM_REAP_GRACE).ok())
            .and_then(Result::ok)
            .unwrap_or_default();
        if let Some(handle) = self.stderr_handle.take() {
            let _ = handle.join();
        }
        if !allow_early_close && !status.success() {
            return Err(io::Error::other(format!(
                "{} decoder failed (status {:?}): {}",
                self.context,
                status.code(),
                format_bounded_stderr(&stderr.0, stderr.1)
            )));
        }
        Ok(())
    }
}

impl Drop for Rgb24FramePipe {
    fn drop(&mut self) {
        drop(self.stdout.take());
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let deadline = Instant::now() + STREAM_REAP_GRACE;
            while Instant::now() < deadline {
                if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
                    break;
                }
                thread::sleep(Duration::from_millis(STREAM_POLL_MS));
            }
        }
        drop(self.stderr_rx.take());
        if let Some(handle) = self.stderr_handle.take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Declarative Split-Screen Showcase Compositor (`cinema_compose_showcase`)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShowcasePanelSpec {
    pub id: String,
    pub start_frame: usize,
    pub end_frame: usize,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub image_path: Option<String>,
    #[serde(default)]
    pub fade_frames: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShowcaseRightKind {
    Video,
    Still,
    Frames,
    Html,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShowcaseRightSegment {
    pub id: String,
    pub kind: ShowcaseRightKind,
    #[serde(default)]
    pub source_path: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    pub frames: usize,
    #[serde(default)]
    pub source_start_frame: usize,
    /// When true, this segment expands across the full `width x height` canvas
    /// (ideal for opening title hits or climax/full-bleed finale reveals).
    #[serde(default)]
    pub fullscreen: bool,
    #[serde(default = "default_contain_fit")]
    pub fit_mode: ComparisonFitMode,
    /// `[top, right, bottom, left]` inner margin in pixels inside the right pane.
    #[serde(default)]
    pub right_inset_px: [usize; 4],
    #[serde(default = "default_one_f64")]
    pub zoom_start_scale: f64,
    #[serde(default)]
    pub zoom_rate: f64,
    #[serde(default)]
    pub push_ease: f64,
    #[serde(default)]
    pub transition: ShotTransition,
    #[serde(default)]
    pub transition_frames: usize,
    /// Optional horizontal target anchor line (normalized `0..1`, e.g. `0.505`) drawn
    /// over the right-pane viewport to visualize live arc/horizon locking.
    #[serde(default)]
    pub overlay_arc_y: Option<f64>,
    /// Optional `[c, t, s]` parabola drawn in gold over the right-pane viewport.
    #[serde(default)]
    pub overlay_parabola: Option<[f64; 3]>,
    /// Optional optical blur radius (px) turning live footage into a velvet cinema backdrop.
    #[serde(default)]
    pub backdrop_blur_px: f32,
    /// Optional ink-scrim darkening in `[0.0, 0.95]` blended over the backdrop.
    #[serde(default)]
    pub backdrop_dim: f32,
    /// Optional scrim color RGB (defaults to warm obsidian `[0.043, 0.039, 0.035]`).
    #[serde(default)]
    pub backdrop_tint_rgb: Option<[f32; 3]>,
    /// Optional transparent RGBA Chromium HTML/SVG plate composited over this segment
    /// (ideal for living-footage cinema openers, title cards, and closing plates).
    #[serde(default)]
    pub foreground_html: Option<String>,
    /// Smooth fade-in/out frame count for `foreground_html` (default `0`).
    #[serde(default)]
    pub foreground_fade_frames: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShowcaseSpec {
    #[serde(default = "default_width")]
    pub width: usize,
    #[serde(default = "default_height")]
    pub height: usize,
    #[serde(default = "default_fps")]
    pub fps: f64,
    #[serde(default = "default_crf")]
    pub crf: u8,
    /// Width fraction for the left panel (`0.20..=0.75`, default `0.40`).
    #[serde(default = "default_split_ratio")]
    pub split_ratio: f64,
    #[serde(default = "default_divider_px")]
    pub divider_px: usize,
    #[serde(default = "default_bg_rgb")]
    pub bg_rgb: [f32; 3],
    #[serde(default = "default_divider_rgb")]
    pub divider_rgb: [f32; 3],
    /// Optional unified optical cinema finish (vignette, fine 35mm micro-grain, warm print tint).
    #[serde(default)]
    pub film_finish: Option<FilmFinishSpec>,
    #[serde(default)]
    pub left_panels: Vec<ShowcasePanelSpec>,
    /// Optional streaming animated left-pane timeline (`video` / `frames` / `still` / `html`),
    /// decoded frame-by-frame via `Rgb24FramePipe` in O(1) memory alongside `right_segments`.
    /// When present, renders beneath any overlapping static `left_panels`.
    #[serde(default)]
    pub left_segments: Vec<ShowcaseRightSegment>,
    /// Transparent full-canvas (`width x height`) RGBA overlays (HUD, progress ribbon, badges).
    #[serde(default)]
    pub overlay_panels: Vec<ShowcasePanelSpec>,
    pub right_segments: Vec<ShowcaseRightSegment>,
    #[serde(default)]
    pub audio_path: Option<String>,
    /// Seconds to offset `audio_path`: positive delays audio start, negative seeks into source.
    #[serde(default)]
    pub audio_offset_s: f64,
    #[serde(default)]
    pub audio_fade_in_s: f64,
    #[serde(default = "default_audio_fade_out_s")]
    pub audio_fade_out_s: f64,
    /// Optional integrated loudness target in LUFS (e.g. `-14.0` or `-13.5`) applied via
    /// FFmpeg EBU R128 `loudnorm` so outputs are consistently audible across speakers.
    #[serde(default)]
    pub audio_normalize_lufs: Option<f64>,
}

fn default_contain_fit() -> ComparisonFitMode {
    ComparisonFitMode::Contain
}
fn default_one_f64() -> f64 {
    1.0
}
fn default_width() -> usize {
    1920
}
fn default_height() -> usize {
    1080
}
fn default_fps() -> f64 {
    24.0
}
fn default_crf() -> u8 {
    16
}
fn default_split_ratio() -> f64 {
    0.40
}
fn default_divider_px() -> usize {
    2
}
fn default_bg_rgb() -> [f32; 3] {
    [0.043, 0.055, 0.082]
}
fn default_divider_rgb() -> [f32; 3] {
    [0.16, 0.20, 0.28]
}
fn default_audio_fade_out_s() -> f64 {
    0.25
}

impl ShowcaseSpec {
    pub fn total_frames(&self) -> usize {
        self.right_segments.iter().map(|s| s.frames).sum()
    }

    pub fn validate(&self) -> Vec<String> {
        let mut findings = Vec::new();
        if self.width < 64 || self.height < 64 || self.width % 2 != 0 || self.height % 2 != 0 {
            findings.push(format!(
                "showcase dimensions {}x{} must be even integers >= 64",
                self.width, self.height
            ));
        }
        if !(1.0..=120.0).contains(&self.fps) {
            findings.push(format!("fps {} must be in [1.0, 120.0]", self.fps));
        }
        if self.right_segments.is_empty() {
            findings.push("right_segments must not be empty".to_string());
        }
        if self
            .right_segments
            .iter()
            .try_fold(0usize, |acc, s| acc.checked_add(s.frames))
            .is_none()
        {
            findings.push("showcase total frames overflow".to_string());
        }
        for (i, seg) in self.left_segments.iter().enumerate() {
            if seg.frames == 0 {
                findings.push(format!("left_segments[{i}] '{}' has frames == 0", seg.id));
            }
            match seg.kind {
                ShowcaseRightKind::Html => {
                    if seg.html.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        findings.push(format!(
                            "left_segments[{i}] '{}' (html) missing 'html'",
                            seg.id
                        ));
                    }
                }
                ShowcaseRightKind::Video | ShowcaseRightKind::Still | ShowcaseRightKind::Frames => {
                    if seg
                        .source_path
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                    {
                        findings.push(format!(
                            "left_segments[{i}] '{}' missing 'source_path'",
                            seg.id
                        ));
                    }
                }
            }
        }
        if let Some(lufs) = self.audio_normalize_lufs {
            if !lufs.is_finite() || !(-36.0..=-5.0).contains(&lufs) {
                findings.push(format!(
                    "audio_normalize_lufs {lufs} must be finite and within [-36.0, -5.0]"
                ));
            }
        }
        for (i, seg) in self.right_segments.iter().enumerate() {
            if seg.frames == 0 {
                findings.push(format!("right_segments[{i}] '{}' has frames == 0", seg.id));
            }
            match seg.kind {
                ShowcaseRightKind::Html => {
                    if seg.html.as_deref().map(str::trim).unwrap_or("").is_empty() {
                        findings.push(format!(
                            "right_segments[{i}] '{}' (html) missing 'html'",
                            seg.id
                        ));
                    }
                }
                ShowcaseRightKind::Video | ShowcaseRightKind::Still | ShowcaseRightKind::Frames => {
                    if seg
                        .source_path
                        .as_deref()
                        .map(str::trim)
                        .unwrap_or("")
                        .is_empty()
                    {
                        findings.push(format!(
                            "right_segments[{i}] '{}' missing 'source_path'",
                            seg.id
                        ));
                    }
                }
            }
        }
        findings
    }
}

fn resolve_rel(base_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

fn fill_solid(width: usize, height: usize, rgb: [f32; 3]) -> RgbF32 {
    let mut data = Vec::with_capacity(width * height * 3);
    for _ in 0..(width * height) {
        data.extend_from_slice(&rgb);
    }
    RgbF32 {
        width,
        height,
        data,
    }
}

fn panel_alpha(panel: &ShowcasePanelSpec, global_idx: usize) -> f32 {
    if global_idx < panel.start_frame || global_idx >= panel.end_frame {
        return 0.0;
    }
    let span = panel.end_frame.saturating_sub(panel.start_frame).max(1);
    let fade = panel.fade_frames.min(span / 2);
    if fade == 0 {
        return 1.0;
    }
    let in_a = if global_idx - panel.start_frame < fade {
        (global_idx - panel.start_frame + 1) as f32 / (fade + 1) as f32
    } else {
        1.0
    };
    let out_a = if panel.end_frame - 1 - global_idx < fade {
        (panel.end_frame - global_idx) as f32 / (fade + 1) as f32
    } else {
        1.0
    };
    in_a.min(out_a)
}

fn apply_telemetry_overlays(
    img: &mut RgbF32,
    overlay_arc_y: Option<f64>,
    overlay_parabola: Option<[f64; 3]>,
) {
    if let Some(ty_norm) = overlay_arc_y {
        let ty = (ty_norm.clamp(0.0, 1.0) * (img.height.saturating_sub(1)) as f64).round() as i32;
        // Subtle dashed cyan target horizon line + crisp tick marks on left & right margins.
        let mut x = 0i32;
        while x < img.width as i32 {
            let x2 = (x + 12).min(img.width as i32 - 1);
            draw_line(img, x, ty, x2, ty, [0.18, 0.88, 0.96], 2);
            x += 22;
        }
        let tick = (img.width as i32 / 36).max(12);
        draw_line(img, 0, ty, tick, ty, [1.0, 0.90, 0.16], 3);
        draw_line(
            img,
            img.width as i32 - tick,
            ty,
            img.width as i32 - 1,
            ty,
            [1.0, 0.90, 0.16],
            3,
        );
    }
    if let Some([c, t, s]) = overlay_parabola {
        let samples = 64usize;
        let mut pts = Vec::with_capacity(samples);
        for i in 0..samples {
            let frac = i as f64 / (samples - 1) as f64;
            let u = frac * 2.0 - 1.0;
            let px = (frac * (img.width.saturating_sub(1)) as f64).round() as i32;
            let py =
                ((c + t * u + s * u * u) * (img.height.saturating_sub(1)) as f64).round() as i32;
            pts.push((px, py));
        }
        draw_polyline(img, &pts, [1.0, 0.86, 0.14], 3);
    }
}

/// Render a generalized Process-vs-Output Split-Screen Showcase MP4 with streaming
/// video decode, single-batch Chromium TrueType HTML panels/HUDs, audio passthrough,
/// optional visual contact sheet, and fail-closed `ffprobe` A/V QA.
pub fn render_showcase_video(
    ffmpeg: &Path,
    ffprobe: Option<&Path>,
    spec: &ShowcaseSpec,
    base_dir: &Path,
    out_mp4: &Path,
    sheet_out: Option<&Path>,
) -> io::Result<Value> {
    render_showcase_video_with_rasterizer(ffmpeg, ffprobe, spec, base_dir, out_mp4, sheet_out, None)
}

pub fn render_showcase_video_with_rasterizer(
    ffmpeg: &Path,
    ffprobe: Option<&Path>,
    spec: &ShowcaseSpec,
    base_dir: &Path,
    out_mp4: &Path,
    sheet_out: Option<&Path>,
    rasterizer: Option<HtmlBatchRasterizer<'_>>,
) -> io::Result<Value> {
    let findings = spec.validate();
    if !findings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid showcase spec: {}", findings.join("; ")),
        ));
    }
    if let Some(parent) = out_mp4.parent() {
        std::fs::create_dir_all(parent)?;
    }

    let w = spec.width;
    let h = spec.height;
    let ratio = spec.split_ratio.clamp(0.20, 0.75);
    let divider_px = spec.divider_px.min(w / 16);
    let left_w =
        (((w as f64 * ratio).round() as usize) & !1).clamp(32, w.saturating_sub(32 + divider_px));
    let right_x = left_w + divider_px;
    let right_w = w.saturating_sub(right_x);

    // 1. Batch-rasterize all HTML panels (left pane, right HTML segments, transparent HUD overlays).
    let mut html_batch: Vec<(String, u32, u32, bool)> = Vec::new();
    let mut left_html_idx: Vec<Option<usize>> = Vec::with_capacity(spec.left_panels.len());
    for panel in &spec.left_panels {
        if let Some(html) = panel.html.as_deref().filter(|s| !s.trim().is_empty()) {
            let idx = html_batch.len();
            html_batch.push((html.to_owned(), left_w as u32, h as u32, false));
            left_html_idx.push(Some(idx));
        } else {
            left_html_idx.push(None);
        }
    }
    let mut left_seg_html_idx: Vec<Option<usize>> = Vec::with_capacity(spec.left_segments.len());
    for seg in &spec.left_segments {
        if seg.kind == ShowcaseRightKind::Html {
            let idx = html_batch.len();
            html_batch.push((
                seg.html.clone().unwrap_or_default(),
                left_w as u32,
                h as u32,
                false,
            ));
            left_seg_html_idx.push(Some(idx));
        } else {
            left_seg_html_idx.push(None);
        }
    }
    let mut right_html_idx: Vec<Option<usize>> = Vec::with_capacity(spec.right_segments.len());
    let mut right_fg_html_idx: Vec<Option<usize>> = Vec::with_capacity(spec.right_segments.len());
    for seg in &spec.right_segments {
        let (rw, rh) = if seg.fullscreen {
            (w, h)
        } else {
            let [top, right, bottom, left] = seg.right_inset_px;
            (
                right_w.saturating_sub(left + right).max(32),
                h.saturating_sub(top + bottom).max(32),
            )
        };
        if seg.kind == ShowcaseRightKind::Html {
            let idx = html_batch.len();
            html_batch.push((
                seg.html.clone().unwrap_or_default(),
                rw as u32,
                rh as u32,
                false,
            ));
            right_html_idx.push(Some(idx));
        } else {
            right_html_idx.push(None);
        }
        if let Some(fg) = seg
            .foreground_html
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let idx = html_batch.len();
            html_batch.push((fg.to_owned(), rw as u32, rh as u32, true));
            right_fg_html_idx.push(Some(idx));
        } else {
            right_fg_html_idx.push(None);
        }
    }
    let mut overlay_html_idx: Vec<Option<usize>> = Vec::with_capacity(spec.overlay_panels.len());
    for panel in &spec.overlay_panels {
        if let Some(html) = panel.html.as_deref().filter(|s| !s.trim().is_empty()) {
            let idx = html_batch.len();
            html_batch.push((html.to_owned(), w as u32, h as u32, true));
            overlay_html_idx.push(Some(idx));
        } else {
            overlay_html_idx.push(None);
        }
    }

    let pngs = if html_batch.is_empty() {
        Vec::new()
    } else {
        match rasterizer {
            Some(f) => f(&html_batch)?,
            None => rasterize_html_batch_default(&html_batch)?,
        }
    };

    // Decode left pane images into RGB buffers sized (left_w, h).
    let mut left_buffers: Vec<Option<RgbF32>> = Vec::with_capacity(spec.left_panels.len());
    for (i, panel) in spec.left_panels.iter().enumerate() {
        if let Some(bi) = left_html_idx[i] {
            let bytes = pngs.get(bi).ok_or_else(|| {
                io::Error::other(format!("missing rasterized left panel '{}'", panel.id))
            })?;
            let img = image::load_from_memory(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
                .into_rgb8();
            let rgb = RgbF32::from_rgb_image(&img);
            let fitted = if rgb.width == left_w && rgb.height == h {
                rgb
            } else {
                fit_rgb_into_box(&rgb, left_w, h, ComparisonFitMode::Contain, spec.bg_rgb)
            };
            left_buffers.push(Some(fitted));
        } else if let Some(img_path) = panel.image_path.as_deref().filter(|s| !s.trim().is_empty())
        {
            let rgb = load_rgb_f32(&resolve_rel(base_dir, img_path))?;
            left_buffers.push(Some(fit_rgb_into_box(
                &rgb,
                left_w,
                h,
                ComparisonFitMode::Contain,
                spec.bg_rgb,
            )));
        } else {
            left_buffers.push(None);
        }
    }

    // Decode transparent overlay layers into sparse PreparedLayers.
    let mut overlay_layers: Vec<(ShowcasePanelSpec, PreparedLayer)> = Vec::new();
    for (i, panel) in spec.overlay_panels.iter().enumerate() {
        if let Some(bi) = overlay_html_idx[i] {
            if let Some(bytes) = pngs.get(bi) {
                let layer = RgbaLayer::from_png_bytes(bytes)?.prepare(w, h);
                overlay_layers.push((panel.clone(), layer));
            }
        } else if let Some(img_path) = panel.image_path.as_deref().filter(|s| !s.trim().is_empty())
        {
            let bytes = std::fs::read(resolve_rel(base_dir, img_path))?;
            let layer = RgbaLayer::from_png_bytes(&bytes)?.prepare(w, h);
            overlay_layers.push((panel.clone(), layer));
        }
    }

    // Decode HTML left segments.
    let mut left_seg_html_buffers: Vec<Option<RgbF32>> =
        Vec::with_capacity(spec.left_segments.len());
    for (i, seg) in spec.left_segments.iter().enumerate() {
        if let Some(bi) = left_seg_html_idx[i] {
            let bytes = pngs.get(bi).ok_or_else(|| {
                io::Error::other(format!("missing rasterized left html '{}'", seg.id))
            })?;
            let img = image::load_from_memory(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
                .into_rgb8();
            left_seg_html_buffers.push(Some(RgbF32::from_rgb_image(&img)));
        } else {
            left_seg_html_buffers.push(None);
        }
    }

    // Decode HTML right segments & transparent living-backdrop foreground layers.
    let mut right_html_buffers: Vec<Option<RgbF32>> = Vec::with_capacity(spec.right_segments.len());
    let mut right_fg_layers: Vec<Option<PreparedLayer>> =
        Vec::with_capacity(spec.right_segments.len());
    for (i, seg) in spec.right_segments.iter().enumerate() {
        let (rw, rh) = if seg.fullscreen {
            (w, h)
        } else {
            let [top, right, bottom, left] = seg.right_inset_px;
            (
                right_w.saturating_sub(left + right).max(32),
                h.saturating_sub(top + bottom).max(32),
            )
        };
        if let Some(bi) = right_html_idx[i] {
            let bytes = pngs.get(bi).ok_or_else(|| {
                io::Error::other(format!("missing rasterized right html '{}'", seg.id))
            })?;
            let img = image::load_from_memory(bytes)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?
                .into_rgb8();
            right_html_buffers.push(Some(RgbF32::from_rgb_image(&img)));
        } else {
            right_html_buffers.push(None);
        }
        if let Some(bi) = right_fg_html_idx[i] {
            let bytes = pngs.get(bi).ok_or_else(|| {
                io::Error::other(format!("missing rasterized foreground_html '{}'", seg.id))
            })?;
            right_fg_layers.push(Some(RgbaLayer::from_png_bytes(bytes)?.prepare(rw, rh)));
        } else {
            right_fg_layers.push(None);
        }
    }

    // 2. Build FFmpeg encode command (streaming raw RGB24 + optional synchronized audio).
    let total_frames = spec.total_frames();
    let rate = FrameRate::from_fps(spec.fps);
    let fps_arg = rate.ffmpeg_arg();
    let expected_duration_s = total_frames as f64 / spec.fps.max(1.0);
    let dur_arg = format!("{expected_duration_s:.4}");
    let resolved_audio = spec
        .audio_path
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .map(|s| resolve_rel(base_dir, s));
    if let Some(ap) = &resolved_audio {
        if !ap.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("showcase audio_path not found: {}", ap.display()),
            ));
        }
    }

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
        &format!("{w}x{h}"),
        "-r",
        &fps_arg,
        "-i",
        "pipe:0",
    ]);
    if let Some(ap) = &resolved_audio {
        if spec.audio_offset_s < -1e-4 {
            cmd.args(["-ss", &format!("{:.4}", -spec.audio_offset_s)]);
        }
        cmd.args(["-i"]).arg(ap);
    }
    cmd.args([
        "-map",
        "0:v:0",
        "-vf",
        "setsar=1:1",
        "-c:v",
        "libx264",
        "-profile:v",
        "high",
        "-level:v",
        "4.1",
        "-crf",
        &spec.crf.to_string(),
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
        let mut afilters = Vec::new();
        if spec.audio_offset_s > 1e-4 {
            let delay_ms = (spec.audio_offset_s * 1000.0).round() as u64;
            afilters.push(format!("adelay={delay_ms}:all=1"));
        }
        if let Some(lufs) = spec.audio_normalize_lufs {
            afilters.push(format!("loudnorm=I={lufs:.1}:TP=-1.5:LRA=11"));
        }
        if spec.audio_fade_in_s > 1e-3 {
            afilters.push(format!("afade=t=in:st=0:d={:.3}", spec.audio_fade_in_s));
        }
        afilters.push("apad".to_string());
        let fade_out = spec
            .audio_fade_out_s
            .max(0.0)
            .min(expected_duration_s * 0.25);
        if fade_out > 1e-3 {
            let fade_st = (expected_duration_s - fade_out).max(0.0);
            afilters.push(format!("afade=t=out:st={fade_st:.3}:d={fade_out:.3}"));
        }
        afilters.push("aresample=async=1:first_pts=0".to_string());
        cmd.args([
            "-map",
            "1:a:0",
            "-af",
            &afilters.join(","),
            "-t",
            &dur_arg,
            "-c:a",
            "aac",
            "-profile:a",
            "aac_low",
            "-ar",
            "48000",
            "-ac",
            "2",
            "-b:a",
            "256k",
        ]);
    }
    cmd.arg(out_mp4);

    // 3. Stream every segment frame-by-frame into FFmpeg stdin.
    let mut sheet_tiles: Vec<RgbF32> = Vec::with_capacity(spec.right_segments.len());
    let mut global_idx = 0usize;
    let mut prev_tail_frame: Option<RgbF32> = None;

    enum SegmentStream {
        Single(RgbF32),
        Sequence(Vec<RgbF32>),
        VideoPipe {
            pipe: Rgb24FramePipe,
            last: Option<RgbF32>,
        },
    }

    let open_segment_stream = |seg: &ShowcaseRightSegment,
                               html_buf: Option<&RgbF32>,
                               pane_w: usize,
                               pane_h: usize,
                               label: &'static str|
     -> io::Result<SegmentStream> {
        match seg.kind {
            ShowcaseRightKind::Html => {
                Ok(SegmentStream::Single(html_buf.cloned().unwrap_or_else(
                    || fill_solid(pane_w, pane_h, spec.bg_rgb),
                )))
            }
            ShowcaseRightKind::Still => {
                let p = resolve_rel(base_dir, seg.source_path.as_deref().unwrap_or(""));
                let raw = load_rgb_f32(&p)?;
                Ok(SegmentStream::Single(fit_rgb_into_box(
                    &raw,
                    pane_w,
                    pane_h,
                    seg.fit_mode,
                    spec.bg_rgb,
                )))
            }
            ShowcaseRightKind::Frames => {
                let p = resolve_rel(base_dir, seg.source_path.as_deref().unwrap_or(""));
                Ok(SegmentStream::Sequence(load_frame_sequence(&p)?))
            }
            ShowcaseRightKind::Video => {
                let p = resolve_rel(base_dir, seg.source_path.as_deref().unwrap_or(""));
                let (src_w, src_h) = probe_video_dimensions(ffmpeg, &p)?;
                let decode_size = match seg.fit_mode {
                    ComparisonFitMode::Stretch => (pane_w, pane_h),
                    ComparisonFitMode::Contain => {
                        let s = (pane_w as f64 / src_w.max(1) as f64)
                            .min(pane_h as f64 / src_h.max(1) as f64);
                        (
                            ((src_w as f64 * s).round() as usize).clamp(2, pane_w),
                            ((src_h as f64 * s).round() as usize).clamp(2, pane_h),
                        )
                    }
                    ComparisonFitMode::Cover => {
                        let s = (pane_w as f64 / src_w.max(1) as f64)
                            .max(pane_h as f64 / src_h.max(1) as f64);
                        (
                            ((src_w as f64 * s).round() as usize).max(pane_w),
                            ((src_h as f64 * s).round() as usize).max(pane_h),
                        )
                    }
                };
                let max_dec = seg.source_start_frame.saturating_add(seg.frames);
                let mut pipe = Rgb24FramePipe::open(
                    ffmpeg,
                    &p,
                    Some(decode_size),
                    Some(max_dec),
                    None,
                    label,
                )?;
                if seg.source_start_frame > 0 {
                    pipe.skip_frames(seg.source_start_frame)?;
                }
                Ok(SegmentStream::VideoPipe { pipe, last: None })
            }
        }
    };

    let next_stream_frame = |stream: &mut SegmentStream,
                             seg: &ShowcaseRightSegment,
                             local_idx: usize,
                             pane_w: usize,
                             pane_h: usize|
     -> io::Result<RgbF32> {
        match stream {
            SegmentStream::Single(img) => Ok(img.clone()),
            SegmentStream::Sequence(seq) => {
                if seq.is_empty() {
                    Ok(fill_solid(pane_w, pane_h, spec.bg_rgb))
                } else {
                    let idx = seg
                        .source_start_frame
                        .saturating_add(local_idx)
                        .min(seq.len() - 1);
                    Ok(fit_rgb_into_box(
                        &seq[idx],
                        pane_w,
                        pane_h,
                        seg.fit_mode,
                        spec.bg_rgb,
                    ))
                }
            }
            SegmentStream::VideoPipe { pipe, last } => match pipe.next_frame()? {
                Some(f) => {
                    let fitted = fit_rgb_into_box(&f, pane_w, pane_h, seg.fit_mode, spec.bg_rgb);
                    *last = Some(fitted.clone());
                    Ok(fitted)
                }
                None => Ok(last
                    .clone()
                    .unwrap_or_else(|| fill_solid(pane_w, pane_h, spec.bg_rgb))),
            },
        }
    };

    struct LeftCursor {
        seg_idx: usize,
        seg_local: usize,
        stream: Option<SegmentStream>,
        last_frame: Option<RgbF32>,
    }
    let mut left_cursor = LeftCursor {
        seg_idx: 0,
        seg_local: 0,
        stream: None,
        last_frame: None,
    };

    let enc_out = run_command_with_stdin_bounded(
        &mut cmd,
        MEDIA_RENDER_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::render_showcase_video",
        |stdin| {
            for (seg_idx, seg) in spec.right_segments.iter().enumerate() {
                let (pane_x, pane_y, pane_w, pane_h) = if seg.fullscreen {
                    (0usize, 0usize, w, h)
                } else {
                    let [top, right, bottom, left] = seg.right_inset_px;
                    (
                        right_x + left,
                        top,
                        right_w.saturating_sub(left + right).max(32),
                        h.saturating_sub(top + bottom).max(32),
                    )
                };

                let mut stream = open_segment_stream(
                    seg,
                    right_html_buffers[seg_idx].as_ref(),
                    pane_w,
                    pane_h,
                    "cinema::showcase_video_pipe",
                )?;

                let mid_local = seg.frames / 2;
                for local_idx in 0..seg.frames {
                    // Advance streaming left timeline (if present) by 1 frame in lockstep.
                    let streamed_left = if !spec.left_segments.is_empty() {
                        while left_cursor.seg_idx < spec.left_segments.len()
                            && left_cursor.seg_local
                                >= spec.left_segments[left_cursor.seg_idx].frames
                        {
                            if let Some(SegmentStream::VideoPipe { pipe, .. }) =
                                left_cursor.stream.take()
                            {
                                pipe.finish(true)?;
                            }
                            left_cursor.seg_idx += 1;
                            left_cursor.seg_local = 0;
                        }
                        if left_cursor.seg_idx < spec.left_segments.len() {
                            let lseg = &spec.left_segments[left_cursor.seg_idx];
                            if left_cursor.stream.is_none() {
                                left_cursor.stream = Some(open_segment_stream(
                                    lseg,
                                    left_seg_html_buffers[left_cursor.seg_idx].as_ref(),
                                    left_w,
                                    h,
                                    "cinema::showcase_left_pipe",
                                )?);
                            }
                            if let Some(lstream) = left_cursor.stream.as_mut() {
                                let lf = next_stream_frame(
                                    lstream,
                                    lseg,
                                    left_cursor.seg_local,
                                    left_w,
                                    h,
                                )?;
                                left_cursor.last_frame = Some(lf);
                            }
                            left_cursor.seg_local += 1;
                        }
                        left_cursor.last_frame.as_ref()
                    } else {
                        None
                    };

                    let raw_right = next_stream_frame(&mut stream, seg, local_idx, pane_w, pane_h)?;

                    let t = local_idx as f64 / seg.frames.saturating_sub(1).max(1) as f64;
                    let zoom_scale = (seg.zoom_start_scale
                        + seg.zoom_rate * local_idx as f64
                        + seg.push_ease * t * t)
                        .max(0.5);
                    let mut right_img = if (zoom_scale - 1.0).abs() > 1e-6 {
                        zoom_about(
                            &raw_right,
                            zoom_scale as f32,
                            pane_w as f32 * 0.5,
                            pane_h as f32 * 0.5,
                        )
                    } else {
                        raw_right
                    };
                    if seg.backdrop_blur_px > 0.0 || seg.backdrop_dim > 0.0 {
                        let tint = seg.backdrop_tint_rgb.unwrap_or([0.043, 0.039, 0.035]);
                        right_img = apply_living_backdrop(
                            &right_img,
                            seg.backdrop_blur_px,
                            seg.backdrop_dim,
                            tint,
                        );
                    }
                    if let Some(fg_layer) = &right_fg_layers[seg_idx] {
                        let fade = seg.foreground_fade_frames.min(seg.frames / 2);
                        let fg_alpha = if fade == 0 {
                            1.0f32
                        } else {
                            let a_in = if local_idx < fade {
                                (local_idx + 1) as f32 / (fade + 1) as f32
                            } else {
                                1.0
                            };
                            let a_out = if seg.frames - 1 - local_idx < fade {
                                (seg.frames - local_idx) as f32 / (fade + 1) as f32
                            } else {
                                1.0
                            };
                            a_in.min(a_out)
                        };
                        if fg_alpha > 1e-4 {
                            fg_layer.composite_onto(&mut right_img, fg_alpha);
                        }
                    }
                    if seg.overlay_arc_y.is_some() || seg.overlay_parabola.is_some() {
                        apply_telemetry_overlays(
                            &mut right_img,
                            seg.overlay_arc_y,
                            seg.overlay_parabola,
                        );
                    }

                    // Compose frame canvas.
                    let mut canvas = if seg.fullscreen {
                        right_img
                    } else {
                        let mut c = fill_solid(w, h, spec.bg_rgb);
                        if let Some(lf) = streamed_left {
                            blit_rgb(&mut c, lf, 0, 0);
                        }
                        // Static left panel(s) with smooth fade blending on top.
                        for (pi, panel) in spec.left_panels.iter().enumerate() {
                            let a = panel_alpha(panel, global_idx);
                            if a <= 1e-4 {
                                continue;
                            }
                            if let Some(buf) = &left_buffers[pi] {
                                if a >= 0.999 {
                                    blit_rgb(&mut c, buf, 0, 0);
                                } else {
                                    let bw = buf.width.min(left_w);
                                    let bh = buf.height.min(h);
                                    let inv = 1.0 - a;
                                    for y in 0..bh {
                                        for x in 0..bw {
                                            let cur = c.get(x, y);
                                            let src = buf.get(x, y);
                                            c.set(
                                                x,
                                                y,
                                                [
                                                    cur[0] * inv + src[0] * a,
                                                    cur[1] * inv + src[1] * a,
                                                    cur[2] * inv + src[2] * a,
                                                ],
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        // Crisp vertical divider between left workbench and right cinema stage.
                        if divider_px > 0 {
                            for y in 0..h {
                                for dx in 0..divider_px {
                                    if left_w + dx < w {
                                        c.set(left_w + dx, y, spec.divider_rgb);
                                    }
                                }
                            }
                        }
                        blit_rgb(&mut c, &right_img, pane_x, pane_y);
                        c
                    };

                    // Segment transitions (cut / crossfade / fade_black / zoom_dissolve / soft_wipe).
                    let tf = seg.transition_frames.min(seg.frames / 2);
                    if tf > 0 && local_idx < tf {
                        let alpha = (local_idx + 1) as f32 / (tf + 1) as f32;
                        canvas = blend_cinema_transition(
                            prev_tail_frame.as_ref(),
                            &canvas,
                            &seg.transition,
                            alpha,
                        );
                    }
                    if local_idx + 1 == seg.frames {
                        prev_tail_frame = Some(canvas.clone());
                    }

                    // Transparent full-canvas HUD / telemetry overlays.
                    for (panel, layer) in &overlay_layers {
                        let a = panel_alpha(panel, global_idx);
                        if a > 1e-4 {
                            layer.composite_onto(&mut canvas, a);
                        }
                    }

                    // Unified optical cinema finishing (vignette, fine 35mm micro-grain, warm print tint).
                    if let Some(finish) = &spec.film_finish {
                        apply_film_finish(&mut canvas, finish, global_idx);
                    }

                    if sheet_out.is_some() && local_idx == mid_local {
                        let tw = 480usize;
                        let th =
                            ((tw as f64 * h as f64 / w.max(1) as f64).round() as usize).max(120);
                        let mut tile = resize_rgb(&canvas, tw, th);
                        let lbl = format!(
                            "#{:02} {} f={} ({:.1}s)",
                            seg_idx + 1,
                            seg.id,
                            global_idx,
                            global_idx as f64 / spec.fps.max(1.0)
                        );
                        draw_label(&mut tile, 8, 8, &lbl, 1, [1.0, 0.94, 0.2]);
                        sheet_tiles.push(tile);
                    }

                    stdin.write_all(&canvas.to_raw_rgb24())?;
                    global_idx += 1;
                }

                if let SegmentStream::VideoPipe { pipe, .. } = stream {
                    pipe.finish(true)?;
                }
            }
            if let Some(SegmentStream::VideoPipe { pipe, .. }) = left_cursor.stream.take() {
                pipe.finish(true)?;
            }
            Ok(())
        },
    )?;

    if !enc_out.status.success() {
        return Err(io::Error::other(format!(
            "ffmpeg cinema_compose_showcase encode failed: {}",
            format_bounded_stderr(&enc_out.stderr, enc_out.stderr_truncated)
        )));
    }

    if let Some(sheet_path) = sheet_out {
        if !sheet_tiles.is_empty() {
            let cols = sheet_tiles.len().min(4);
            let grid = compose_grid(&sheet_tiles, cols);
            save_rgb_f32(&grid, sheet_path, 90)?;
        }
    }

    let av_qa = probe_av_qa(
        ffprobe,
        out_mp4,
        expected_duration_s,
        resolved_audio.is_some(),
    );
    if av_qa.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(io::Error::other(format!(
            "showcase post-render av_qa failed: {av_qa}"
        )));
    }

    Ok(json!({
        "ok": true,
        "output_path": out_mp4.to_string_lossy(),
        "segments": spec.right_segments.len(),
        "total_frames": global_idx,
        "fps": spec.fps,
        "duration_s": (global_idx as f64 / spec.fps.max(1.0) * 1000.0).round() / 1000.0,
        "width": w,
        "height": h,
        "left_width": left_w,
        "right_width": right_w,
        "audio_muxed": resolved_audio.is_some(),
        "av_qa": av_qa,
        "sheet_path": sheet_out.map(|p| p.to_string_lossy().into_owned()),
    }))
}
