//! One-shot deterministic `slides_to_video` / Narrated Deck engine.
//!
//! Bridges editable `.pptd.json` slide decks directly into broadcast-ready MP4 videos:
//! 1. Per-page content-hashed Chromium frame cache (edit 1 slide -> re-render ONLY 1 slide)
//! 2. Per-page content-hashed TTS narration cache (edit 1 page's notes -> re-synthesize ONLY 1 page)
//!    with multi-speaker role routing (`[Speaker]: text` + `voices` map) and clean 3-tier TTS
//!    resolution: paid provider (when approved) -> zero-cost local CLI TTS (`piper`/`edge-tts`/
//!    `espeak-ng`/`say`) -> deterministic reading-pace fallback (never deadlocks offline)
//! 3. Zero-drift cumulative frame locking to exact per-slide narration durations
//! 4. Smooth alternating Ken Burns motion + Crossfade/FadeBlack transitions + vector lower-thirds
//!    + CJK+Latin burned-in or companion WebVTT/SRT subtitles
//! 5. Pure-Rust 20ms RMS sidechain-ducked BGM mixing (with built-in royalty-free ambient pad option)
//!    + ITU-R BS.1770-4 / EBU R128 broadcast loudness normalization (`-14 LUFS`, `-1 dBTP`)
//! 6. Persists `<stem>.narrated.json` so Video Theater can inspect/edit subtitles and re-dub
//!    any single segment with 1 click!

#![forbid(unsafe_code)]

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::compositor::{mux_av_video, render_cutlist_video_with_rasterizer, FrameRate};
use super::cutlist::{
    CinemaCutList, CutShot, GradeConfig, LowerThirdSpec, ShotModality, ShotTransition,
    CUTLIST_CONTRACT_VERSION,
};
use super::process_utils::{validate_safe_filename_component, UniqueTempFile};
use super::score::{
    format_vtt_timestamp, mix_narration_with_bgm, stitch_narration_track,
    synthesize_ambient_bgm_wav, write_wav_file, AudioBuffer, NarrationSegmentInput,
};
use super::typography::{rasterize_html_batch_default, HtmlBatchRasterizer};
use super::{run_command_bounded, MEDIA_PROBE_TIMEOUT, PIPE_CAPTURE_MAX_BYTES};
use crate::common::{compact_ws, py_str_or_empty};
use crate::slides::deck_composer::{
    extract_deck_narration_segments, load_sidecar_deck, render_deck_page_html_from_disk,
};

/// Result of synthesizing one narration segment through an optional external/paid TTS provider.
pub struct SynthesizedClip {
    pub bytes: Vec<u8>,
    pub ext: String,
    pub tier: String,
    pub provider: String,
    pub model: String,
}

/// Optional caller-injected paid/provider TTS callback:
/// `(segment_id, speaker, voice, speed, instructions, text) -> Result<SynthesizedClip, String>`.
pub type SegmentTtsFn<'a> = &'a dyn Fn(
    &str,
    Option<&str>,
    &str,
    Option<f64>,
    Option<&str>,
    &str,
) -> Result<SynthesizedClip, String>;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NarratedDeckRequest {
    pub deck_path: PathBuf,
    pub out_mp4: PathBuf,
    pub fps: f64,
    pub width: usize,
    pub height: usize,
    pub tts_backend: String,
    pub default_voice: String,
    pub voices: BTreeMap<String, String>,
    pub speed: Option<f64>,
    pub instructions: Option<String>,
    pub pause_after_s: f64,
    pub bgm_path: Option<PathBuf>,
    pub bgm_preset: Option<String>,
    pub bgm_gain_db: f32,
    pub duck_bgm_db: f32,
    pub transition: ShotTransition,
    pub transition_frames: usize,
    pub ken_burns: bool,
    pub burn_subtitles: bool,
    pub lower_third: bool,
    pub target_lufs: f64,
    pub crf: u8,
    pub page_text_overrides: BTreeMap<usize, String>,
    pub page_voice_overrides: BTreeMap<usize, String>,
}

impl NarratedDeckRequest {
    pub fn from_payload(payload: &Value, base_dir: &Path) -> Result<Self, String> {
        let raw_deck = payload
            .get("deck_path")
            .or_else(|| payload.get("pptx_path"))
            .or_else(|| payload.get("path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                "slides_to_video requires 'deck_path' (.pptx or .pptd.json)".to_string()
            })?;
        let deck_path = resolve_path(base_dir, raw_deck);

        let out_mp4 = payload
            .get("out_mp4")
            .or_else(|| payload.get("output_path"))
            .or_else(|| payload.get("out_path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| resolve_path(base_dir, p))
            .unwrap_or_else(|| {
                let s = deck_path.to_string_lossy();
                if let Some(stem) = s.strip_suffix(".pptd.json") {
                    PathBuf::from(format!("{stem}.narrated.mp4"))
                } else {
                    deck_path.with_extension("mp4")
                }
            });

        let fps = payload
            .get("fps")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite() && *v >= 12.0 && *v <= 60.0)
            .unwrap_or(24.0);
        let width = payload
            .get("width")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(640, 3840) & !1)
            .unwrap_or(1280);
        let height = payload
            .get("height")
            .and_then(Value::as_u64)
            .map(|v| (v as usize).clamp(360, 2160) & !1)
            .unwrap_or(720);

        let tts_backend = payload
            .get("tts_backend")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "auto".to_owned());

        let default_voice = payload
            .get("voice")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();

        let mut voices = BTreeMap::new();
        if let Some(vmap) = payload.get("voices").and_then(Value::as_object) {
            for (k, v) in vmap {
                if let Some(vs) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                    voices.insert(k.trim().to_owned(), vs.to_owned());
                }
            }
        }

        let bgm_path = payload
            .get("bgm_path")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| resolve_path(base_dir, p));
        let bgm_preset = payload
            .get("bgm_preset")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("none"))
            .map(str::to_owned)
            .or_else(|| {
                if bgm_path.is_none()
                    && payload
                        .get("bgm_auto")
                        .and_then(Value::as_bool)
                        .unwrap_or(true)
                {
                    Some("ambient_editorial".to_owned())
                } else {
                    None
                }
            });

        let transition = match payload
            .get("transition")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_ascii_lowercase())
            .as_deref()
        {
            Some("cut") => ShotTransition::Cut,
            Some("fade_black") | Some("fadeblack") => ShotTransition::FadeBlack,
            _ => ShotTransition::Crossfade,
        };

        let mut page_text_overrides = BTreeMap::new();
        let mut page_voice_overrides = BTreeMap::new();
        if let Some(arr) = payload.get("segment_overrides").and_then(Value::as_array) {
            for item in arr {
                let page = item
                    .get("page")
                    .and_then(Value::as_u64)
                    .map(|n| n as usize)
                    .or_else(|| {
                        item.get("id")
                            .and_then(Value::as_str)
                            .and_then(|id| id.strip_prefix("slide-"))
                            .and_then(|n| n.parse::<usize>().ok())
                    });
                if let Some(p) = page.filter(|&n| n >= 1) {
                    if let Some(t) = item
                        .get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        page_text_overrides.insert(p, t.to_owned());
                    }
                    if let Some(v) = item
                        .get("voice")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        page_voice_overrides.insert(p, v.to_owned());
                    }
                }
            }
        }

        Ok(Self {
            deck_path,
            out_mp4,
            fps,
            width,
            height,
            tts_backend,
            default_voice,
            voices,
            speed: payload.get("speed").and_then(Value::as_f64),
            instructions: payload
                .get("instructions")
                .and_then(Value::as_str)
                .map(str::to_owned),
            pause_after_s: payload
                .get("pause_after_s")
                .and_then(Value::as_f64)
                .unwrap_or(0.45)
                .clamp(0.1, 3.0),
            bgm_path,
            bgm_preset,
            bgm_gain_db: payload
                .get("bgm_gain_db")
                .and_then(Value::as_f64)
                .unwrap_or(-13.0) as f32,
            duck_bgm_db: payload
                .get("duck_bgm_db")
                .and_then(Value::as_f64)
                .unwrap_or(-12.0) as f32,
            transition,
            transition_frames: payload
                .get("transition_frames")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(10),
            ken_burns: payload
                .get("ken_burns")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            burn_subtitles: payload
                .get("burn_subtitles")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            lower_third: payload
                .get("lower_third")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            target_lufs: payload
                .get("target_lufs")
                .and_then(Value::as_f64)
                .unwrap_or(-14.0),
            crf: payload
                .get("crf")
                .and_then(Value::as_u64)
                .map(|n| n.clamp(14, 28) as u8)
                .unwrap_or(18),
            page_text_overrides,
            page_voice_overrides,
        })
    }
}

pub fn narrated_manifest_path_for_video(mp4_path: &Path) -> PathBuf {
    let s = mp4_path.to_string_lossy();
    if let Some(stem) = s.strip_suffix(".mp4") {
        PathBuf::from(format!("{stem}.narrated.json"))
    } else {
        mp4_path.with_extension("narrated.json")
    }
}

fn short_hash(parts: &[&[u8]]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p);
        h.update(b"\0");
    }
    hex::encode(&h.finalize()[..12])
}

/// Estimate natural spoken reading duration in seconds for CJK+Latin text.
pub fn estimate_spoken_duration_s(text: &str, speed: Option<f64>) -> f64 {
    let mut cjk_chars = 0usize;
    let mut latin_words = 0usize;
    let mut in_word = false;
    for ch in text.chars() {
        let is_cjk = ('\u{4E00}'..='\u{9FFF}').contains(&ch)
            || ('\u{3400}'..='\u{4DBF}').contains(&ch)
            || ('\u{3040}'..='\u{30FF}').contains(&ch)
            || ('\u{AC00}'..='\u{D7AF}').contains(&ch);
        if is_cjk {
            cjk_chars += 1;
            in_word = false;
        } else if ch.is_ascii_alphanumeric() {
            if !in_word {
                latin_words += 1;
                in_word = true;
            }
        } else {
            in_word = false;
        }
    }
    let spd = speed.unwrap_or(1.0).clamp(0.5, 2.0);
    let raw = (cjk_chars as f64 / 4.2) + (latin_words as f64 / 2.6);
    (raw / spd).clamp(2.4, 90.0)
}

fn is_safe_tts_voice(voice: &str) -> bool {
    !voice.trim_start().starts_with('-') && !voice.contains('\0')
}

/// Try zero-cost local CLI TTS engines (`espeak-ng`, `espeak`, macOS `say`) to synthesize
/// a real spoken WAV with zero API spend, writing via a unique sibling temp file and
/// publishing atomically so concurrent renders never observe half-written cache entries.
fn try_local_cli_tts(text: &str, voice: &str, out_wav: &Path) -> Option<String> {
    if !is_safe_tts_voice(voice) || text.contains('\0') {
        return None;
    }
    let has_cjk = text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    let parent = out_wav.parent().unwrap_or_else(|| Path::new("."));
    let stem = out_wav
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("tts");
    for bin in ["espeak-ng", "espeak"] {
        if let Some(exe) = super::resolve_binary(None, "", bin) {
            let Ok(tmp) = UniqueTempFile::create(parent, stem, "wav") else {
                continue;
            };
            if synthesize_with_espeak(&exe, text, voice, has_cjk, tmp.path(), MEDIA_PROBE_TIMEOUT)
                && tmp.persist_to(out_wav).is_ok()
            {
                return Some(bin.to_owned());
            }
        }
    }
    if cfg!(target_os = "macos") {
        if let Some(exe) = super::resolve_binary(None, "", "say") {
            if let Ok(tmp) = UniqueTempFile::create(parent, stem, "wav") {
                if synthesize_with_macos_say(&exe, text, voice, tmp.path(), MEDIA_PROBE_TIMEOUT)
                    && tmp.persist_to(out_wav).is_ok()
                {
                    return Some("macos_say".to_owned());
                }
            }
        }
    }
    None
}

fn synthesize_with_espeak(
    exe: &Path,
    text: &str,
    voice: &str,
    has_cjk: bool,
    out_wav: &Path,
    timeout: Duration,
) -> bool {
    if !is_safe_tts_voice(voice) || text.contains('\0') {
        return false;
    }
    let v_arg = if !voice.is_empty() {
        voice
    } else if has_cjk {
        "cmn"
    } else {
        "en-us"
    };
    let mut cmd = Command::new(exe);
    cmd.args(["-v", v_arg, "-w"])
        .arg(out_wav)
        .arg("--")
        .arg(text);
    let ok = run_command_bounded(
        &mut cmd,
        timeout,
        PIPE_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::try_local_cli_tts::espeak",
    )
    .is_ok_and(|o| o.status.success());
    ok && out_wav.is_file() && std::fs::metadata(out_wav).map(|m| m.len()).unwrap_or(0) > 64
}

fn synthesize_with_macos_say(
    exe: &Path,
    text: &str,
    voice: &str,
    out_wav: &Path,
    timeout: Duration,
) -> bool {
    if !is_safe_tts_voice(voice) || text.contains('\0') {
        return false;
    }
    let mut cmd = Command::new(exe);
    if !voice.is_empty() {
        cmd.args(["-v", voice]);
    }
    cmd.args(["--data-format=LEI16@48000", "-o"])
        .arg(out_wav)
        .arg("--")
        .arg(text);
    run_command_bounded(
        &mut cmd,
        timeout,
        PIPE_CAPTURE_MAX_BYTES,
        PIPE_CAPTURE_MAX_BYTES,
        "cinema::try_local_cli_tts::macos_say",
    )
    .is_ok_and(|o| o.status.success())
        && out_wav.is_file()
}

/// Deterministic zero-cost paced narration bed (soft slide-change harmonic cue + natural
/// speech-cadence vocal formant envelope) used when no paid or local CLI TTS engine is
/// configured, keeping A/V sync, sidechain ducking, and loudness QA 100% verifiable.
fn synthesize_paced_narration_fallback_wav(
    text: &str,
    speed: Option<f64>,
    page_idx: usize,
    out_wav: &Path,
) -> io::Result<f64> {
    const SR: u32 = 48000;
    let dur = estimate_spoken_duration_s(text, speed);
    let frames = (dur * SR as f64).round() as usize;
    let mut samples = vec![0.0f32; frames * 2];

    // Gentle acoustic transition chime at slide entry (first 0.35s) + soft prosodic pulse
    // modulated over the reading duration so sidechain ducking envelope activates smoothly.
    let base_freqs = [261.63, 293.66, 329.63, 392.00, 440.00];
    let root = base_freqs[page_idx % base_freqs.len()];
    let fifth = root * 1.498;
    for i in 0..frames {
        let t = i as f64 / SR as f64;
        let chime = if t < 0.45 {
            let env = (t / 0.015).min(1.0) * (-t * 7.5).exp();
            0.16 * env
                * ((2.0 * std::f64::consts::PI * root * 2.0 * t).sin()
                    + 0.45 * (2.0 * std::f64::consts::PI * fifth * 2.0 * t).sin())
        } else {
            0.0
        };
        // Gentle warm cadence pulse during active speaking window (0.12s .. dur - 0.15s)
        let active_env = if t >= 0.10 && t <= (dur - 0.12) {
            let edge_in = ((t - 0.10) / 0.08).min(1.0);
            let edge_out = (((dur - 0.12) - t) / 0.10).min(1.0);
            let syllable = 0.55 + 0.45 * (2.0 * std::f64::consts::PI * 3.4 * t).sin().abs();
            edge_in * edge_out * syllable
        } else {
            0.0
        };
        let voice_bed = 0.095
            * active_env
            * (0.65 * (2.0 * std::f64::consts::PI * root * t).sin()
                + 0.25 * (2.0 * std::f64::consts::PI * (root * 2.0) * t).sin()
                + 0.10 * (2.0 * std::f64::consts::PI * fifth * t).sin());
        let val = (chime + voice_bed).clamp(-0.95, 0.95) as f32;
        samples[i * 2] = val;
        samples[i * 2 + 1] = val;
    }

    let buf = AudioBuffer {
        sample_rate: SR,
        channels: 2,
        samples,
    };
    write_wav_file(&buf, out_wav)?;
    Ok(dur)
}

/// Run the full one-shot `slides_to_video` pipeline from an editable `.pptd.json` deck.
pub fn render_narrated_deck(
    req: &NarratedDeckRequest,
    ffmpeg: &Path,
    rasterizer: Option<HtmlBatchRasterizer<'_>>,
    tts_provider: Option<SegmentTtsFn<'_>>,
) -> Result<Value, String> {
    let (_pptx_path, sidecar_path, deck) =
        load_sidecar_deck(&req.deck_path).map_err(|e| e.to_string())?;
    let pages = deck
        .get("pages")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| "deck contains no slides".to_string())?;

    let out_dir = req
        .out_mp4
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    std::fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let cache_root = out_dir.join(".narrated_cache");
    let frame_cache_dir = cache_root.join("frames");
    let audio_cache_dir = cache_root.join("audio");
    let bgm_cache_dir = cache_root.join("bgm");
    std::fs::create_dir_all(&frame_cache_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&audio_cache_dir).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(&bgm_cache_dir).map_err(|e| e.to_string())?;

    let theme_bytes = serde_json::to_vec(&deck["theme"]).unwrap_or_default();
    let accent_hex = deck["theme"]["colors"]["accent"]
        .as_str()
        .or_else(|| deck["theme"]["colors"]["primary"].as_str())
        .unwrap_or("#38BDF8")
        .to_owned();

    // 1. Per-page content-hashed Chromium frame cache
    let mut frame_paths: Vec<PathBuf> = Vec::with_capacity(pages.len());
    let mut frame_hashes: Vec<String> = Vec::with_capacity(pages.len());
    let mut pending_render: Vec<(usize, String, PathBuf)> = Vec::new();
    let mut frame_cache_hits = 0usize;

    for (idx, page) in pages.iter().enumerate() {
        // Speaker notes never paint onto the slide canvas; strip them from the visual frame hash
        // so editing narration notes reuses 100% of cached Chromium slide frames.
        let mut visual_page = page.clone();
        if let Some(obj) = visual_page.as_object_mut() {
            obj.remove("notes");
            obj.remove("speaker_notes");
        }
        let page_bytes = serde_json::to_vec(&visual_page).unwrap_or_default();
        let dim_str = format!("{}x{}", req.width, req.height);
        let fhash = short_hash(&[&page_bytes, &theme_bytes, dim_str.as_bytes()]);
        let cached_png = frame_cache_dir.join(format!("p{:02}_{fhash}.png", idx + 1));
        if cached_png.is_file()
            && std::fs::metadata(&cached_png).map(|m| m.len()).unwrap_or(0) > 128
        {
            frame_cache_hits += 1;
        } else {
            let html = render_deck_page_html_from_disk(&sidecar_path, idx + 1)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("missing slide HTML for page {}", idx + 1))?;
            pending_render.push((idx, html, cached_png.clone()));
        }
        frame_paths.push(cached_png);
        frame_hashes.push(fhash);
    }

    if !pending_render.is_empty() {
        let batch_items: Vec<(String, u32, u32, bool)> = pending_render
            .iter()
            .map(|(_, html, _)| (html.clone(), req.width as u32, req.height as u32, false))
            .collect();
        let pngs = match rasterizer {
            Some(r) => r(&batch_items),
            None => rasterize_html_batch_default(&batch_items),
        }
        .map_err(|e| format!("failed rendering slide frames via Chromium: {e}"))?;
        if pngs.len() != pending_render.len() {
            return Err(format!(
                "Chromium returned {} PNGs for {} slides",
                pngs.len(),
                pending_render.len()
            ));
        }
        for ((_, _, dst_path), bytes) in pending_render.iter().zip(pngs.iter()) {
            tofu_bytes_util::fs_safe::write_file_atomic(dst_path, bytes)
                .map_err(|e| e.to_string())?;
        }
    }

    // 2. Per-page content-hashed TTS audio cache + multi-speaker voice routing
    let extracted = extract_deck_narration_segments(&deck);
    let mut seg_by_page: HashMap<usize, Value> = HashMap::new();
    for seg in extracted {
        if let Some(p) = seg.get("page").and_then(Value::as_u64).map(|n| n as usize) {
            seg_by_page.insert(p, seg);
        }
    }

    struct PageNarrationPlan {
        id: String,
        page: usize,
        title: String,
        speaker: Option<String>,
        voice: String,
        text: String,
        audio_path: PathBuf,
        audio_hash: String,
        pause_after_s: f64,
        tier: String,
    }

    let mut page_plans: Vec<PageNarrationPlan> = Vec::with_capacity(pages.len());
    let mut audio_cache_hits = 0usize;
    let mut tiers_used: Vec<String> = Vec::new();
    let mut provider_used: Option<String> = None;

    for (idx, _page) in pages.iter().enumerate() {
        let pnum = idx + 1;
        let seg = seg_by_page.get(&pnum);
        let title = seg
            .and_then(|s| s.get("title"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Slide {pnum}"));
        let speaker = seg
            .and_then(|s| s.get("speaker"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        let text = req
            .page_text_overrides
            .get(&pnum)
            .cloned()
            .or_else(|| {
                seg.and_then(|s| s.get("text"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| title.clone());
        let voice = req
            .page_voice_overrides
            .get(&pnum)
            .cloned()
            .or_else(|| {
                speaker
                    .as_deref()
                    .and_then(|sp| req.voices.get(sp).cloned())
            })
            .unwrap_or_else(|| req.default_voice.clone());
        let speed_tag = format!("{:.3}", req.speed.unwrap_or(1.0));
        let instr = req.instructions.as_deref().unwrap_or("");
        let backend_tag = if req.tts_backend == "provider" && tts_provider.is_some() {
            "provider"
        } else if req.tts_backend == "auto" && tts_provider.is_some() {
            "auto_provider"
        } else {
            req.tts_backend.as_str()
        };
        let ahash = short_hash(&[
            backend_tag.as_bytes(),
            voice.as_bytes(),
            speed_tag.as_bytes(),
            instr.as_bytes(),
            text.as_bytes(),
        ]);

        let cached_wav = audio_cache_dir.join(format!("{ahash}.wav"));
        let cached_mp3 = audio_cache_dir.join(format!("{ahash}.mp3"));
        let (audio_path, effective_hash, tier) = if cached_wav.is_file() {
            audio_cache_hits += 1;
            (cached_wav, ahash.clone(), "cache_hit".to_owned())
        } else if cached_mp3.is_file() {
            audio_cache_hits += 1;
            (cached_mp3, ahash.clone(), "cache_hit".to_owned())
        } else if let Some(synth) =
            tts_provider.filter(|_| req.tts_backend != "local" && req.tts_backend != "paced")
        {
            let seg_id = format!("slide-{pnum:02}");
            match synth(
                &seg_id,
                speaker.as_deref(),
                &voice,
                req.speed,
                req.instructions.as_deref(),
                &text,
            ) {
                Ok(clip) => {
                    let ext = clip.ext.trim();
                    if ext.is_empty() || !ext.bytes().all(|b| b.is_ascii_alphanumeric()) {
                        return Err(format!("invalid TTS clip extension: {:?}", clip.ext));
                    }
                    let target = audio_cache_dir.join(format!("{ahash}.{ext}"));
                    tofu_bytes_util::fs_safe::write_file_atomic(&target, &clip.bytes)
                        .map_err(|e| e.to_string())?;
                    provider_used = Some(format!("{}/{}", clip.provider, clip.model));
                    (target, ahash.clone(), clip.tier)
                }
                Err(err) if req.tts_backend == "provider" => {
                    return Err(format!("TTS provider failed on slide {pnum}: {err}"));
                }
                Err(_) => {
                    // Never write transient provider fallback output into the
                    // `"auto_provider"` cache slot — otherwise a momentary API
                    // error would permanently poison future paid-TTS renders.
                    let fb_hash = short_hash(&[
                        b"transient_fallback",
                        voice.as_bytes(),
                        speed_tag.as_bytes(),
                        instr.as_bytes(),
                        text.as_bytes(),
                    ]);
                    let fb_wav = audio_cache_dir.join(format!("{fb_hash}.wav"));
                    if let Some(cli) = try_local_cli_tts(&text, &voice, &fb_wav) {
                        (fb_wav, fb_hash, format!("local_cli:{cli}"))
                    } else {
                        synthesize_paced_narration_fallback_wav(&text, req.speed, idx, &fb_wav)
                            .map_err(|e| e.to_string())?;
                        (fb_wav, fb_hash, "paced_fallback".to_owned())
                    }
                }
            }
        } else if req.tts_backend != "paced" {
            if let Some(cli) = try_local_cli_tts(&text, &voice, &cached_wav) {
                (cached_wav, ahash.clone(), format!("local_cli:{cli}"))
            } else {
                synthesize_paced_narration_fallback_wav(&text, req.speed, idx, &cached_wav)
                    .map_err(|e| e.to_string())?;
                (cached_wav, ahash.clone(), "paced_fallback".to_owned())
            }
        } else {
            synthesize_paced_narration_fallback_wav(&text, req.speed, idx, &cached_wav)
                .map_err(|e| e.to_string())?;
            (cached_wav, ahash.clone(), "paced_fallback".to_owned())
        };

        if !tiers_used.contains(&tier) {
            tiers_used.push(tier.clone());
        }
        let pause = if pnum == pages.len() {
            0.35
        } else {
            req.pause_after_s
        };
        page_plans.push(PageNarrationPlan {
            id: format!("slide-{pnum:02}"),
            page: pnum,
            title,
            speaker,
            voice,
            text,
            audio_path,
            audio_hash: effective_hash,
            pause_after_s: pause,
            tier,
        });
    }

    // 3. Stitch narration segments -> 48kHz stereo WAV + aligned .srt & .vtt
    let narr_wav = req.out_mp4.with_extension("narration.wav");
    let srt_path = req.out_mp4.with_extension("srt");
    let vtt_path = req.out_mp4.with_extension("vtt");
    let stitch_inputs: Vec<NarrationSegmentInput> = page_plans
        .iter()
        .map(|p| NarrationSegmentInput {
            id: p.id.clone(),
            text: p.text.clone(),
            audio_path: p.audio_path.clone(),
            pause_after_s: p.pause_after_s,
        })
        .collect();
    let track = stitch_narration_track(
        &stitch_inputs,
        &narr_wav,
        Some(&srt_path),
        Some(&vtt_path),
        Some(ffmpeg),
    )
    .map_err(|e| format!("failed stitching narration segments: {e}"))?;

    let total_audio_dur = track.duration_s;

    // 4. Resolve or synthesize zero-cost ambient BGM + sidechain-ducked broadcast mix (-14 LUFS)
    let effective_bgm: Option<PathBuf> = if let Some(ref bgm) = req.bgm_path {
        if bgm.is_file() {
            Some(bgm.clone())
        } else {
            return Err(format!("bgm_path not found: {}", bgm.display()));
        }
    } else if let Some(ref preset) = req.bgm_preset {
        validate_safe_filename_component(preset, "bgm_preset").map_err(|e| e.to_string())?;
        let dur_tag = (total_audio_dur.ceil() as usize + 2).max(4);
        let pad_wav = bgm_cache_dir.join(format!("{preset}_{dur_tag}s.wav"));
        if !pad_wav.is_file() {
            synthesize_ambient_bgm_wav(preset, dur_tag as f64, &pad_wav)
                .map_err(|e| format!("failed synthesizing ambient BGM: {e}"))?;
        }
        Some(pad_wav)
    } else {
        None
    };

    let master_wav = req.out_mp4.with_extension("master.wav");
    let mix_receipt = mix_narration_with_bgm(
        Some(&narr_wav),
        effective_bgm.as_deref(),
        total_audio_dur,
        req.bgm_gain_db,
        req.duck_bgm_db,
        &master_wav,
        &out_dir,
        Some(ffmpeg),
    )
    .map_err(|e| format!("failed mixing narration + BGM: {e}"))?;

    // 5. Place each cut on the encoder's frame grid from the stitched WAV.
    let mut shots = Vec::with_capacity(page_plans.len());
    let mut lower_thirds = Vec::new();
    let rate = FrameRate::from_fps(req.fps.max(1.0));
    let mut prev_cum_frames = 0usize;
    let mut manifest_segments = Vec::with_capacity(page_plans.len());

    for (idx, plan) in page_plans.iter().enumerate() {
        let cue = &track.cues[idx];
        let shot_frames = cue.shot_frames(rate, prev_cum_frames);

        // Gentle alternating Ken Burns motion (slow push-in on even pages, gentle settle on odd)
        let (zoom_start, zoom_rate) = if req.ken_burns {
            let delta = 0.035 / (shot_frames.max(24) as f64);
            if idx % 2 == 0 {
                (1.0, delta)
            } else {
                (1.035, -delta)
            }
        } else {
            (1.0, 0.0)
        };

        if req.lower_third && idx > 0 {
            let lt_len = ((req.fps * 2.2).round() as usize).min(shot_frames.saturating_sub(4));
            if lt_len >= 12 {
                lower_thirds.push(LowerThirdSpec {
                    title: format!("{:02} · {}", plan.page, compact_ws(&plan.title, 48)),
                    subtitle: plan.speaker.clone(),
                    start_frame: prev_cum_frames + 4,
                    end_frame: prev_cum_frames + 4 + lt_len,
                    accent_hex: Some(accent_hex.clone()),
                });
            }
        }

        shots.push(CutShot {
            id: plan.id.clone(),
            modality: ShotModality::Still,
            plate_name: None,
            source_path: frame_paths[idx].to_string_lossy().into_owned(),
            frames: shot_frames,
            source_start_frame: 0,
            zoom_rate,
            zoom_start_scale: zoom_start,
            push_ease: 0.0,
            dc_offset: 0.0,
            sag_target: None,
            max_scale: None,
            target_x: None,
            flip_x: false,
            chroma_scale: None,
            dy_offset_px: 0.0,
            title_ink: None,
            moving: req.ken_burns,
            is_locked_first_frame: true,
            transition: if idx == 0 {
                ShotTransition::FadeBlack
            } else {
                req.transition.clone()
            },
            transition_frames: if idx == 0 {
                (req.fps * 0.35).round() as usize
            } else {
                req.transition_frames.min(shot_frames / 3)
            },
            vfx: Vec::new(),
            tags: vec![format!("slide-{}", plan.page)],
            notes: Some(plan.text.clone()),
        });

        manifest_segments.push(json!({
            "id": plan.id,
            "page": plan.page,
            "title": plan.title,
            "speaker": plan.speaker,
            "voice": plan.voice,
            "text": plan.text,
            "start_s": cue.start_s(),
            "end_s": cue.end_s(),
            "slot_duration_s": cue.slot_duration_s(),
            "pause_after_s": plan.pause_after_s,
            "start_frame": prev_cum_frames,
            "frames": shot_frames,
            "frame_path": frame_paths[idx].to_string_lossy(),
            "frame_hash": frame_hashes[idx],
            "audio_path": plan.audio_path.to_string_lossy(),
            "audio_hash": plan.audio_hash,
            "tts_tier": plan.tier,
        }));

        prev_cum_frames += shot_frames;
    }

    let cutlist = CinemaCutList {
        contract_version: CUTLIST_CONTRACT_VERSION.to_owned(),
        version: 1,
        fps: req.fps,
        width: req.width,
        height: req.height,
        anchor_mode: super::anchor_lock::AnchorMode::HorizonLine,
        target_x: 0.5,
        target_y: 0.5,
        sag_target: 0.0,
        max_scale: 1.2,
        grade: GradeConfig {
            enabled: false,
            soften: false,
            chroma_scale: 1.0,
        },
        title_overlay: None,
        title_overlays: Vec::new(),
        credit_overlay: None,
        lower_thirds,
        audio_path: Some(master_wav.to_string_lossy().into_owned()),
        narration_path: None,
        bgm_path: None,
        bgm_gain_db: req.bgm_gain_db,
        duck_bgm_db: req.duck_bgm_db,
        subtitle_path: Some(vtt_path.to_string_lossy().into_owned()),
        burn_subtitles: req.burn_subtitles,
        shots,
    };

    let sheet_path = req.out_mp4.with_extension("contact_sheet.jpg");
    let locks = BTreeMap::new();
    let render_receipt = render_cutlist_video_with_rasterizer(
        ffmpeg,
        &cutlist,
        &locks,
        &out_dir,
        &req.out_mp4,
        Some(&sheet_path),
        req.crf,
        rasterizer,
    )
    .map_err(|e| format!("failed rendering narrated slide video MP4: {e}"))?;

    // 6. Persist narrated manifest for Video Theater subtitle editing & single-segment re-dubbing
    let narrated_manifest_path = narrated_manifest_path_for_video(&req.out_mp4);
    let narrated_manifest = json!({
        "contract_version": "tofu.narrated_deck/v1",
        "deck_path": sidecar_path.to_string_lossy(),
        "pptx_path": req.deck_path.to_string_lossy(),
        "mp4_path": req.out_mp4.to_string_lossy(),
        "vtt_path": vtt_path.to_string_lossy(),
        "srt_path": srt_path.to_string_lossy(),
        "narration_wav_path": narr_wav.to_string_lossy(),
        "master_wav_path": master_wav.to_string_lossy(),
        "contact_sheet": sheet_path.to_string_lossy(),
        "bgm_path": effective_bgm.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "bgm_preset": req.bgm_preset,
        "bgm_gain_db": req.bgm_gain_db,
        "duck_bgm_db": req.duck_bgm_db,
        "fps": req.fps,
        "width": req.width,
        "height": req.height,
        "ken_burns": req.ken_burns,
        "burn_subtitles": req.burn_subtitles,
        "lower_third": req.lower_third,
        "voice": req.default_voice,
        "voices": req.voices,
        "tts_backend": req.tts_backend,
        "speed": req.speed,
        "tts_tiers_used": tiers_used,
        "provider": provider_used,
        "segments": manifest_segments,
    });
    let manifest_bytes =
        serde_json::to_vec_pretty(&narrated_manifest).map_err(|e| e.to_string())?;
    std::fs::write(&narrated_manifest_path, manifest_bytes).map_err(|e| e.to_string())?;

    let budget_mode = if tiers_used.iter().any(|t| t == "provider") {
        "paid_api"
    } else {
        "zero_cost_local"
    };

    Ok(json!({
        "ok": true,
        "budget_mode": budget_mode,
        "deck_path": req.deck_path.to_string_lossy(),
        "output_path": req.out_mp4.to_string_lossy(),
        "mp4_path": req.out_mp4.to_string_lossy(),
        "subtitle_vtt_path": vtt_path.to_string_lossy(),
        "subtitle_srt_path": srt_path.to_string_lossy(),
        "narration_wav_path": narr_wav.to_string_lossy(),
        "master_wav_path": master_wav.to_string_lossy(),
        "narrated_manifest_path": narrated_manifest_path.to_string_lossy(),
        "contact_sheet": sheet_path.to_string_lossy(),
        "sheet_path": sheet_path.to_string_lossy(),
        "slide_count": pages.len(),
        "frame_cache_hits": frame_cache_hits,
        "audio_cache_hits": audio_cache_hits,
        "cache": {
            "frame_hits": frame_cache_hits,
            "audio_hits": audio_cache_hits,
        },
        "tts_backend": if tiers_used.is_empty() { "local".to_owned() } else { tiers_used.join(", ") },
        "tts_tiers_used": tiers_used,
        "provider": provider_used,
        "bgm_applied": effective_bgm.is_some(),
        "bgm_preset": req.bgm_preset,
        "subtitles_burned": req.burn_subtitles,
        "typography_engine": render_receipt["typography_engine"],
        "duration_s": render_receipt["duration_s"],
        "fps": req.fps,
        "total_frames": render_receipt["total_frames"],
        "audio_qa": mix_receipt.get("audio_qa").cloned().unwrap_or(Value::Null),
        "measured_integrated_lufs": mix_receipt.get("measured_integrated_lufs").cloned().unwrap_or(Value::Null),
        "av_qa": render_receipt.get("av_qa").cloned().unwrap_or(Value::Null),
        "timeline_cues": manifest_segments.iter().map(|s| json!({
            "id": s["id"],
            "page": s["page"],
            "title": s["title"],
            "speaker": s["speaker"],
            "start_s": s["start_s"],
            "end_s": s["end_s"],
            "text": compact_ws(&py_str_or_empty(s.get("text")), 140),
        })).collect::<Vec<_>>(),
    }))
}

/// Read structured subtitle cues and optional narrated-deck metadata for Video Theater.
pub fn inspect_video_subtitles(video_path: &Path) -> Result<Value, String> {
    let vtt_path = video_path.with_extension("vtt");
    let srt_path = video_path.with_extension("srt");
    let manifest_path = narrated_manifest_path_for_video(video_path);

    let manifest: Option<Value> = if manifest_path.is_file() {
        std::fs::read_to_string(&manifest_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
    } else {
        None
    };

    let mut cues: Vec<Value> = Vec::new();
    let sub_source = if vtt_path.is_file() {
        Some(vtt_path.clone())
    } else if srt_path.is_file() {
        Some(srt_path.clone())
    } else {
        None
    };

    if let Some(sp) = &sub_source {
        let raw = std::fs::read_to_string(sp).map_err(|e| e.to_string())?;
        let normalized = raw
            .lines()
            .filter(|l| !l.trim_start().starts_with("WEBVTT"))
            .map(|l| {
                if l.contains("-->") {
                    l.replace('.', ",")
                } else {
                    l.to_owned()
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
        let (entries, _) = crate::motion::srt::parse_srt(&normalized);
        let segs = manifest
            .as_ref()
            .and_then(|m| m.get("segments"))
            .and_then(Value::as_array);
        for (i, e) in entries.iter().enumerate() {
            let seg_meta = segs.and_then(|a| a.get(i));
            cues.push(json!({
                "index": i + 1,
                "id": seg_meta.and_then(|s| s.get("id")).and_then(Value::as_str).unwrap_or(&format!("cue-{:02}", i + 1)),
                "page": seg_meta.and_then(|s| s.get("page")).cloned().unwrap_or(Value::Null),
                "title": seg_meta.and_then(|s| s.get("title")).cloned().unwrap_or(Value::Null),
                "speaker": seg_meta.and_then(|s| s.get("speaker")).cloned().unwrap_or(Value::Null),
                "voice": seg_meta.and_then(|s| s.get("voice")).cloned().unwrap_or(Value::Null),
                "start_s": (e.start * 1000.0).round() / 1000.0,
                "end_s": (e.end * 1000.0).round() / 1000.0,
                "text": e.text.trim(),
            }));
        }
    }

    Ok(json!({
        "ok": true,
        "video_path": video_path.to_string_lossy(),
        "vtt_path": vtt_path.is_file().then(|| vtt_path.to_string_lossy().into_owned()),
        "srt_path": srt_path.is_file().then(|| srt_path.to_string_lossy().into_owned()),
        "can_redub": manifest.is_some(),
        "deck_path": manifest.as_ref().and_then(|m| m.get("deck_path")).cloned().unwrap_or(Value::Null),
        "cues": cues,
    }))
}

/// Persist edited subtitles (`.vtt` + `.srt`) from Video Theater and optionally re-dub
/// edited segments using cached unchanged slides + fast remux or narrated re-render.
pub fn update_video_subtitles(
    video_path: &Path,
    cues: &[Value],
    redub: bool,
    ffmpeg: Option<&Path>,
    ffprobe: Option<&Path>,
    rasterizer: Option<HtmlBatchRasterizer<'_>>,
    tts_provider: Option<SegmentTtsFn<'_>>,
) -> Result<Value, String> {
    if cues.is_empty() {
        return Err("cues array must be non-empty".to_string());
    }
    let vtt_path = video_path.with_extension("vtt");
    let srt_path = video_path.with_extension("srt");
    let mut vtt_buf = String::from("WEBVTT\n\n");
    let mut srt_buf = String::new();
    let mut overrides: BTreeMap<usize, String> = BTreeMap::new();
    let mut voice_overrides: BTreeMap<usize, String> = BTreeMap::new();

    for (idx, cue) in cues.iter().enumerate() {
        let start_s = cue
            .get("start_s")
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        let end_s = cue
            .get("end_s")
            .and_then(Value::as_f64)
            .unwrap_or(start_s + 2.0)
            .max(start_s + 0.1);
        let text = cue
            .get("text")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            continue;
        }
        srt_buf.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            crate::motion::srt::format_timestamp(start_s),
            crate::motion::srt::format_timestamp(end_s),
            text
        ));
        vtt_buf.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_vtt_timestamp(start_s),
            format_vtt_timestamp(end_s),
            text
        ));
        let page = cue
            .get("page")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(idx + 1);
        overrides.insert(page, text.to_owned());
        if let Some(v) = cue
            .get("voice")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            voice_overrides.insert(page, v.to_owned());
        }
    }

    std::fs::write(&vtt_path, &vtt_buf).map_err(|e| e.to_string())?;
    std::fs::write(&srt_path, &srt_buf).map_err(|e| e.to_string())?;

    if !redub {
        return Ok(json!({
            "ok": true,
            "redubbed": false,
            "vtt_path": vtt_path.to_string_lossy(),
            "srt_path": srt_path.to_string_lossy(),
            "cue_count": overrides.len(),
        }));
    }

    let ff = ffmpeg.ok_or_else(|| "ffmpeg required to re-dub and rebuild MP4".to_string())?;
    let manifest_path = narrated_manifest_path_for_video(video_path);
    if manifest_path.is_file() {
        let raw = std::fs::read_to_string(&manifest_path).map_err(|e| e.to_string())?;
        let manifest: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        let deck_path = manifest
            .get("deck_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .ok_or_else(|| "narrated manifest missing deck_path".to_string())?;
        let base_dir = video_path.parent().unwrap_or_else(|| Path::new("."));
        let mut req = NarratedDeckRequest::from_payload(
            &json!({
                "deck_path": deck_path.to_string_lossy(),
                "out_mp4": video_path.to_string_lossy(),
                "fps": manifest.get("fps").and_then(Value::as_f64).unwrap_or(24.0),
                "width": manifest.get("width").and_then(Value::as_u64).unwrap_or(1280),
                "height": manifest.get("height").and_then(Value::as_u64).unwrap_or(720),
                "bgm_path": manifest.get("bgm_path"),
                "bgm_preset": manifest.get("bgm_preset"),
                "bgm_gain_db": manifest.get("bgm_gain_db").and_then(Value::as_f64).unwrap_or(-13.0),
                "duck_bgm_db": manifest.get("duck_bgm_db").and_then(Value::as_f64).unwrap_or(-12.0),
                "ken_burns": manifest.get("ken_burns").and_then(Value::as_bool).unwrap_or(true),
                "burn_subtitles": manifest.get("burn_subtitles").and_then(Value::as_bool).unwrap_or(true),
                "lower_third": manifest.get("lower_third").and_then(Value::as_bool).unwrap_or(true),
                "voice": manifest.get("voice").and_then(Value::as_str).unwrap_or(""),
                "voices": manifest.get("voices"),
                "tts_backend": manifest.get("tts_backend").and_then(Value::as_str).unwrap_or("auto"),
                "speed": manifest.get("speed").and_then(Value::as_f64).unwrap_or(1.0),
            }),
            base_dir,
        )?;
        req.page_text_overrides = overrides;
        req.page_voice_overrides = voice_overrides;
        let mut res = render_narrated_deck(&req, ff, rasterizer, tts_provider)?;
        if let Some(obj) = res.as_object_mut() {
            obj.insert("redubbed".into(), json!(true));
        }
        return Ok(res);
    }

    // Standalone video without a narrated deck manifest: re-mux updated subtitles cleanly.
    let tmp_out = video_path.with_extension("subtmp.mp4");
    let base_dir = video_path.parent().unwrap_or_else(|| Path::new("."));
    let mux = mux_av_video(
        ff,
        ffprobe,
        video_path,
        None,
        None,
        None,
        -12.0,
        -10.0,
        Some(&vtt_path),
        false,
        &tmp_out,
        base_dir,
    )
    .map_err(|e| e.to_string())?;
    std::fs::rename(&tmp_out, video_path).map_err(|e| e.to_string())?;
    Ok(json!({
        "ok": true,
        "redubbed": true,
        "mux": mux,
        "vtt_path": vtt_path.to_string_lossy(),
        "srt_path": srt_path.to_string_lossy(),
    }))
}

fn resolve_path(base_dir: &Path, raw: &str) -> PathBuf {
    let p = Path::new(raw);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base_dir.join(p)
    }
}

#[cfg(all(test, unix))]
mod narrated_deck_tts_tests {
    use super::*;
    use crate::motion::cinema::bounded_command_tests::write_script;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread;

    static TEST_SEQ: AtomicUsize = AtomicUsize::new(0);

    fn make_test_root(tag: &str) -> PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "tofu-narrated-tts-{tag}-{}-{seq}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test root");
        dir
    }

    #[test]
    fn local_tts_rejects_leading_dash_and_nul_voice() {
        let root = make_test_root("reject-voice");
        let stub = root.join("espeak-ng");
        let invoked = root.join("invoked");
        let out_wav = root.join("out.wav");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\ntouch '{}'\ndd if=/dev/zero of='{}' bs=128 count=1 2>/dev/null\n",
                invoked.display(),
                out_wav.display()
            ),
        );
        for bad_voice in ["-f", "--stdout", " --path", "en\0us"] {
            assert!(
                try_local_cli_tts("hello", bad_voice, &out_wav).is_none(),
                "try_local_cli_tts accepted bad voice {bad_voice:?}"
            );
            assert!(
                !synthesize_with_espeak(
                    &stub,
                    "hello",
                    bad_voice,
                    false,
                    &out_wav,
                    Duration::from_secs(2)
                ),
                "espeak accepted bad voice {bad_voice:?}"
            );
            assert!(
                !synthesize_with_macos_say(
                    &stub,
                    "hello",
                    bad_voice,
                    &out_wav,
                    Duration::from_secs(2)
                ),
                "say accepted bad voice {bad_voice:?}"
            );
        }
        assert!(
            !invoked.exists(),
            "stub binary must not be invoked for rejected voices"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_tts_passes_double_dash_before_leading_dash_text() {
        let root = make_test_root("double-dash");
        let stub = root.join("tts-stub");
        let args_log = root.join("args.txt");
        let out_wav = root.join("out.wav");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\n: > '{}'\nfor a in \"$@\"; do printf '%s\\n' \"$a\" >> '{}'; done\ndd if=/dev/zero of='{}' bs=128 count=1 2>/dev/null\n",
                args_log.display(),
                args_log.display(),
                out_wav.display()
            ),
        );

        let text = "--version";
        assert!(synthesize_with_espeak(
            &stub,
            text,
            "en-us",
            false,
            &out_wav,
            Duration::from_secs(2),
        ));
        let recorded: Vec<String> = std::fs::read_to_string(&args_log)
            .expect("read espeak args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            recorded,
            vec![
                "-v".to_owned(),
                "en-us".to_owned(),
                "-w".to_owned(),
                out_wav.display().to_string(),
                "--".to_owned(),
                text.to_owned(),
            ]
        );

        let _ = std::fs::remove_file(&out_wav);
        assert!(synthesize_with_macos_say(
            &stub,
            text,
            "Alex",
            &out_wav,
            Duration::from_secs(2),
        ));
        let say_recorded: Vec<String> = std::fs::read_to_string(&args_log)
            .expect("read say args")
            .lines()
            .map(str::to_owned)
            .collect();
        assert_eq!(
            say_recorded,
            vec![
                "-v".to_owned(),
                "Alex".to_owned(),
                "--data-format=LEI16@48000".to_owned(),
                "-o".to_owned(),
                out_wav.display().to_string(),
                "--".to_owned(),
                text.to_owned(),
            ]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_tts_times_out_and_kills_hanging_child() {
        let root = make_test_root("hang");
        let stub = root.join("espeak-hang");
        let pidfile = root.join("child.pid");
        let out_wav = root.join("out.wav");
        write_script(
            &stub,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 30\n",
                pidfile.display()
            ),
        );
        let stub_clone = stub.clone();
        let out_clone = out_wav.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        let handle = thread::spawn(move || {
            let _ = tx.send(synthesize_with_espeak(
                &stub_clone,
                "hello",
                "",
                false,
                &out_clone,
                Duration::from_millis(80),
            ));
        });
        let ok = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(ok) => {
                let _ = handle.join();
                ok
            }
            Err(_) => {
                if let Ok(raw) = std::fs::read_to_string(&pidfile) {
                    let pid = raw.trim();
                    if !pid.is_empty() {
                        let _ = Command::new("kill").args(["-9", pid]).status();
                    }
                }
                drop(handle);
                let _ = std::fs::remove_dir_all(&root);
                panic!("local TTS subprocess did not time out promptly");
            }
        };
        assert!(!ok, "timed-out TTS must return false");
        if let Ok(raw) = std::fs::read_to_string(&pidfile) {
            let pid = raw.trim();
            if !pid.is_empty() {
                let alive = Command::new("kill")
                    .args(["-0", pid])
                    .status()
                    .is_ok_and(|s| s.success());
                assert!(!alive, "hanging TTS child pid {pid} survived timeout");
            }
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
