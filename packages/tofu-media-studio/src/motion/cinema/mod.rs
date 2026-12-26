//! Pure-Rust Cinema Director engine for ToFu's video pipeline.
//!
//! Distills and generalizes the cinema-grade production mechanisms proven in
//! `zahT3/china` into reusable, pure-Rust, LLM-callable primitives:
//! - `image_ops`: CIE Lab color space, print-grade transfer, blur/Sobel/Laplacian,
//!   zoom/affine warps, bitmap contact-sheet rendering, and `inspect_image` transforms.
//! - `anchor_lock`: general geometric anchor lock (`convex_arc`, `horizon_line`, `focal_point`).
//! - `flow`: 4-level Gaussian-pyramid Lucas-Kanade dense optical flow + IRLS similarity camera fitter.
//! - `cadence`: drop-frame 30→24 judder & speed-drift detector + 8-tile clip inspection sheet.
//! - `retime`: 3-mode optical-flow retimer (`drop_frame`, `even_speed`, `fill_gaps`) with mandatory self-verification.
//! - `forensics`: reference/self-film quantitative rule extraction, ΔL* cut polarity, FFT saliency, glitch scanner.
//! - `vfx`: 10 deterministic seeded pure-Rust procedural VFX passes.
//! - `cutlist`: immutable versioned cut-list contract (`motion-cutlist-v1`), `prepare_first_frame` SHA-256 binding, changelog diffing, taste rating summarizer.
//! - `compositor`: unified multi-modality compositor, curved anchor-following title typography, contact sheet, A/B comparison video.
//! - `score`: `rustfft` audio stem analyzer (`pick`, `strokes`, `notes`, `cuts`, `arc`) + declarative `motion-audio-v2` multi-bus score renderer.
//! - `budget`: official `media_model_facts.json` cost quotes, approval-token verification, append-only `ledger.jsonl` budget gate.

pub mod anchor_lock;
pub mod budget;
pub mod cadence;
pub mod compare;
pub mod compositor;
pub mod cutlist;
pub mod finish;
pub mod flow;
pub mod forensics;
pub mod image_ops;
pub mod narrated_deck;
pub(super) mod process_utils;
pub mod retime;
pub mod score;
pub mod showcase;
pub mod typography;
pub mod vfx;

#[cfg(test)]
mod cinema_hardening_tests;
#[cfg(test)]
mod cinema_tests;
#[cfg(test)]
mod cinema_upgrade_tests;

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use anchor_lock::{lock_plates_batch, AnchorHint, AnchorMode, PlateLockRecord};
use budget::{build_cost_quote, CostQuoteRequest};
use cadence::check_clip_full;
use compositor::{
    mux_av_video, render_ab_comparison_video_with_options, render_cutlist_preview,
    render_cutlist_video, ComparisonAudioSource, ComparisonFitMode, ComparisonLayout,
    ComparisonOptions,
};
use cutlist::{
    prepare_first_frame, save_versioned_cutlist, summarize_taste_ratings, CandidateRating,
    CinemaCutList,
};
use forensics::{analyze_video_forensics, ShotSpan};
use process_utils::{configure_isolated_process_group, kill_process_group_if_owned};
use retime::{retime_clip_to_dir, RetimeConfig, RetimeMode};
use score::{
    analyze_audio_buffer, load_audio_file, render_score_to_file, AudioAnalyzeMode, ScoreSpec,
};
use showcase::{render_showcase_video, ShowcaseSpec};

/// Matches `tofu_server::motion_subtitles::FRAME_DEADLINE` (120 s) and
/// `tofu_core_rs`'s `AUTO_BACKGROUND_AFTER_S` for `ffprobe` / frame-decode runs.
pub const MEDIA_PROBE_TIMEOUT: Duration = Duration::from_secs(120);
/// Matches `tofu_server::motion_subtitles::BURN_DEADLINE` (1800 s) for
/// `ffmpeg` / `hyperframes` / `blender` render runs.
pub const MEDIA_RENDER_TIMEOUT: Duration = Duration::from_secs(1800);
/// Matches `tofu_core_rs::engine::tools::command::MAX_CAPTURE_BYTES` (512 KiB).
pub(super) const PIPE_CAPTURE_MAX_BYTES: usize = 512 * 1024;
/// Matches `crate::slides::pptx_qa::MAX_UNPACKED_BYTES` (512 MiB, private in
/// `slides/pptx_qa.rs`) so raw RGB24 frame decodes stay bounded without clipping
/// ordinary cinema clips.
pub(super) const RAW_VIDEO_CAPTURE_MAX_BYTES: usize = 512 * 1024 * 1024;
/// Matches `tofu_core_rs::engine::tools::command::REAP_GRACE_MS` (200 ms).
const REAP_GRACE: Duration = Duration::from_millis(200);
/// Matches `tofu_core_rs::engine::tools::command::COMMAND_POLL_MS` (10 ms).
const POLL_INTERVAL: Duration = Duration::from_millis(10);

pub(super) struct BoundedCommandOutput {
    pub(super) status: ExitStatus,
    pub(super) stdout: Vec<u8>,
    /// Bytes within the capture limit, including any discarded by the collector.
    pub(super) stdout_bytes: usize,
    pub(super) stderr: Vec<u8>,
    pub(super) stdout_truncated: bool,
    pub(super) stderr_truncated: bool,
}

#[derive(Default)]
struct PipeOutput {
    data: Vec<u8>,
    bytes: usize,
    truncated: bool,
}

fn append_bytes(out: &mut Vec<u8>, _offset: usize, chunk: &[u8]) {
    out.extend_from_slice(chunk);
}

fn read_pipe_bounded_and_drain(
    mut reader: impl Read,
    max_bytes: usize,
    mut collect: impl FnMut(&mut Vec<u8>, usize, &[u8]),
) -> io::Result<PipeOutput> {
    let mut out = PipeOutput::default();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let take = n.min(max_bytes - out.bytes);
                if take > 0 {
                    collect(&mut out.data, out.bytes, &buf[..take]);
                    out.bytes += take;
                }
                out.truncated |= take < n;
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(out)
}

struct PipeReader {
    handle: JoinHandle<()>,
    rx: Receiver<io::Result<PipeOutput>>,
}

impl PipeReader {
    fn spawn(
        reader: impl Read + Send + 'static,
        max_bytes: usize,
        collect: impl FnMut(&mut Vec<u8>, usize, &[u8]) + Send + 'static,
    ) -> io::Result<Self> {
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::Builder::new().spawn(move || {
            let _ = tx.send(read_pipe_bounded_and_drain(reader, max_bytes, collect));
        })?;
        Ok(Self { handle, rx })
    }

    fn join_until(self, deadline: Instant, context: &str, label: &str) -> io::Result<PipeOutput> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let received = if remaining.is_zero() {
            self.rx.try_recv().map_err(|err| match err {
                TryRecvError::Empty => RecvTimeoutError::Timeout,
                TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
            })
        } else {
            self.rx.recv_timeout(remaining)
        };
        match received {
            Ok(value) => {
                let _ = self.handle.join();
                value
            }
            Err(RecvTimeoutError::Disconnected) => {
                let _ = self.handle.join();
                Err(io::Error::other(format!(
                    "{context}: {label} reader disconnected"
                )))
            }
            Err(RecvTimeoutError::Timeout) => {
                eprintln!(
                    "tofu-media-studio {context}: detached blocked {label} reader after reap grace elapsed"
                );
                drop(self.handle);
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("{context}: {label} reader timed out"),
                ))
            }
        }
    }
}

fn reap_child_bounded(child: &mut Child, context: &str) {
    let deadline = Instant::now() + REAP_GRACE;
    loop {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    eprintln!(
                        "tofu-media-studio {context}: child pid={} did not exit within {}ms after kill; leaving unreaped",
                        child.id(),
                        REAP_GRACE.as_millis()
                    );
                    return;
                }
                thread::sleep(remaining.min(POLL_INTERVAL));
            }
        }
    }
}

pub(super) fn format_bounded_stderr(stderr: &[u8], truncated: bool) -> String {
    let suffix = if truncated { " [truncated]" } else { "" };
    format!("{}{suffix}", String::from_utf8_lossy(stderr).trim())
}

fn wait_child_until(
    child: &mut Child,
    deadline: Instant,
    timeout: Duration,
    context: &str,
) -> io::Result<ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    kill_process_group_if_owned(child.id());
                    let _ = child.kill();
                    reap_child_bounded(child, context);
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{context} timed out after {}ms", timeout.as_millis()),
                    ));
                }
                thread::sleep(remaining.min(POLL_INTERVAL));
            }
            Err(err) => {
                kill_process_group_if_owned(child.id());
                let _ = child.kill();
                reap_child_bounded(child, context);
                return Err(err);
            }
        }
    }
}

struct KillOnDropChild {
    child: Child,
    context: String,
    armed: bool,
}

impl KillOnDropChild {
    fn new(child: Child, context: String) -> Self {
        Self {
            child,
            context,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }

    fn terminate(&mut self) {
        if self.armed {
            self.armed = false;
            kill_process_group_if_owned(self.child.id());
            let _ = self.child.kill();
            reap_child_bounded(&mut self.child, &self.context);
        }
    }
}

impl Drop for KillOnDropChild {
    fn drop(&mut self) {
        self.terminate();
    }
}

enum ChildControl {
    Finish,
    Abort,
}

/// RAII guard for a subprocess with piped stdin, discarded stdout, and
/// concurrently drained bounded stderr.
///
/// A watcher thread enforces `timeout` even while the caller is blocked writing
/// to stdin, killing and reaping the child so stdin unblocks with `BrokenPipe`
/// and `finish()` returns `TimedOut`. Dropping before `finish()` closes stdin,
/// kills and reaps the child, and joins or detaches `stderr` within `REAP_GRACE`.
pub(super) struct StderrBoundedChild {
    stdin: Option<ChildStdin>,
    ctrl_tx: Option<SyncSender<ChildControl>>,
    res_rx: Option<Receiver<io::Result<ExitStatus>>>,
    watcher: Option<JoinHandle<()>>,
    stderr_reader: Option<PipeReader>,
    child_pid: u32,
    deadline: Instant,
    context: String,
}

impl StderrBoundedChild {
    pub(super) fn spawn(
        cmd: &mut Command,
        timeout: Duration,
        max_stderr_bytes: usize,
        context: &str,
    ) -> io::Result<Self> {
        configure_isolated_process_group(cmd);
        let child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()?;
        let child_pid = child.id();
        let mut guarded = KillOnDropChild::new(child, context.to_string());
        let Some(stdin) = guarded.child.stdin.take() else {
            return Err(io::Error::other("missing piped stdin"));
        };
        let Some(stderr_pipe) = guarded.child.stderr.take() else {
            drop(stdin);
            return Err(io::Error::other("missing piped stderr"));
        };
        let stderr_reader = match PipeReader::spawn(stderr_pipe, max_stderr_bytes, append_bytes) {
            Ok(reader) => reader,
            Err(err) => {
                drop(stdin);
                return Err(err);
            }
        };

        let deadline = Instant::now() + timeout;
        let (ctrl_tx, ctrl_rx) = mpsc::sync_channel::<ChildControl>(1);
        let (res_tx, res_rx) = mpsc::sync_channel::<io::Result<ExitStatus>>(1);
        let watcher = match thread::Builder::new().spawn(move || {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let signal = if remaining.is_zero() {
                ctrl_rx.try_recv().map_err(|err| match err {
                    TryRecvError::Empty => RecvTimeoutError::Timeout,
                    TryRecvError::Disconnected => RecvTimeoutError::Disconnected,
                })
            } else {
                ctrl_rx.recv_timeout(remaining)
            };
            let outcome = match signal {
                Ok(ChildControl::Finish) => {
                    let res =
                        wait_child_until(&mut guarded.child, deadline, timeout, &guarded.context);
                    guarded.disarm();
                    res
                }
                Ok(ChildControl::Abort) | Err(RecvTimeoutError::Disconnected) => {
                    let msg = format!("{} aborted", guarded.context);
                    guarded.terminate();
                    Err(io::Error::other(msg))
                }
                Err(RecvTimeoutError::Timeout) => match guarded.child.try_wait() {
                    Ok(Some(status)) => {
                        guarded.disarm();
                        Ok(status)
                    }
                    Ok(None) => {
                        let msg = format!(
                            "{} timed out after {}ms",
                            guarded.context,
                            timeout.as_millis()
                        );
                        guarded.terminate();
                        Err(io::Error::new(io::ErrorKind::TimedOut, msg))
                    }
                    Err(err) => {
                        guarded.terminate();
                        Err(err)
                    }
                },
            };
            let _ = res_tx.send(outcome);
        }) {
            Ok(handle) => handle,
            Err(err) => {
                drop(stdin);
                let _ = stderr_reader.join_until(Instant::now() + REAP_GRACE, context, "stderr");
                return Err(err);
            }
        };

        Ok(Self {
            stdin: Some(stdin),
            ctrl_tx: Some(ctrl_tx),
            res_rx: Some(res_rx),
            watcher: Some(watcher),
            stderr_reader: Some(stderr_reader),
            child_pid,
            deadline,
            context: context.to_string(),
        })
    }

    pub(super) fn stdin_mut(&mut self) -> Option<&mut ChildStdin> {
        self.stdin.as_mut()
    }

    pub(super) fn finish(mut self) -> io::Result<BoundedCommandOutput> {
        drop(self.stdin.take());
        if let Some(ctrl_tx) = self.ctrl_tx.take() {
            let _ = ctrl_tx.try_send(ChildControl::Finish);
        }
        let status_res = match self.res_rx.take() {
            Some(rx) => rx.recv().unwrap_or_else(|_| {
                Err(io::Error::other(format!(
                    "{} watcher exited unexpectedly",
                    self.context
                )))
            }),
            None => Err(io::Error::other(format!(
                "{} already finished",
                self.context
            ))),
        };
        if let Some(handle) = self.watcher.take() {
            let _ = handle.join();
        }
        let stderr_reader = self.stderr_reader.take();
        match status_res {
            Ok(status) => {
                let stderr = match stderr_reader {
                    Some(reader) => {
                        let join_deadline = self.deadline.min(Instant::now() + REAP_GRACE);
                        match reader.join_until(join_deadline, &self.context, "stderr") {
                            Ok(pipe) => pipe,
                            Err(err) => {
                                kill_process_group_if_owned(self.child_pid);
                                return Err(err);
                            }
                        }
                    }
                    None => PipeOutput::default(),
                };
                Ok(BoundedCommandOutput {
                    status,
                    stdout: Vec::new(),
                    stdout_bytes: 0,
                    stderr: stderr.data,
                    stdout_truncated: false,
                    stderr_truncated: stderr.truncated,
                })
            }
            Err(err) => {
                kill_process_group_if_owned(self.child_pid);
                if let Some(reader) = stderr_reader {
                    let _ = reader.join_until(Instant::now() + REAP_GRACE, &self.context, "stderr");
                }
                Err(err)
            }
        }
    }
}

impl Drop for StderrBoundedChild {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(ctrl_tx) = self.ctrl_tx.take() {
            let _ = ctrl_tx.try_send(ChildControl::Abort);
        }
        drop(self.res_rx.take());
        if let Some(handle) = self.watcher.take() {
            let _ = handle.join();
        }
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join_until(Instant::now() + REAP_GRACE, &self.context, "stderr");
        }
    }
}

struct TrackingStdin<'a> {
    inner: &'a mut ChildStdin,
    broken_pipe: bool,
}

impl Write for TrackingStdin<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let res = self.inner.write(buf);
        if let Err(ref err) = res {
            if err.kind() == io::ErrorKind::BrokenPipe {
                self.broken_pipe = true;
            }
        }
        res
    }

    fn flush(&mut self) -> io::Result<()> {
        let res = self.inner.flush();
        if let Err(ref err) = res {
            if err.kind() == io::ErrorKind::BrokenPipe {
                self.broken_pipe = true;
            }
        }
        res
    }
}

pub(super) fn run_command_with_stdin_bounded<F>(
    cmd: &mut Command,
    timeout: Duration,
    max_stderr_bytes: usize,
    context: &str,
    write_stdin: F,
) -> io::Result<BoundedCommandOutput>
where
    F: FnOnce(&mut dyn Write) -> io::Result<()>,
{
    let mut child = StderrBoundedChild::spawn(cmd, timeout, max_stderr_bytes, context)?;
    let (write_res, saw_broken_pipe) = {
        let Some(stdin) = child.stdin_mut() else {
            return Err(io::Error::other("missing piped stdin"));
        };
        let mut tracked = TrackingStdin {
            inner: stdin,
            broken_pipe: false,
        };
        let res = write_stdin(&mut tracked);
        (res, tracked.broken_pipe)
    };
    match write_res {
        Ok(()) => child.finish(),
        Err(err) if saw_broken_pipe && err.kind() == io::ErrorKind::BrokenPipe => {
            let out = child.finish()?;
            let stderr = format_bounded_stderr(&out.stderr, out.stderr_truncated);
            let msg = if stderr.is_empty() {
                format!(
                    "{context} stdin closed early (status {:?})",
                    out.status.code()
                )
            } else {
                format!(
                    "{context} stdin closed early (status {:?}): {stderr}",
                    out.status.code()
                )
            };
            Err(io::Error::new(io::ErrorKind::BrokenPipe, msg))
        }
        Err(err) => Err(err),
    }
}

pub(super) fn run_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    context: &str,
) -> io::Result<BoundedCommandOutput> {
    run_command_bounded_with_stdout(
        cmd,
        timeout,
        max_stdout_bytes,
        max_stderr_bytes,
        context,
        append_bytes,
    )
}

fn run_command_bounded_with_stdout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
    max_stderr_bytes: usize,
    context: &str,
    collect: impl FnMut(&mut Vec<u8>, usize, &[u8]) + Send + 'static,
) -> io::Result<BoundedCommandOutput> {
    configure_isolated_process_group(cmd);
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let child_pid = child.id();
    let mut guarded = KillOnDropChild::new(child, context.to_string());
    let stdout_pipe = guarded
        .child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing piped stdout"))?;
    let stderr_pipe = guarded
        .child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing piped stderr"))?;
    let stdout_reader = PipeReader::spawn(stdout_pipe, max_stdout_bytes, collect)?;
    let stderr_reader = match PipeReader::spawn(stderr_pipe, max_stderr_bytes, append_bytes) {
        Ok(reader) => reader,
        Err(err) => {
            guarded.terminate();
            let _ = stdout_reader.join_until(Instant::now() + REAP_GRACE, context, "stdout");
            return Err(err);
        }
    };

    let deadline = Instant::now() + timeout;
    let status_res = wait_child_until(&mut guarded.child, deadline, timeout, context);
    guarded.disarm();

    match status_res {
        Ok(status) => {
            let join_deadline = deadline.min(Instant::now() + REAP_GRACE);
            let stdout = stdout_reader.join_until(join_deadline, context, "stdout");
            let stderr = stderr_reader.join_until(join_deadline, context, "stderr");
            if stdout.is_err() || stderr.is_err() {
                kill_process_group_if_owned(child_pid);
            }
            let (stdout, stderr) = (stdout?, stderr?);
            Ok(BoundedCommandOutput {
                status,
                stdout: stdout.data,
                stdout_bytes: stdout.bytes,
                stderr: stderr.data,
                stdout_truncated: stdout.truncated,
                stderr_truncated: stderr.truncated,
            })
        }
        Err(err) => {
            kill_process_group_if_owned(child_pid);
            let join_deadline = Instant::now() + REAP_GRACE;
            let _ = stdout_reader.join_until(join_deadline, context, "stdout");
            let _ = stderr_reader.join_until(join_deadline, context, "stderr");
            Err(err)
        }
    }
}

/// Resolve a host binary from explicit override, env var, or `PATH`.
pub fn resolve_binary(explicit: Option<&str>, env_var: &str, name: &str) -> Option<PathBuf> {
    if let Some(p) = explicit.filter(|s| !s.trim().is_empty()) {
        let pb = PathBuf::from(p);
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(p) = std::env::var(env_var) {
        let pb = PathBuf::from(p.trim());
        if pb.is_file() {
            return Some(pb);
        }
    }
    if let Ok(path_env) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_env) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for env_key in ["TOFU_DATA_DIR", "TOFU_DATA_ROOT"] {
        if let Ok(data_dir) = std::env::var(env_key) {
            let trimmed = data_dir.trim();
            if !trimmed.is_empty() {
                let cand = PathBuf::from(trimmed)
                    .join("motion_video")
                    .join("bin")
                    .join(name);
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let cand = cwd.join("data").join("motion_video").join("bin").join(name);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

/// Guarded optional headless Blender 3D frame-sequence adapter (`blender -b --factory-startup`).
/// Validates that `blender` is installed and writes rendered PNG frames into `output_dir`.
pub fn cinema_blender_render(
    script_path: &Path,
    output_dir: &Path,
    blend_file: Option<&Path>,
    extra_args: &[String],
    blender_override: Option<&str>,
) -> io::Result<Value> {
    let blender = resolve_binary(blender_override, "TOFU_BLENDER_PATH", "blender").ok_or_else(
        || {
            io::Error::new(
                io::ErrorKind::NotFound,
                "blender binary not found on PATH or TOFU_BLENDER_PATH; install Blender or use procedural_vfx / html_motion / I2V modalities",
            )
        },
    )?;
    if !script_path.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("blender python script not found: {}", script_path.display()),
        ));
    }
    std::fs::create_dir_all(output_dir)?;

    let mut cmd = Command::new(&blender);
    cmd.args(["-b", "--factory-startup"]);
    if let Some(blend) = blend_file {
        cmd.arg(blend);
    }
    cmd.arg("--python").arg(script_path);
    cmd.arg("--")
        .arg("--output-dir")
        .arg(output_dir)
        .args(extra_args);

    let out = run_command_bounded(
        &mut cmd,
        MEDIA_RENDER_TIMEOUT,
        PIPE_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema_blender_render",
    )?;
    if !out.status.success() {
        let suffix = if out.stderr_truncated {
            " [truncated]"
        } else {
            ""
        };
        return Err(io::Error::other(format!(
            "blender headless render failed (status {:?}): {}{suffix}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let mut frame_files: Vec<String> = std::fs::read_dir(output_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .and_then(|ext| ext.to_str())
                .map(|ext| matches!(ext.to_ascii_lowercase().as_str(), "png" | "jpg" | "jpeg"))
                .unwrap_or(false)
        })
        .map(|e| e.path().to_string_lossy().into_owned())
        .collect();
    frame_files.sort();

    Ok(json!({
        "ok": true,
        "blender": blender.to_string_lossy(),
        "output_dir": output_dir.to_string_lossy(),
        "frame_count": frame_files.len(),
        "first_frame": frame_files.first(),
        "last_frame": frame_files.last(),
    }))
}

fn require_str<'a>(payload: &'a Value, key: &str) -> Result<&'a str, String> {
    payload
        .get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| format!("missing required string field '{key}'"))
}

fn require_ffmpeg(payload: &Value) -> Result<PathBuf, String> {
    resolve_binary(
        payload.get("ffmpeg_path").and_then(Value::as_str),
        "TOFU_FFMPEG_PATH",
        "ffmpeg",
    )
    .or_else(|| resolve_binary(None, "TOFU_FFMPEG", "ffmpeg"))
    .ok_or_else(|| {
        "ffmpeg binary not found on PATH, TOFU_FFMPEG_PATH, or TOFU_FFMPEG (pass ffmpeg_path explicitly if installed elsewhere)".to_string()
    })
}

fn optional_ffprobe(payload: &Value) -> Option<PathBuf> {
    resolve_binary(
        payload.get("ffprobe_path").and_then(Value::as_str),
        "TOFU_FFPROBE_PATH",
        "ffprobe",
    )
    .or_else(|| resolve_binary(None, "TOFU_FFPROBE", "ffprobe"))
}

fn parse_anchor_mode(payload: &Value) -> AnchorMode {
    payload
        .get("anchor_mode")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or(AnchorMode::ConvexArc)
}

/// Unified JSON dispatcher for all Cinema Director operations.
/// Used by both `tofu-core-rs` native cinema tools and `DomainKind::MediaStudio`.
pub fn dispatch_cinema_op(op: &str, payload: &Value) -> Result<Value, String> {
    match op {
        "cinema_analyze_reference" | "analyze_reference" => {
            let ffmpeg = require_ffmpeg(payload)?;
            let video_path = PathBuf::from(require_str(payload, "video_path")?);
            let fps = payload.get("fps").and_then(Value::as_f64).unwrap_or(24.0);
            let anchor_mode = parse_anchor_mode(payload);
            let target_y = payload.get("target_y").and_then(Value::as_f64);
            let explicit_shots: Option<Vec<ShotSpan>> = payload
                .get("shots")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let rules_out = payload
                .get("rules_out")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let sheet_out = payload
                .get("lines_sheet_out")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            analyze_video_forensics(
                &ffmpeg,
                &video_path,
                fps,
                explicit_shots.as_deref(),
                anchor_mode,
                target_y,
                rules_out.as_deref(),
                sheet_out.as_deref(),
            )
            .map_err(|e| format!("cinema_analyze_reference failed: {e}"))
        }

        "cinema_lock_anchor" | "lock_anchor" => {
            let plates_arr = payload
                .get("plates")
                .and_then(Value::as_array)
                .ok_or_else(|| {
                    "missing required array field 'plates' ([{name, path}])".to_string()
                })?;
            let mut plates = Vec::with_capacity(plates_arr.len());
            for entry in plates_arr {
                let name = entry
                    .get("name")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "each plate requires 'name'".to_string())?;
                let path = entry
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "each plate requires 'path'".to_string())?;
                plates.push((name.to_string(), PathBuf::from(path)));
            }
            let mode = parse_anchor_mode(payload);
            let canvas_w = payload
                .get("canvas_w")
                .and_then(Value::as_u64)
                .unwrap_or(1920) as usize;
            let canvas_h = payload
                .get("canvas_h")
                .and_then(Value::as_u64)
                .unwrap_or(1080) as usize;
            let target_x = payload
                .get("target_x")
                .and_then(Value::as_f64)
                .unwrap_or(0.5);
            let target_y = payload
                .get("target_y")
                .and_then(Value::as_f64)
                .unwrap_or(0.505);
            let sag_target = payload
                .get("sag_target")
                .and_then(Value::as_f64)
                .unwrap_or(0.14);
            let max_scale = payload
                .get("max_scale")
                .and_then(Value::as_f64)
                .unwrap_or(1.55);
            let hints: BTreeMap<String, AnchorHint> = payload
                .get("hints")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let lock_json_out = PathBuf::from(require_str(payload, "lock_json_out")?);
            let sheet_out = payload
                .get("sheet_out")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            lock_plates_batch(
                &plates,
                mode,
                canvas_w,
                canvas_h,
                target_x,
                target_y,
                sag_target,
                max_scale,
                &hints,
                &lock_json_out,
                sheet_out.as_deref(),
            )
            .map_err(|e| format!("cinema_lock_anchor failed: {e}"))
        }

        "cinema_prepare_first_frame" | "prepare_first_frame" => {
            let plate_path = PathBuf::from(require_str(payload, "plate_path")?);
            let lock_json_path = PathBuf::from(require_str(payload, "lock_json_path")?);
            let plate_name = require_str(payload, "plate_name")?;
            let out_path = PathBuf::from(require_str(payload, "out_path")?);
            let out_w = payload.get("width").and_then(Value::as_u64).unwrap_or(1920) as usize;
            let out_h = payload
                .get("height")
                .and_then(Value::as_u64)
                .unwrap_or(1080) as usize;
            let target_x = payload
                .get("target_x")
                .and_then(Value::as_f64)
                .unwrap_or(0.5);
            let target_y = payload
                .get("target_y")
                .and_then(Value::as_f64)
                .unwrap_or(0.505);
            let shift_only = payload
                .get("shift_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let raw = std::fs::read(&lock_json_path)
                .map_err(|e| format!("failed to read lock_json_path: {e}"))?;
            let records: BTreeMap<String, PlateLockRecord> =
                serde_json::from_slice(&raw).map_err(|e| format!("invalid lock.json: {e}"))?;
            let rec = records.get(plate_name).ok_or_else(|| {
                format!(
                    "plate '{plate_name}' not found in {}",
                    lock_json_path.display()
                )
            })?;
            prepare_first_frame(
                &plate_path,
                rec,
                out_w,
                out_h,
                target_x,
                target_y,
                shift_only,
                &out_path,
            )
            .map_err(|e| format!("cinema_prepare_first_frame failed: {e}"))
        }

        "cinema_check_clip" | "check_clip" => {
            let clip_path = PathBuf::from(require_str(payload, "clip_path")?);
            let ffmpeg = if clip_path.is_dir() {
                PathBuf::from("ffmpeg")
            } else {
                require_ffmpeg(payload)?
            };
            let anchor_mode = parse_anchor_mode(payload);
            let target_y = payload
                .get("target_y")
                .and_then(Value::as_f64)
                .unwrap_or(0.505);
            let crest_window: [f64; 2] = payload
                .get("crest_window")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or([0.30, 0.72]);
            let sheet_out = payload
                .get("sheet_out")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            check_clip_full(
                &ffmpeg,
                &clip_path,
                anchor_mode,
                target_y,
                crest_window,
                sheet_out.as_deref(),
            )
            .map_err(|e| format!("cinema_check_clip failed: {e}"))
        }

        "cinema_retime_clip" | "retime_clip" => {
            let ffmpeg = require_ffmpeg(payload)?;
            let video_path = PathBuf::from(require_str(payload, "video_path")?);
            let out_dir = PathBuf::from(require_str(payload, "out_dir")?);
            let mode: RetimeMode = payload
                .get("mode")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(RetimeMode::DropFrame);
            let cfg = RetimeConfig {
                mode,
                first_frame: payload
                    .get("first_frame")
                    .or_else(|| payload.get("start_frame"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                count: payload
                    .get("count")
                    .or_else(|| payload.get("target_frames"))
                    .and_then(Value::as_u64)
                    .unwrap_or(24) as usize,
                jump_frame_mod4: payload
                    .get("jump_frame_mod4")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize),
                band: payload
                    .get("band")
                    .and_then(|v| serde_json::from_value(v.clone()).ok()),
                speed_px_per_frame: payload.get("speed_px_per_frame").and_then(Value::as_f64),
                output_width: payload
                    .get("output_width")
                    .or_else(|| payload.get("out_width"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                output_height: payload
                    .get("output_height")
                    .or_else(|| payload.get("out_height"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                apply_grade: payload
                    .get("apply_grade")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            };
            retime_clip_to_dir(&ffmpeg, &video_path, &out_dir, &cfg)
                .map_err(|e| format!("cinema_retime_clip failed: {e}"))
        }

        "cinema_render_cutlist" | "render_cutlist" => {
            let cutlist: CinemaCutList = if let Some(path) =
                payload.get("cutlist_path").and_then(Value::as_str)
            {
                let bytes =
                    std::fs::read(path).map_err(|e| format!("failed to read cutlist_path: {e}"))?;
                serde_json::from_slice(&bytes).map_err(|e| format!("invalid cutlist JSON: {e}"))?
            } else if let Some(obj) = payload.get("cutlist") {
                serde_json::from_value(obj.clone())
                    .map_err(|e| format!("invalid cutlist payload: {e}"))?
            } else {
                return Err("missing required 'cutlist_path' or inline 'cutlist'".to_string());
            };

            let base_dir = payload
                .get("base_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));

            let locks: BTreeMap<String, PlateLockRecord> =
                if let Some(lp) = payload.get("lock_json_path").and_then(Value::as_str) {
                    let raw = std::fs::read(lp)
                        .map_err(|e| format!("failed to read lock_json_path: {e}"))?;
                    serde_json::from_slice(&raw).map_err(|e| format!("invalid lock.json: {e}"))?
                } else {
                    BTreeMap::new()
                };

            let save_receipt = if let Some(project_dir) =
                payload.get("save_version_dir").and_then(Value::as_str)
            {
                let reason = payload
                    .get("change_reason")
                    .and_then(Value::as_str)
                    .unwrap_or("cutlist render");
                Some(
                    save_versioned_cutlist(Path::new(project_dir), &cutlist, reason)
                        .map_err(|e| format!("save_versioned_cutlist failed: {e}"))?,
                )
            } else {
                None
            };

            let sheet_out = payload
                .get("sheet_out")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let sheet_only = payload
                .get("sheet_only")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let ffmpeg_opt = resolve_binary(
                payload.get("ffmpeg_path").and_then(Value::as_str),
                "TOFU_FFMPEG_PATH",
                "ffmpeg",
            );

            let mut res = if sheet_only || payload.get("out_mp4").is_none() {
                render_cutlist_preview(
                    &cutlist,
                    &locks,
                    &base_dir,
                    ffmpeg_opt.as_deref(),
                    sheet_out.as_deref(),
                    None,
                )
                .map_err(|e| format!("cinema_render_cutlist failed: {e}"))?
            } else {
                let ffmpeg = require_ffmpeg(payload)?;
                let out_mp4 = PathBuf::from(require_str(payload, "out_mp4")?);
                let crf = payload.get("crf").and_then(Value::as_u64).unwrap_or(18) as u8;
                render_cutlist_video(
                    &ffmpeg,
                    &cutlist,
                    &locks,
                    &base_dir,
                    &out_mp4,
                    sheet_out.as_deref(),
                    crf,
                )
                .map_err(|e| format!("cinema_render_cutlist failed: {e}"))?
            };

            if let (Some(obj), Some(sr)) = (res.as_object_mut(), save_receipt) {
                obj.insert("version_snapshot".into(), sr);
            }
            Ok(res)
        }

        "cinema_compare_versions" | "compare_versions" => {
            let ffmpeg = require_ffmpeg(payload)?;
            let ffprobe = optional_ffprobe(payload);
            let prev = PathBuf::from(require_str(payload, "prev_video")?);
            let curr = PathBuf::from(require_str(payload, "curr_video")?);
            let out_mp4 = PathBuf::from(require_str(payload, "out_mp4")?);
            let prev_label = payload
                .get("prev_label")
                .and_then(Value::as_str)
                .unwrap_or("PREV");
            let curr_label = payload
                .get("curr_label")
                .and_then(Value::as_str)
                .unwrap_or("CURR");
            let layout: ComparisonLayout = payload
                .get("layout")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(ComparisonLayout::Stacked);
            let default_w = match layout {
                ComparisonLayout::SideBySide => 1920u64,
                ComparisonLayout::Stacked => 960u64,
            };
            let width = payload
                .get("width")
                .and_then(Value::as_u64)
                .unwrap_or(default_w) as usize;
            let height = payload
                .get("height")
                .and_then(Value::as_u64)
                .unwrap_or(1080) as usize;
            let fps = payload.get("fps").and_then(Value::as_f64).unwrap_or(24.0);
            let default_fit = match layout {
                ComparisonLayout::SideBySide => ComparisonFitMode::Contain,
                ComparisonLayout::Stacked => ComparisonFitMode::Stretch,
            };
            let fit_mode: ComparisonFitMode = payload
                .get("fit_mode")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(default_fit);
            let audio_from: ComparisonAudioSource = payload
                .get("audio_from")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(ComparisonAudioSource::None);
            let audio_path = payload
                .get("audio_path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let bg_rgb: [f32; 3] = payload
                .get("bg_rgb")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or([0.04, 0.05, 0.08]);
            let opts = ComparisonOptions {
                layout,
                split_ratio: payload
                    .get("split_ratio")
                    .and_then(Value::as_f64)
                    .unwrap_or(0.5),
                fit_mode,
                show_motion_bars: payload
                    .get("show_motion_bars")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                show_labels: payload
                    .get("show_labels")
                    .and_then(Value::as_bool)
                    .unwrap_or(true),
                divider_px: payload
                    .get("divider_px")
                    .and_then(Value::as_u64)
                    .unwrap_or(2) as usize,
                bg_rgb,
                audio_path,
                audio_from,
                crf: payload.get("crf").and_then(Value::as_u64).unwrap_or(18) as u8,
            };
            render_ab_comparison_video_with_options(
                &ffmpeg,
                ffprobe.as_deref(),
                &prev,
                &curr,
                prev_label,
                curr_label,
                &out_mp4,
                width,
                height,
                fps,
                &opts,
            )
            .map_err(|e| format!("cinema_compare_versions failed: {e}"))
        }

        "cinema_compose_showcase" | "compose_showcase" => {
            let ffmpeg = require_ffmpeg(payload)?;
            let ffprobe = optional_ffprobe(payload);
            let spec: ShowcaseSpec =
                if let Some(path) = payload.get("spec_path").and_then(Value::as_str) {
                    let bytes = std::fs::read(path)
                        .map_err(|e| format!("failed to read spec_path: {e}"))?;
                    serde_json::from_slice(&bytes)
                        .map_err(|e| format!("invalid ShowcaseSpec JSON: {e}"))?
                } else if let Some(obj) = payload.get("spec") {
                    serde_json::from_value(obj.clone())
                        .map_err(|e| format!("invalid ShowcaseSpec payload: {e}"))?
                } else {
                    return Err("missing required 'spec_path' or inline 'spec'".to_string());
                };
            let out_mp4 = PathBuf::from(require_str(payload, "out_mp4")?);
            let base_dir = payload
                .get("base_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let sheet_out = payload
                .get("sheet_out")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            render_showcase_video(
                &ffmpeg,
                ffprobe.as_deref(),
                &spec,
                &base_dir,
                &out_mp4,
                sheet_out.as_deref(),
            )
            .map_err(|e| format!("cinema_compose_showcase failed: {e}"))
        }

        "cinema_audio_analyze" | "audio_analyze" => {
            let audio_path = PathBuf::from(require_str(payload, "audio_path")?);
            let mode_str = payload
                .get("mode")
                .and_then(Value::as_str)
                .unwrap_or("pick");
            let fps = payload.get("fps").and_then(Value::as_f64).unwrap_or(24.0);
            let ffmpeg_opt = resolve_binary(
                payload.get("ffmpeg_path").and_then(Value::as_str),
                "TOFU_FFMPEG_PATH",
                "ffmpeg",
            );
            let buf = load_audio_file(&audio_path, ffmpeg_opt.as_deref(), None)
                .map_err(|e| format!("cinema_audio_analyze failed to load audio: {e}"))?;
            if mode_str == "fft_bands" {
                let bands = payload
                    .get("bands")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize)
                    .unwrap_or(28);
                let total_frames = payload
                    .get("total_frames")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let val = finish::extract_frame_fft_bands(&buf, fps, bands, total_frames);
                if let Some(out_json) = payload
                    .get("out_json")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    let out_path = PathBuf::from(out_json);
                    if let Some(parent) = out_path.parent() {
                        std::fs::create_dir_all(parent)
                            .map_err(|e| format!("failed to create out_json dir: {e}"))?;
                    }
                    let encoded = serde_json::to_vec(&val)
                        .map_err(|e| format!("failed to encode fft json: {e}"))?;
                    std::fs::write(&out_path, encoded)
                        .map_err(|e| format!("failed to write fft json: {e}"))?;
                    return Ok(json!({
                        "ok": true,
                        "mode": "fft_bands",
                        "fps": val["fps"],
                        "bands": val["bands"],
                        "frames": val["frames"],
                        "out_json": out_path.to_string_lossy(),
                    }));
                }
                return Ok(val);
            }
            let mode: AudioAnalyzeMode = payload
                .get("mode")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or(AudioAnalyzeMode::Pick);
            let title_drop_s = payload.get("title_drop_s").and_then(Value::as_f64);
            let cut_ts: Option<Vec<f64>> = payload
                .get("cut_timestamps_s")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            Ok(analyze_audio_buffer(
                &buf,
                mode,
                cut_ts.as_deref(),
                fps,
                title_drop_s,
            ))
        }

        "cinema_score_render" | "score_render" => {
            let spec: ScoreSpec =
                if let Some(path) = payload.get("spec_path").and_then(Value::as_str) {
                    let bytes = std::fs::read(path)
                        .map_err(|e| format!("failed to read spec_path: {e}"))?;
                    serde_json::from_slice(&bytes)
                        .map_err(|e| format!("invalid ScoreSpec JSON: {e}"))?
                } else if let Some(obj) = payload.get("spec") {
                    serde_json::from_value(obj.clone())
                        .map_err(|e| format!("invalid ScoreSpec payload: {e}"))?
                } else {
                    return Err("missing required 'spec_path' or inline 'spec'".to_string());
                };
            let out_wav = PathBuf::from(require_str(payload, "out_wav")?);
            let base_dir = payload
                .get("base_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let stems_dir = payload
                .get("stems_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let ffmpeg_opt = resolve_binary(
                payload.get("ffmpeg_path").and_then(Value::as_str),
                "TOFU_FFMPEG_PATH",
                "ffmpeg",
            );
            render_score_to_file(
                &spec,
                &base_dir,
                &out_wav,
                stems_dir.as_deref(),
                ffmpeg_opt.as_deref(),
            )
            .map_err(|e| format!("cinema_score_render failed: {e}"))
        }

        "cinema_cost_quote" | "cost_quote" => {
            let req: CostQuoteRequest = serde_json::from_value(payload.clone())
                .map_err(|e| format!("invalid cinema_cost_quote payload: {e}"))?;
            build_cost_quote(&req).map_err(|e| format!("cinema_cost_quote failed: {e}"))
        }

        "cinema_taste_summary" | "taste_summary" => {
            let ratings: Vec<CandidateRating> = payload
                .get("ratings")
                .ok_or_else(|| "missing required 'ratings' array".to_string())
                .and_then(|v| {
                    serde_json::from_value(v.clone())
                        .map_err(|e| format!("invalid ratings payload: {e}"))
                })?;
            let out_path = payload
                .get("out_path")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            summarize_taste_ratings(&ratings, out_path.as_deref())
                .map_err(|e| format!("cinema_taste_summary failed: {e}"))
        }

        "cinema_mux_av" | "mux_av" => {
            let ffmpeg = require_ffmpeg(payload)?;
            let ffprobe = optional_ffprobe(payload);
            let video_path = PathBuf::from(require_str(payload, "video_path")?);
            let out_mp4 = PathBuf::from(require_str(payload, "out_mp4")?);
            let base_dir = payload
                .get("base_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let audio_path = payload
                .get("audio_path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let narration_path = payload
                .get("narration_path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let bgm_path = payload
                .get("bgm_path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let subtitle_path = payload
                .get("subtitle_path")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(PathBuf::from);
            let bgm_gain_db = payload
                .get("bgm_gain_db")
                .and_then(Value::as_f64)
                .unwrap_or(-12.0) as f32;
            let duck_bgm_db = payload
                .get("duck_bgm_db")
                .and_then(Value::as_f64)
                .unwrap_or(-10.0) as f32;
            let burn_subtitles = payload
                .get("burn_subtitles")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            mux_av_video(
                &ffmpeg,
                ffprobe.as_deref(),
                &video_path,
                audio_path.as_deref(),
                narration_path.as_deref(),
                bgm_path.as_deref(),
                bgm_gain_db,
                duck_bgm_db,
                subtitle_path.as_deref(),
                burn_subtitles,
                &out_mp4,
                &base_dir,
            )
            .map_err(|e| format!("cinema_mux_av failed: {e}"))
        }

        "slides_to_video" | "narrated_deck" => {
            let ffmpeg = require_ffmpeg(payload)?;
            let base_dir = payload
                .get("base_dir")
                .and_then(Value::as_str)
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            let req = narrated_deck::NarratedDeckRequest::from_payload(payload, &base_dir)?;
            narrated_deck::render_narrated_deck(&req, &ffmpeg, None, None)
        }

        "cinema_blender_render" | "blender_render" => {
            let script_path = PathBuf::from(require_str(payload, "script_path")?);
            let output_dir = PathBuf::from(require_str(payload, "output_dir")?);
            let blend_file = payload
                .get("blend_file")
                .and_then(Value::as_str)
                .map(PathBuf::from);
            let extra_args: Vec<String> = payload
                .get("extra_args")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let blender_override = payload.get("blender_path").and_then(Value::as_str);
            cinema_blender_render(
                &script_path,
                &output_dir,
                blend_file.as_deref(),
                &extra_args,
                blender_override,
            )
            .map_err(|e| format!("cinema_blender_render failed: {e}"))
        }

        other => Err(format!("unknown cinema op '{other}'")),
    }
}

#[cfg(all(test, unix))]
pub(super) mod bounded_command_tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    pub(super) fn make_temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tofu-cinema-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    pub(super) fn write_script(path: &Path, body: &str) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TMP: AtomicU64 = AtomicU64::new(0);
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("script");
        let seq = NEXT_TMP.fetch_add(1, Ordering::Relaxed);
        let tmp = path.with_file_name(format!(".{file_name}.tmp-{}-{seq}", std::process::id()));
        // A concurrent fork in the test runner can inherit a writable file
        // descriptor even across rename, causing ETXTBSY on the next exec.
        // Only the writer child may open the executable for writing.
        let mut writer = Command::new("tee")
            .arg(&tmp)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .expect("start script writer");
        let written = writer.stdin.take().unwrap().write_all(body.as_bytes());
        assert!(writer.wait().expect("wait for script writer").success());
        written.expect("write temp script");
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700))
            .expect("chmod temp script");
        std::fs::rename(&tmp, path).expect("rename temp script");
    }

    #[test]
    fn run_command_bounded_kills_hung_child_on_timeout() {
        let dir = make_temp_dir("bounded-timeout");
        let script = dir.join("hang.sh");
        let pidfile = dir.join("child.pid");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        );
        let script_clone = script.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let mut cmd = Command::new(&script_clone);
            let _ = tx.send(run_command_bounded(
                &mut cmd,
                Duration::from_millis(80),
                1024,
                1024,
                "test_hang",
            ));
        });
        let received = rx.recv_timeout(Duration::from_millis(1500));
        let recorded_pid = std::fs::read_to_string(&pidfile).ok();
        let res = match received {
            Ok(res) => {
                let _ = handle.join();
                res
            }
            Err(_) => {
                if let Some(pid) = recorded_pid
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    let _ = Command::new("kill").args(["-9", pid]).status();
                }
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("run_command_bounded did not time out hung child promptly");
            }
        };
        let err = match res {
            Ok(_) => panic!("hung child must time out"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::TimedOut, "err={err}");
        if let Some(pid) = recorded_pid
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            let alive = Command::new("kill")
                .args(["-0", pid])
                .status()
                .is_ok_and(|s| s.success());
            assert!(!alive, "hung child pid {pid} survived timeout");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_bounded_caps_oversized_stdout_and_stderr_without_deadlocking() {
        let dir = make_temp_dir("bounded-output");
        let script = dir.join("chatty.sh");
        write_script(
            &script,
            "#!/bin/sh\n(dd if=/dev/zero bs=4096 count=32 2>/dev/null) &\n(dd if=/dev/zero bs=4096 count=32 2>/dev/null) >&2 &\nwait\n",
        );
        let mut cmd = Command::new(&script);
        let out = run_command_bounded(&mut cmd, Duration::from_secs(5), 64, 32, "test_chatty")
            .expect("chatty child should exit cleanly");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 64);
        assert_eq!(out.stderr.len(), 32);
        assert!(out.stdout_truncated);
        assert!(out.stderr_truncated);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_pid(pidfile: &Path, timeout: Duration) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            if let Ok(raw) = std::fs::read_to_string(pidfile) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    return pid.to_string();
                }
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for pidfile {}",
                pidfile.display()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn kill_pid(pid: &str) {
        let _ = Command::new("kill").args(["-9", pid]).status();
    }

    fn pid_alive(pid: &str) -> bool {
        Command::new("kill")
            .args(["-0", pid])
            .status()
            .is_ok_and(|s| s.success())
    }

    #[test]
    fn run_command_with_stdin_bounded_kills_hung_child_on_small_and_large_write() {
        for (tag, payload_len) in [
            ("stdin-hang-small", 16usize),
            ("stdin-hang-large", 300 * 1024),
        ] {
            let dir = make_temp_dir(tag);
            let script = dir.join("hang.sh");
            let pidfile = dir.join("child.pid");
            let pidtmp = dir.join("child.pid.tmp");
            write_script(
                &script,
                &format!(
                    "#!/bin/sh\nprintf '%s' \"$$\" > '{}' && mv '{}' '{}'\nexec sleep 5\n",
                    pidtmp.display(),
                    pidtmp.display(),
                    pidfile.display()
                ),
            );
            let script_c = script.clone();
            let (tx, rx) = mpsc::sync_channel(1);
            let handle = thread::spawn(move || {
                let mut cmd = Command::new(&script_c);
                let payload = vec![0x5au8; payload_len];
                let _ = tx.send(run_command_with_stdin_bounded(
                    &mut cmd,
                    Duration::from_millis(80),
                    1024,
                    "test_stdin_hang",
                    |stdin| stdin.write_all(&payload),
                ));
            });
            let res = match rx.recv_timeout(Duration::from_millis(1500)) {
                Ok(res) => {
                    let _ = handle.join();
                    res
                }
                Err(_) => {
                    if let Ok(pid) = std::fs::read_to_string(&pidfile) {
                        kill_pid(pid.trim());
                    }
                    let _ = handle.join();
                    let _ = std::fs::remove_dir_all(&dir);
                    panic!("{tag}: hung child did not time out promptly");
                }
            };
            let err = match res {
                Ok(_) => panic!("{tag}: hung child must time out"),
                Err(err) => err,
            };
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{tag}: err={err}");
            if let Ok(raw) = std::fs::read_to_string(&pidfile) {
                let pid = raw.trim();
                if !pid.is_empty() {
                    let alive = pid_alive(pid);
                    if alive {
                        kill_pid(pid);
                    }
                    assert!(!alive, "{tag}: hung child pid {pid} survived timeout");
                }
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn run_command_with_stdin_bounded_streams_large_stdin_and_caps_stderr() {
        let dir = make_temp_dir("stdin-stderr-cap");
        let script = dir.join("duplex.sh");
        let lenfile = dir.join("stdin.len");
        let pidfile = dir.join("child.pid");
        let payload_len = 300 * 1024;
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\n(dd if=/dev/zero bs=4096 count=72 2>/dev/null) >&2\nwc -c > '{}'\n",
                pidfile.display(),
                lenfile.display()
            ),
        );
        let script_c = script.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let mut cmd = Command::new(&script_c);
            let payload = vec![b'x'; payload_len];
            let _ = tx.send(run_command_with_stdin_bounded(
                &mut cmd,
                Duration::from_secs(5),
                64,
                "test_duplex",
                |stdin| stdin.write_all(&payload),
            ));
        });
        let out = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(res) => {
                let _ = handle.join();
                res.expect("duplex child should exit cleanly")
            }
            Err(_) => {
                if let Ok(pid) = std::fs::read_to_string(&pidfile) {
                    kill_pid(pid.trim());
                }
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("run_command_with_stdin_bounded deadlocked");
            }
        };
        assert!(out.status.success());
        assert!(out.stdout.is_empty());
        assert!(!out.stdout_truncated);
        assert_eq!(out.stderr.len(), 64);
        assert!(out.stderr_truncated);
        let received = std::fs::read_to_string(&lenfile)
            .expect("read lenfile")
            .trim()
            .parse::<usize>()
            .expect("parse len");
        assert_eq!(received, payload_len);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_with_stdin_bounded_early_error_kills_child_and_detaches_descendant() {
        let dir = make_temp_dir("stdin-early-err");
        let script = dir.join("spawn_gc.sh");
        let child_pidfile = dir.join("child.pid");
        let child_pidtmp = dir.join("child.pid.tmp");
        let gc_pidfile = dir.join("gc.pid");
        let gc_pidtmp = dir.join("gc.pid.tmp");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nsleep 5 </dev/null >/dev/null &\nprintf '%s' \"$!\" > '{}' && mv '{}' '{}'\nprintf '%s' \"$$\" > '{}' && mv '{}' '{}'\nexec sleep 5\n",
                gc_pidtmp.display(),
                gc_pidtmp.display(),
                gc_pidfile.display(),
                child_pidtmp.display(),
                child_pidtmp.display(),
                child_pidfile.display()
            ),
        );
        let script_c = script.clone();
        let child_pf = child_pidfile.clone();
        let gc_pf = gc_pidfile.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let mut cmd = Command::new(&script_c);
            let _ = tx.send(run_command_with_stdin_bounded(
                &mut cmd,
                Duration::from_secs(30),
                1024,
                "test_early_err",
                |_stdin| {
                    let _ = wait_for_pid(&gc_pf, Duration::from_secs(2));
                    let _ = wait_for_pid(&child_pf, Duration::from_secs(2));
                    Err(io::Error::new(io::ErrorKind::InvalidData, "caller abort"))
                },
            ));
        });
        let received = rx.recv_timeout(Duration::from_secs(3));
        let child_pid = std::fs::read_to_string(&child_pidfile).ok();
        let gc_pid = std::fs::read_to_string(&gc_pidfile).ok();
        if let Some(pid) = gc_pid.as_deref().map(str::trim).filter(|p| !p.is_empty()) {
            kill_pid(pid);
        }
        let res = match received {
            Ok(res) => {
                let _ = handle.join();
                res
            }
            Err(_) => {
                if let Some(pid) = child_pid
                    .as_deref()
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    kill_pid(pid);
                }
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("early error hung waiting on child or descendant stderr");
            }
        };
        let err = match res {
            Ok(_) => panic!("early error must be propagated"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("caller abort"), "err={err}");
        let pid = child_pid.expect("child pid recorded");
        let pid = pid.trim();
        let alive = pid_alive(pid);
        if alive {
            kill_pid(pid);
        }
        assert!(!alive, "child pid {pid} survived early writer error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stderr_bounded_child_drop_before_finish_kills_child_and_detaches_descendant() {
        let dir = make_temp_dir("stdin-drop-guard");
        let script = dir.join("spawn_gc.sh");
        let child_pidfile = dir.join("child.pid");
        let child_pidtmp = dir.join("child.pid.tmp");
        let gc_pidfile = dir.join("gc.pid");
        let gc_pidtmp = dir.join("gc.pid.tmp");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nsleep 5 </dev/null >/dev/null &\nprintf '%s' \"$!\" > '{}' && mv '{}' '{}'\nprintf '%s' \"$$\" > '{}' && mv '{}' '{}'\nexec sleep 5\n",
                gc_pidtmp.display(),
                gc_pidtmp.display(),
                gc_pidfile.display(),
                child_pidtmp.display(),
                child_pidtmp.display(),
                child_pidfile.display()
            ),
        );
        let script_c = script.clone();
        let child_pf = child_pidfile.clone();
        let gc_pf = gc_pidfile.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let mut cmd = Command::new(&script_c);
            let guard =
                StderrBoundedChild::spawn(&mut cmd, Duration::from_secs(30), 1024, "test_drop")
                    .expect("spawn guard");
            let gc_pid = wait_for_pid(&gc_pf, Duration::from_secs(2));
            let child_pid = wait_for_pid(&child_pf, Duration::from_secs(2));
            drop(guard);
            let _ = tx.send((child_pid, gc_pid));
        });
        let received = rx.recv_timeout(Duration::from_secs(3));
        match received {
            Ok((child_pid, gc_pid)) => {
                let _ = handle.join();
                kill_pid(&gc_pid);
                let alive = pid_alive(&child_pid);
                if alive {
                    kill_pid(&child_pid);
                }
                assert!(!alive, "child pid {child_pid} survived guard drop");
            }
            Err(_) => {
                if let Ok(pid) = std::fs::read_to_string(&gc_pidfile) {
                    kill_pid(pid.trim());
                }
                if let Ok(pid) = std::fs::read_to_string(&child_pidfile) {
                    kill_pid(pid.trim());
                }
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("dropping StderrBoundedChild hung");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_with_stdin_bounded_broken_pipe_reports_bounded_stderr() {
        let dir = make_temp_dir("stdin-broken-pipe");
        let script = dir.join("fail_early.sh");
        write_script(
            &script,
            "#!/bin/sh\n(printf 'boom-early-exit\\n'; dd if=/dev/zero bs=4096 count=72 2>/dev/null) >&2\nexit 2\n",
        );
        let mut cmd = Command::new(&script);
        let payload = vec![0x11u8; 300 * 1024];
        let err = match run_command_with_stdin_bounded(
            &mut cmd,
            Duration::from_secs(5),
            64,
            "test_broken_pipe",
            |stdin| stdin.write_all(&payload),
        ) {
            Ok(_) => panic!("early-exiting child must fail"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "err={err}");
        let msg = err.to_string();
        assert!(msg.contains("boom-early-exit"), "msg={msg}");
        assert!(msg.contains("[truncated]"), "msg={msg}");
        assert!(msg.contains("Some(2)"), "msg={msg}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_command_with_stdin_bounded_unrelated_broken_pipe_kills_child_promptly() {
        let dir = make_temp_dir("stdin-unrelated-epipe");
        let script = dir.join("hang.sh");
        let pidfile = dir.join("child.pid");
        let pidtmp = dir.join("child.pid.tmp");
        write_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}' && mv '{}' '{}'\nexec sleep 5\n",
                pidtmp.display(),
                pidtmp.display(),
                pidfile.display()
            ),
        );
        let script_c = script.clone();
        let pf = pidfile.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let mut cmd = Command::new(&script_c);
            let _ = tx.send(run_command_with_stdin_bounded(
                &mut cmd,
                Duration::from_secs(30),
                1024,
                "test_unrelated_epipe",
                |_stdin| {
                    let _ = wait_for_pid(&pf, Duration::from_secs(2));
                    Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "upstream source broke",
                    ))
                },
            ));
        });
        let res = match rx.recv_timeout(Duration::from_secs(3)) {
            Ok(res) => {
                let _ = handle.join();
                res
            }
            Err(_) => {
                if let Ok(pid) = std::fs::read_to_string(&pidfile) {
                    kill_pid(pid.trim());
                }
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("unrelated BrokenPipe hung waiting on child");
            }
        };
        let err = match res {
            Ok(_) => panic!("unrelated BrokenPipe must fail"),
            Err(err) => err,
        };
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            err.to_string().contains("upstream source broke"),
            "err={err}"
        );
        let pid = std::fs::read_to_string(&pidfile).expect("child pid");
        assert!(!pid_alive(pid.trim()), "child pid {} survived", pid.trim());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
