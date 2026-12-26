//! Immutable versioned cut-list contract (`motion-cutlist-v1`), locked first-frame
//! preparation with SHA-256 framing digest binding, cut-list diffing, append-only
//! `changelog.jsonl`, and candidate taste-rating summarization.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::anchor_lock::{AnchorMode, PlateLockRecord};
use super::image_ops::{load_rgb_f32, save_rgb_f32, warp_scale_offset};
use super::vfx::ProceduralVfx;

pub const CUTLIST_CONTRACT_VERSION: &str = "motion-cutlist-v1";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShotModality {
    Still,
    Video,
    Frames,
    HtmlMotion,
    ProceduralVfx,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GradeConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub soften: bool,
    #[serde(default = "default_one_f32")]
    pub chroma_scale: f32,
}

impl Default for GradeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            soften: false,
            chroma_scale: 1.0,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TitleInk {
    /// Choose light or dark ink automatically from the shot's upper-band luminance.
    #[default]
    Auto,
    Light,
    Dark,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CurvedTitleSpec {
    pub text: String,
    pub start_frame: usize,
    pub end_frame: usize,
    #[serde(default = "default_title_y_offset")]
    pub y_offset_px: f32,
    /// Maximum tangent slope |dy/dx| along the anchor curve (~0.19 ≈ 11°).
    #[serde(default = "default_max_tilt_slope")]
    pub max_tilt_slope: f32,
    #[serde(default = "default_title_scale")]
    pub scale: i32,
    /// Optional ending scale to gently ramp title size from `start_frame` to `end_frame`.
    #[serde(default)]
    pub scale_end: Option<i32>,
    #[serde(default = "default_white_rgb")]
    pub color_rgb: [f32; 3],
    /// Ink color used on bright-sky shots (`TitleInk::Dark` or `TitleInk::Auto` over bright backdrops).
    #[serde(default)]
    pub color_rgb_dark: Option<[f32; 3]>,
    #[serde(default = "default_shadow_alpha")]
    pub shadow_alpha: f32,
    /// Optional CSS font-family override (e.g. serif for editorial titles).
    #[serde(default)]
    pub font_family: Option<String>,
    /// When true, titles switch cleanly on frame boundaries with zero fade ramp (hard-cut style).
    #[serde(default)]
    pub hard_cut_alpha: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CreditWatermarkSpec {
    pub text: String,
    pub fade_in_start_frame: usize,
    #[serde(default = "default_credit_fade_frames")]
    pub fade_in_frames: usize,
    #[serde(default = "default_credit_opacity")]
    pub opacity: f32,
    #[serde(default = "default_credit_scale")]
    pub scale: i32,
}

/// Broadcast-grade frosted lower-third chapter/title overlay supporting CJK+Latin TrueType text.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LowerThirdSpec {
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    pub start_frame: usize,
    pub end_frame: usize,
    #[serde(default)]
    pub accent_hex: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ShotTransition {
    #[default]
    Cut,
    Crossfade,
    FadeBlack,
    ZoomDissolve,
    SoftWipe,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CutShot {
    pub id: String,
    pub modality: ShotModality,
    #[serde(default)]
    pub plate_name: Option<String>,
    pub source_path: String,
    pub frames: usize,
    #[serde(default)]
    pub source_start_frame: usize,
    #[serde(default)]
    pub zoom_rate: f64,
    #[serde(default = "default_one_f64")]
    pub zoom_start_scale: f64,
    /// Optional quadratic ease-in push about the locked anchor vertex (`1.0 + push_ease * t^2`).
    #[serde(default)]
    pub push_ease: f64,
    #[serde(default)]
    pub dc_offset: f64,
    /// Optional per-shot overrides for anchor framing (override cutlist defaults).
    #[serde(default)]
    pub sag_target: Option<f64>,
    #[serde(default)]
    pub max_scale: Option<f64>,
    #[serde(default)]
    pub target_x: Option<f64>,
    /// Horizontally mirror the framed plate/sequence and mirror its arc vertex.
    #[serde(default)]
    pub flip_x: bool,
    /// Optional per-shot chroma scale multiplier (overrides `cutlist.grade.chroma_scale`).
    #[serde(default)]
    pub chroma_scale: Option<f32>,
    /// Optional vertical pixel offset applied to pre-locked video/frame sequences (`dy`).
    #[serde(default)]
    pub dy_offset_px: f64,
    /// Optional title ink override (`auto` | `light` | `dark`) for curved titles on this shot.
    #[serde(default)]
    pub title_ink: Option<TitleInk>,
    #[serde(default)]
    pub moving: bool,
    /// True when the video/frames were generated from a `prepare_first_frame` locked
    /// image (so the compositor skips re-applying the plate affine framing).
    #[serde(default)]
    pub is_locked_first_frame: bool,
    #[serde(default)]
    pub transition: ShotTransition,
    #[serde(default)]
    pub transition_frames: usize,
    #[serde(default)]
    pub vfx: Vec<ProceduralVfx>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CinemaCutList {
    #[serde(default = "default_cutlist_contract_version")]
    pub contract_version: String,
    pub version: u32,
    #[serde(default = "default_fps")]
    pub fps: f64,
    #[serde(default = "default_width")]
    pub width: usize,
    #[serde(default = "default_height")]
    pub height: usize,
    #[serde(default)]
    pub anchor_mode: AnchorMode,
    #[serde(default = "default_target_x")]
    pub target_x: f64,
    #[serde(default = "default_target_y")]
    pub target_y: f64,
    #[serde(default = "default_sag_target")]
    pub sag_target: f64,
    #[serde(default = "default_max_scale")]
    pub max_scale: f64,
    #[serde(default)]
    pub grade: GradeConfig,
    /// Single legacy curved title overlay (kept for backward compatibility).
    #[serde(default)]
    pub title_overlay: Option<CurvedTitleSpec>,
    /// Multi-segment curved title overlays (e.g. `There's` -> `more to` -> `discover` -> `China`),
    /// each dynamically conforming to every overlapping shot's own anchor curve and ink polarity.
    #[serde(default)]
    pub title_overlays: Vec<CurvedTitleSpec>,
    #[serde(default)]
    pub credit_overlay: Option<CreditWatermarkSpec>,
    #[serde(default)]
    pub lower_thirds: Vec<LowerThirdSpec>,
    #[serde(default)]
    pub audio_path: Option<String>,
    /// Optional spoken narration audio track; when paired with `bgm_path` (and `audio_path`
    /// is omitted), the compositor automatically mixes both in pure Rust with smooth
    /// broadcast sidechain ducking before muxing.
    #[serde(default)]
    pub narration_path: Option<String>,
    /// Optional background music stem looped across the cut-list duration.
    #[serde(default)]
    pub bgm_path: Option<String>,
    /// Background music base gain in dB (default `-12.0`).
    #[serde(default = "default_bgm_gain_db")]
    pub bgm_gain_db: f32,
    /// Attenuation applied to BGM when narration is speaking (default `-10.0`).
    #[serde(default = "default_duck_bgm_db")]
    pub duck_bgm_db: f32,
    /// Optional `.srt`, `.vtt`, or `.ass` subtitle track.
    #[serde(default)]
    pub subtitle_path: Option<String>,
    /// Burn subtitles visually into the video frames when true; otherwise publish a
    /// synchronized WebVTT sidecar beside the MP4 for crisp toggleable playback.
    #[serde(default)]
    pub burn_subtitles: bool,
    pub shots: Vec<CutShot>,
}

fn default_bgm_gain_db() -> f32 {
    -12.0
}
fn default_duck_bgm_db() -> f32 {
    -10.0
}

fn default_true() -> bool {
    true
}
fn default_one_f32() -> f32 {
    1.0
}
fn default_one_f64() -> f64 {
    1.0
}
fn default_title_y_offset() -> f32 {
    -52.0
}
fn default_max_tilt_slope() -> f32 {
    0.19
}
fn default_title_scale() -> i32 {
    7
}
fn default_white_rgb() -> [f32; 3] {
    [0.98, 0.97, 0.94]
}
fn default_shadow_alpha() -> f32 {
    0.55
}
fn default_credit_fade_frames() -> usize {
    18
}
fn default_credit_opacity() -> f32 {
    0.72
}
fn default_credit_scale() -> i32 {
    2
}
fn default_cutlist_contract_version() -> String {
    CUTLIST_CONTRACT_VERSION.to_string()
}
fn default_fps() -> f64 {
    24.0
}
fn default_width() -> usize {
    1920
}
fn default_height() -> usize {
    1080
}
fn default_target_x() -> f64 {
    0.5
}
fn default_target_y() -> f64 {
    0.505
}
fn default_sag_target() -> f64 {
    0.14
}
fn default_max_scale() -> f64 {
    1.55
}

impl CinemaCutList {
    pub fn total_frames(&self) -> usize {
        self.shots.iter().map(|s| s.frames).sum()
    }

    pub fn cut_frames(&self) -> Vec<usize> {
        let mut out = Vec::with_capacity(self.shots.len());
        let mut cursor = 0usize;
        for shot in &self.shots {
            out.push(cursor);
            cursor += shot.frames;
        }
        out
    }

    pub fn cut_timestamps_s(&self) -> Vec<f64> {
        let fps = self.fps.max(1.0);
        self.cut_frames()
            .into_iter()
            .map(|f| (f as f64 / fps * 10000.0).round() / 10000.0)
            .collect()
    }

    /// Return all declared curved title segments (`title_overlay` followed by `title_overlays`).
    pub fn all_title_overlays(&self) -> Vec<&CurvedTitleSpec> {
        let mut out = Vec::with_capacity(
            self.title_overlays.len() + usize::from(self.title_overlay.is_some()),
        );
        if let Some(single) = &self.title_overlay {
            out.push(single);
        }
        out.extend(self.title_overlays.iter());
        out
    }
}

/// Validate a cut-list against structural invariants. Returns actionable findings.
pub fn validate_cutlist(cutlist: &CinemaCutList) -> Vec<String> {
    let mut findings = Vec::new();
    if cutlist.contract_version != CUTLIST_CONTRACT_VERSION {
        findings.push(format!(
            "unsupported contract_version '{}' (expected '{}')",
            cutlist.contract_version, CUTLIST_CONTRACT_VERSION
        ));
    }
    if cutlist.version == 0 {
        findings.push("cutlist version must be >= 1".to_string());
    }
    if cutlist.width == 0
        || cutlist.height == 0
        || cutlist.width % 2 != 0
        || cutlist.height % 2 != 0
    {
        findings.push(format!(
            "canvas dimensions {}x{} must be positive even integers for yuv420p encoding",
            cutlist.width, cutlist.height
        ));
    }
    if !(1.0..=120.0).contains(&cutlist.fps) {
        findings.push(format!("fps {} must be in [1.0, 120.0]", cutlist.fps));
    }
    if cutlist.shots.is_empty() {
        findings.push("cutlist has zero shots".to_string());
    }
    if cutlist
        .shots
        .iter()
        .try_fold(0usize, |n, shot| n.checked_add(shot.frames))
        .is_none()
    {
        findings.push("cutlist frame count overflow".to_string());
    }
    let mut seen_ids = BTreeSet::new();
    for (idx, shot) in cutlist.shots.iter().enumerate() {
        if shot.id.trim().is_empty() {
            findings.push(format!("shot[{idx}] has empty id"));
        } else if !seen_ids.insert(shot.id.clone()) {
            findings.push(format!("duplicate shot id '{}'", shot.id));
        }
        if shot.frames == 0 {
            findings.push(format!("shot '{}' has frames == 0", shot.id));
        }
        if shot.source_path.trim().is_empty() {
            findings.push(format!("shot '{}' has empty source_path", shot.id));
        }
    }
    findings
}

/// Compare two versions of a cut-list and summarize structural & timing edits.
pub fn diff_cutlists(prev: &CinemaCutList, curr: &CinemaCutList) -> Value {
    let prev_map: BTreeMap<&str, (usize, &CutShot)> = prev
        .shots
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.as_str(), (i, s)))
        .collect();
    let curr_map: BTreeMap<&str, (usize, &CutShot)> = curr
        .shots
        .iter()
        .enumerate()
        .map(|(i, s)| (s.id.as_str(), (i, s)))
        .collect();

    let mut added = Vec::new();
    let mut removed = Vec::new();
    let mut modified = Vec::new();

    for (id, (ci, cs)) in &curr_map {
        match prev_map.get(id) {
            None => added.push((*id).to_string()),
            Some((pi, ps)) => {
                let mut changes = Vec::new();
                if pi != ci {
                    changes.push(format!("order:{pi}->{ci}"));
                }
                if ps.frames != cs.frames {
                    changes.push(format!("frames:{}->{}", ps.frames, cs.frames));
                }
                if ps.modality != cs.modality {
                    changes.push(format!("modality:{:?}->{:?}", ps.modality, cs.modality));
                }
                if ps.source_path != cs.source_path {
                    changes.push("source_path".to_string());
                }
                if (ps.zoom_rate - cs.zoom_rate).abs() > 1e-6 {
                    changes.push(format!(
                        "zoom_rate:{:.4}->{:.4}",
                        ps.zoom_rate, cs.zoom_rate
                    ));
                }
                if (ps.push_ease - cs.push_ease).abs() > 1e-6 {
                    changes.push(format!(
                        "push_ease:{:.4}->{:.4}",
                        ps.push_ease, cs.push_ease
                    ));
                }
                if ps.sag_target != cs.sag_target {
                    changes.push(format!(
                        "sag_target:{:?}->{:?}",
                        ps.sag_target, cs.sag_target
                    ));
                }
                if ps.max_scale != cs.max_scale {
                    changes.push(format!("max_scale:{:?}->{:?}", ps.max_scale, cs.max_scale));
                }
                if ps.flip_x != cs.flip_x {
                    changes.push(format!("flip_x:{}->{}", ps.flip_x, cs.flip_x));
                }
                if (ps.dy_offset_px - cs.dy_offset_px).abs() > 1e-6 {
                    changes.push(format!(
                        "dy_offset_px:{:.1}->{:.1}",
                        ps.dy_offset_px, cs.dy_offset_px
                    ));
                }
                if ps.chroma_scale != cs.chroma_scale {
                    changes.push(format!(
                        "chroma_scale:{:?}->{:?}",
                        ps.chroma_scale, cs.chroma_scale
                    ));
                }
                if ps.moving != cs.moving {
                    changes.push(format!("moving:{}->{}", ps.moving, cs.moving));
                }
                if !changes.is_empty() {
                    modified.push(json!({ "id": id, "changes": changes }));
                }
            }
        }
    }
    for id in prev_map.keys() {
        if !curr_map.contains_key(id) {
            removed.push((*id).to_string());
        }
    }

    json!({
        "from_version": prev.version,
        "to_version": curr.version,
        "prev_total_frames": prev.total_frames(),
        "curr_total_frames": curr.total_frames(),
        "frame_delta": curr.total_frames() as isize - prev.total_frames() as isize,
        "added": added,
        "removed": removed,
        "modified": modified,
    })
}

/// Persist an immutable cut-list snapshot `cut_v{version}.json` and append a record to
/// `changelog.jsonl`. Refuses to overwrite an existing version file.
pub fn save_versioned_cutlist(
    project_dir: &Path,
    cutlist: &CinemaCutList,
    reason: &str,
) -> io::Result<Value> {
    let findings = validate_cutlist(cutlist);
    if !findings.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid cutlist: {}", findings.join("; ")),
        ));
    }
    std::fs::create_dir_all(project_dir)?;
    let cut_path = project_dir.join(format!("cut_v{}.json", cutlist.version));
    if cut_path.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "immutable cut-list {} already exists; increment version to {}",
                cut_path.display(),
                cutlist.version + 1
            ),
        ));
    }

    let prev_diff = if cutlist.version > 1 {
        let prev_path = project_dir.join(format!("cut_v{}.json", cutlist.version - 1));
        if prev_path.is_file() {
            serde_json::from_slice::<CinemaCutList>(&std::fs::read(&prev_path)?)
                .ok()
                .map(|prev| diff_cutlists(&prev, cutlist))
        } else {
            None
        }
    } else {
        None
    };

    let payload = serde_json::to_vec_pretty(cutlist)?;
    let digest = hex::encode(Sha256::digest(&payload));
    std::fs::write(&cut_path, &payload)?;

    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let log_entry = json!({
        "timestamp_ms": ts_ms,
        "version": cutlist.version,
        "file": cut_path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
        "sha256": digest,
        "shots": cutlist.shots.len(),
        "total_frames": cutlist.total_frames(),
        "duration_s": (cutlist.total_frames() as f64 / cutlist.fps.max(1.0) * 1000.0).round() / 1000.0,
        "reason": reason,
        "diff": prev_diff,
    });
    let changelog_path = project_dir.join("changelog.jsonl");
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&changelog_path)?;
    writeln!(f, "{}", serde_json::to_string(&log_entry)?)?;

    Ok(json!({
        "ok": true,
        "version": cutlist.version,
        "path": cut_path.to_string_lossy(),
        "changelog_path": changelog_path.to_string_lossy(),
        "sha256": digest,
        "total_frames": cutlist.total_frames(),
        "diff": prev_diff,
    }))
}

/// Prepare a geometrically locked first-frame PNG from a plate and its `PlateLockRecord`
/// before calling an I2V generator (Seedance / Veo / Omni).
///
/// When `shift_only` is true, scales strictly at `cover_scale` (preserving full lateral
/// extent for wide architectural shots) while still locking the vertex to the target height.
/// Returns a SHA-256 `framing_binding_digest` binding output pixels + framing geometry.
pub fn prepare_first_frame(
    plate_path: &Path,
    lock_record: &PlateLockRecord,
    out_w: usize,
    out_h: usize,
    target_x: f64,
    target_y: f64,
    shift_only: bool,
    out_path: &Path,
) -> io::Result<Value> {
    let plate = load_rgb_f32(plate_path)?;
    let (scale, offset_x, offset_y) = if shift_only {
        let pw = plate.width.max(1) as f64;
        let ph = plate.height.max(1) as f64;
        let w = out_w.max(1) as f64;
        let h = out_h.max(1) as f64;
        let px = (lock_record.framing.vertex_x * pw).clamp(1.0, (pw - 1.0).max(1.0));
        let py = (lock_record.framing.vertex_y * ph).clamp(1.0, (ph - 1.0).max(1.0));
        let x0 = target_x * w;
        let y0 = target_y * h;
        let cover = (x0 / px)
            .max((w - x0) / (pw - px).max(1.0))
            .max(y0 / py)
            .max((h - y0) / (ph - py).max(1.0))
            * 1.004;
        (cover, x0 - cover * px, y0 - cover * py)
    } else {
        // Rescale framing solution accurately when out_w/out_h differs from the
        // canvas dimensions `lock_record.framing` was solved for (e.g. 1080p lock ->
        // 720p I2V first frame). Uses stored `canvas_width`/`canvas_height` when
        // present, or recovers the exact canvas ratio from `cover / cover_scale`
        // for legacy `lock.json` files.
        let pw = plate.width.max(1) as f64;
        let ph = plate.height.max(1) as f64;
        let px = (lock_record.framing.vertex_x * pw).clamp(1.0, (pw - 1.0).max(1.0));
        let py = (lock_record.framing.vertex_y * ph).clamp(1.0, (ph - 1.0).max(1.0));
        let w = out_w.max(1) as f64;
        let h = out_h.max(1) as f64;
        let cover = (target_x * w / px)
            .max((w - target_x * w) / (pw - px).max(1.0))
            .max(target_y * h / py)
            .max((h - target_y * h) / (ph - py).max(1.0))
            * 1.004;
        let canvas_ratio = match (lock_record.canvas_width, lock_record.canvas_height) {
            (Some(cw), Some(ch)) if cw > 0 && ch > 0 => (w / cw as f64).min(h / ch as f64),
            _ if lock_record.framing.cover_scale > 1e-6 => cover / lock_record.framing.cover_scale,
            _ => 1.0,
        };
        let eff_s = (lock_record.framing.scale * canvas_ratio).max(cover);
        (eff_s, target_x * w - eff_s * px, target_y * h - eff_s * py)
    };

    let framed = warp_scale_offset(
        &plate,
        out_w,
        out_h,
        scale as f32,
        offset_x as f32,
        offset_y as f32,
    );
    save_rgb_f32(&framed, out_path, 95)?;
    let bytes = std::fs::read(out_path)?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    hasher.update(
        format!("{out_w}x{out_h}:{scale:.6}:{offset_x:.3}:{offset_y:.3}:{shift_only}").as_bytes(),
    );
    let digest = hex::encode(hasher.finalize());

    Ok(json!({
        "ok": true,
        "plate": lock_record.name,
        "source_path": plate_path.to_string_lossy(),
        "output_path": out_path.to_string_lossy(),
        "width": out_w,
        "height": out_h,
        "shift_only": shift_only,
        "scale": (scale * 10000.0).round() / 10000.0,
        "offset_x": (offset_x * 100.0).round() / 100.0,
        "offset_y": (offset_y * 100.0).round() / 100.0,
        "framing_binding_digest": digest,
    }))
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CandidateRating {
    pub candidate_id: String,
    #[serde(default)]
    pub shot_id: Option<String>,
    #[serde(default)]
    pub modality: Option<String>,
    #[serde(default)]
    pub moving: Option<bool>,
    /// 1..=5 star rating (optional if `verdict` is set).
    #[serde(default)]
    pub score: Option<u8>,
    /// `"like"` | `"reject"` | `"maybe"`
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub comment: Option<String>,
}

/// Correlate human candidate ratings into actionable director taste guidance
/// (e.g. moving vs static preference, preferred modalities, liked vs rejected visual traits).
pub fn summarize_taste_ratings(
    ratings: &[CandidateRating],
    out_path: Option<&Path>,
) -> io::Result<Value> {
    let mut liked = 0usize;
    let mut rejected = 0usize;
    let mut neutral = 0usize;

    let mut liked_moving = 0usize;
    let mut liked_static = 0usize;
    let mut rej_moving = 0usize;
    let mut rej_static = 0usize;

    let mut modality_score: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut tag_liked: BTreeMap<String, usize> = BTreeMap::new();
    let mut tag_rejected: BTreeMap<String, usize> = BTreeMap::new();

    for r in ratings {
        let is_like =
            r.verdict.as_deref() == Some("like") || r.score.map(|s| s >= 4).unwrap_or(false);
        let is_reject =
            r.verdict.as_deref() == Some("reject") || r.score.map(|s| s <= 2).unwrap_or(false);

        if is_like {
            liked += 1;
            match r.moving {
                Some(true) => liked_moving += 1,
                Some(false) => liked_static += 1,
                None => {}
            }
            if let Some(m) = &r.modality {
                modality_score.entry(m.clone()).or_default().0 += 1;
            }
            for tag in &r.tags {
                *tag_liked.entry(tag.to_lowercase()).or_default() += 1;
            }
        } else if is_reject {
            rejected += 1;
            match r.moving {
                Some(true) => rej_moving += 1,
                Some(false) => rej_static += 1,
                None => {}
            }
            if let Some(m) = &r.modality {
                modality_score.entry(m.clone()).or_default().1 += 1;
            }
            for tag in &r.tags {
                *tag_rejected.entry(tag.to_lowercase()).or_default() += 1;
            }
        } else {
            neutral += 1;
        }
    }

    let mut preferred_modalities: Vec<(String, f64, usize, usize)> = modality_score
        .into_iter()
        .map(|(m, (l, r))| {
            let rate = l as f64 / (l + r).max(1) as f64;
            (m, (rate * 1000.0).round() / 1000.0, l, r)
        })
        .collect();
    preferred_modalities.sort_by(|a, b| b.1.total_cmp(&a.1).then(b.2.cmp(&a.2)));

    let moving_like_rate = liked_moving as f64 / (liked_moving + rej_moving).max(1) as f64;
    let static_like_rate = liked_static as f64 / (liked_static + rej_static).max(1) as f64;

    let mut top_liked_tags: Vec<(String, usize)> = tag_liked.into_iter().collect();
    top_liked_tags.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut top_rejected_tags: Vec<(String, usize)> = tag_rejected.into_iter().collect();
    top_rejected_tags.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    let mut guidance = Vec::new();
    if liked_moving + rej_moving > 0 && liked_static + rej_static > 0 {
        if moving_like_rate > static_like_rate + 0.15 {
            guidance.push("User strongly favors shots with genuine internal motion (I2V / VFX / 3D) over static zoom stills.".to_string());
        } else if static_like_rate > moving_like_rate + 0.15 {
            guidance.push("User favors crisp graphic stillness and controlled camera drift over busy AI motion.".to_string());
        }
    }
    if let Some((best_mod, rate, l, _)) = preferred_modalities.first() {
        if *l > 0 {
            guidance.push(format!(
                "Highest-approval modality so far: '{}' ({:.0}% approval, {} likes).",
                best_mod,
                rate * 100.0,
                l
            ));
        }
    }
    if let Some((worst_tag, count)) = top_rejected_tags.first() {
        guidance.push(format!(
            "Avoid visual trait '{}' (appeared in {} rejected candidates).",
            worst_tag, count
        ));
    }

    let summary = json!({
        "ok": true,
        "total_ratings": ratings.len(),
        "liked": liked,
        "rejected": rejected,
        "neutral": neutral,
        "moving_like_rate": (moving_like_rate * 1000.0).round() / 1000.0,
        "static_like_rate": (static_like_rate * 1000.0).round() / 1000.0,
        "preferred_modalities": preferred_modalities.into_iter().map(|(m, rate, l, r)| json!({
            "modality": m,
            "approval_rate": rate,
            "liked": l,
            "rejected": r,
        })).collect::<Vec<_>>(),
        "liked_tags": top_liked_tags.into_iter().take(10).map(|(t, c)| json!({"tag": t, "count": c})).collect::<Vec<_>>(),
        "rejected_tags": top_rejected_tags.into_iter().take(10).map(|(t, c)| json!({"tag": t, "count": c})).collect::<Vec<_>>(),
        "director_guidance": guidance,
    });

    if let Some(out) = out_path {
        if let Some(parent) = out.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(out, serde_json::to_vec_pretty(&summary)?)?;
    }
    Ok(summary)
}
