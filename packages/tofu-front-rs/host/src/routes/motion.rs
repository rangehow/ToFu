//! Native Rust handlers for motion-video static contracts, environment probe,
//! input validation, and finished job delivery (mirrors `packages/tofu-front-rs/host/src/routes`):
//! - `GET` / `HEAD` `/api/v4/motion/status` (render-chain binary probe + TTS check)
//! - `GET` / `HEAD` `/api/v4/motion/shot-recipes` (static catalog)
//! - `GET` / `HEAD` `/api/v4/motion/audio-contract` (static audio plan template)
//! - `POST` `/api/v4/motion/videos` (strict payload validation; live launch falls through)
//! - `GET` / `HEAD` `/api/v4/motion/videos/poll/{task_id}` (idle fast-path)
//! - `POST` `/api/v4/motion/videos/abort/{task_id}` (idle fast-path)
//! - `GET` / `HEAD` `/api/v4/motion/videos/{task_id}/file` (raw conditional/Range)
//! - `GET` / `HEAD` `/api/v4/motion/videos/{task_id}/scenes` (finished job `scenes.json`)
//! - `GET` / `HEAD` `/api/v4/motion/videos/{task_id}/scenes/{scene_id}/file` (raw MP4)
//! - `POST` `/api/v4/motion/videos/{task_id}/scenes/{scene_id}/{regen,edit,revert}`
//! - `POST` `/api/v4/motion/videos/{task_id}/subtitle-style`
//!
//! Dynamic fallthrough: if `<data_dir>/motion_video/jobs/{task_id}` exists with
//! missing `job.json` or `state == "running"`, returns `None` so Python's live
//! `_motion_runtime` answers authoritatively.

pub(crate) mod cinema_api;
mod finished_poll;
pub mod media_providers;
mod replacement_media;
mod speech;
mod subtitle_task;

pub use media_providers::{
    generate_audio_stem_owned, generate_image_owned, generate_video_owned,
    stock_orientation_for_aspect,
};
pub use replacement_media::{
    resolve_replacement_media, resolve_replacement_media_for_aspect, ReplacementMedia,
};
pub use speech::synthesize_motion_speech;

pub use subtitle_task::{
    InitialMotionSource, SceneOperation, StartInitialVideo, StartMotionFilm, StartSceneRevision,
    SubtitleTaskPort, SubtitleTaskReplay, FILM_TASK_PREFIX, INITIAL_TASK_PREFIX, SCENE_TASK_PREFIX,
    SUBTITLE_TASK_PREFIX,
};

use crate::auth::AuthContext;
use crate::routes::{
    parse_json_body, percent_decode_segment, query_param, require_owner_id, serve_conditional_file,
    tenant_id_str, v4_bad_request, v4_conditional_read_response, v4_json_response, v4_not_found,
    v4_problem_with_code, v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response, StatusCode};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use tofu_contracts::generated_storage_v2::MAX_FRAME_BODY_BYTES;
use tofu_core_utils::json_store::read_regular_nofollow_to_string_bounded;

const SHOT_RECIPES_JSON: &str = r#"{"contract_version":"motion-shot-v1","count":13,"recipes":[{"constraints":["one dominant truthful number","supporting evidence must not invent data","resolved number remains readable during the hold"],"contract_version":"motion-shot-v1","craft_role":"opening-hook","duration_s":[3.0,5.0],"energy":5,"hold_s":0.6,"id":"hook-counter-burst","motion_family":"metric-impact","phases":4,"qa_progresses":[0.05,0.46,0.78,0.94],"role":"hook","rule":"Open on one oversized proof point, then burst supporting evidence around it; establish value before explanation."},{"constraints":["few short phrases only","takeover subject visibly displaces the setup","do not repeat the same tagline later"],"contract_version":"motion-shot-v1","craft_role":"takeover","duration_s":[5.0,8.0],"energy":5,"hold_s":0.7,"id":"takeover-ticker-displace","motion_family":"kinetic-type","phases":4,"qa_progresses":[0.06,0.48,0.79,0.94],"role":"hook","rule":"Build a controlled phrase ticker, then let one subject displace it and own the frame; the takeover must advance the story."},{"constraints":["accumulation stays legible at its peak","one focal victim anchors the problem","the scene resolves instead of ending in clutter"],"contract_version":"motion-shot-v1","craft_role":"problem","duration_s":[4.0,6.0],"energy":3,"hold_s":0.55,"id":"problem-mockup-overwhelm","motion_family":"card-accumulation","phases":4,"qa_progresses":[0.08,0.52,0.8,0.94],"role":"problem","rule":"Show the concrete pain first, using controlled accumulation and one overwhelmed focal object instead of generic text."},{"constraints":["input, transformation and output are all visible","camera follows causality rather than wandering","final state explains the claim without narration"],"contract_version":"motion-shot-v1","craft_role":"concept-demo","duration_s":[6.0,10.0],"energy":3,"hold_s":0.65,"id":"concept-demo-decode-pan","motion_family":"causal-camera","phases":4,"qa_progresses":[0.07,0.5,0.79,0.94],"role":"mechanism","rule":"Reveal a mechanism in spatial stages: input, transformation, output. Camera movement must follow the causal chain."},{"constraints":["real interface evidence is preferred","camera lands on the exact feature being discussed","text remains sharp at the closest camera position"],"contract_version":"motion-shot-v1","craft_role":"demo","duration_s":[5.0,9.0],"energy":3,"hold_s":0.7,"id":"demo-page-scroll-spotlight","motion_family":"product-demo","phases":4,"qa_progresses":[0.06,0.5,0.8,0.95],"role":"mechanism","rule":"Use a real product or page view, travel to the claimed feature and hold on the exact visible evidence."},{"constraints":["metric is cited and truthful","visual evidence supports the same metric","number and unit remain readable together"],"contract_version":"motion-shot-v1","craft_role":"metric","duration_s":[5.0,8.0],"energy":4,"hold_s":0.65,"id":"metric-video-text-pivot","motion_family":"evidence-pivot","phases":4,"qa_progresses":[0.07,0.53,0.8,0.94],"role":"evidence","rule":"Let one truthful metric dominate, then pivot to the visual evidence that explains it. Never decorate invented data."},{"constraints":["every logo or source is authentic","the chain has one readable direction","proof resolves into a claim, not a logo wall"],"contract_version":"motion-shot-v1","craft_role":"social-proof","duration_s":[6.0,10.0],"energy":4,"hold_s":0.7,"id":"proof-logo-chain","motion_family":"social-proof-chain","phases":5,"qa_progresses":[0.06,0.5,0.8,0.95],"role":"evidence","rule":"Thread one proof claim through a small chain of recognisable sources or adopters, then resolve on the supported conclusion."},{"constraints":["both sides share a baseline and scale","the meaningful delta is visually explicit","labels cannot swap sides during motion"],"contract_version":"motion-shot-v1","craft_role":"comparison","duration_s":[4.0,6.0],"energy":4,"hold_s":0.65,"id":"comparison-split-cards","motion_family":"split-comparison","phases":3,"qa_progresses":[0.06,0.5,0.79,0.94],"role":"comparison","rule":"Use one shared baseline and a legible before/after split; animate the delta, not two unrelated card entrances."},{"constraints":["the interaction causes a visible state change","cursor and target make physical contact","resolved state is held long enough to verify"],"contract_version":"motion-shot-v1","craft_role":"workflow","duration_s":[4.0,6.0],"energy":3,"hold_s":0.65,"id":"workflow-approve-press","motion_family":"tactile-workflow","phases":4,"qa_progresses":[0.08,0.5,0.8,0.94],"role":"implication","rule":"Stage a real workflow state change and make the consequence visible; avoid a generic dashboard with decorative widgets."},{"constraints":["phrases are short and non-duplicative","one visual anchor persists across phrase changes","last phrase receives a clean reading hold"],"contract_version":"motion-shot-v1","craft_role":"messaging","duration_s":[7.0,8.0],"energy":3,"hold_s":0.8,"id":"messaging-multi-phrase","motion_family":"kinetic-type","phases":3,"qa_progresses":[0.06,0.46,0.8,0.95],"role":"implication","rule":"Sequence a small number of short phrases around one visual anchor; narration and on-screen copy must not duplicate."},{"constraints":["reuse a motif established earlier in the film","brand or takeaway lands only once","final lockup is completely still for the hold"],"contract_version":"motion-shot-v1","craft_role":"brand-reveal","duration_s":[4.0,6.0],"energy":4,"hold_s":1.0,"id":"brand-reveal-assemble-zoom","motion_family":"brand-resolve","phases":5,"qa_progresses":[0.06,0.52,0.76,0.95],"role":"cta","rule":"Resolve the film by assembling its established motif into one clear takeaway or mark, then hold long enough to read."},{"constraints":["orbiting items remain individually recognisable","collapse target is the single CTA","ambient orbit uses deterministic finite motion"],"contract_version":"motion-shot-v1","craft_role":"cta","duration_s":[5.0,8.0],"energy":5,"hold_s":0.85,"id":"cta-orbit-collapse","motion_family":"orbit-cta","phases":5,"qa_progresses":[0.05,0.5,0.79,0.95],"role":"cta","rule":"Orbit a deliberately small set of possibilities, then collapse them into one action or product truth."},{"constraints":["morph preserves a visible shared anchor","only one final action competes for attention","press completes before the final hold"],"contract_version":"motion-shot-v1","craft_role":"cta","duration_s":[4.0,6.0],"energy":4,"hold_s":0.9,"id":"cta-morph-press","motion_family":"tactile-cta","phases":4,"qa_progresses":[0.07,0.5,0.78,0.95],"role":"cta","rule":"Morph the established subject into one action target, then make one tactile press resolve the film."}]}"#;

const AUDIO_CONTRACT_JSON: &str = r#"{"contract_version":"motion-audio-v1","template":{"beat_grid":{"analysis_source":"manual-or-librosa-grid-fit","beat_observations_s":[],"bpm":128.0,"drift_ms":0,"first_beat_valid":false,"match_ratio":0,"max_residual_ms":0,"mean_abs_ms":0,"offset_s":0.2244,"verified":false},"beat_sync_mode":"audit","bgm":{"asset":"audio/bgm.mp3","attribution":"","fade_in_s":1.0,"fade_out_s":1.5,"gain_db":-12,"license":"user-provided","loop":true,"source_url":"","title":"Track title"},"cues":[{"action":"hero subject lands","asset":"audio/impact.wav","duration_s":1.2,"gain_db":-6,"id":"hero-impact","kind":"impact","license":"user-provided","peak_offset_s":0.08,"progress":0.5,"scene_id":"scene-001"}],"mix":{"ducking_db":10,"loudness_lufs":-14,"narration_gain_db":0},"version":"motion-audio-v1"}}"#;

fn shot_recipes_value() -> &'static Value {
    static VAL: OnceLock<Value> = OnceLock::new();
    VAL.get_or_init(|| serde_json::from_str(SHOT_RECIPES_JSON).expect("valid shot recipes JSON"))
}

fn audio_contract_value() -> &'static Value {
    static VAL: OnceLock<Value> = OnceLock::new();
    VAL.get_or_init(|| {
        serde_json::from_str(AUDIO_CONTRACT_JSON).expect("valid audio contract JSON")
    })
}

const SUBTITLE_STYLE_KEYS: [&str; 5] =
    ["font_name", "font_px", "font_scale", "margin_v", "outline"];

const START_MOTION_FIELDS: [&str; 23] = [
    "alignment",
    "aspect",
    "audio_base_dir",
    "audio_plan",
    "audio_plan_path",
    "author_rounds",
    "author_token_budget",
    "burn_in",
    "burn_in_fontsdir",
    "creative_mode",
    "lang",
    "max_scenes",
    "model",
    "narration",
    "parallel",
    "quality",
    "scene_author",
    "scenes_path",
    "speed",
    "srt",
    "srt_path",
    "topic",
    "voice",
];

enum MotionRoute {
    Status,
    ShotRecipes,
    AudioContract,
    CinemaFile,
    CinemaWorkspace,
    CinemaSlidesManifest,
    CinemaSlidesPageHtml,
    CinemaSlidesPatch,
    CinemaSlidesToVideo,
    CinemaVideoSubtitles,
    CinemaApproveQuote,
    CinemaTaste,
    StartVideo,
    PollTask(String),
    AbortTask(String),
    VideoFile { task_id: String },
    Scenes { task_id: String },
    SceneFile { task_id: String, scene_id: String },
    SceneRegen { task_id: String, scene_id: String },
    SceneEdit { task_id: String, scene_id: String },
    SceneRevert { task_id: String, scene_id: String },
    SubtitleStyle { task_id: String },
}

fn match_route(path: &str) -> Option<MotionRoute> {
    if path == "/api/v4/motion/status" {
        return Some(MotionRoute::Status);
    }
    if path == "/api/v4/motion/shot-recipes" {
        return Some(MotionRoute::ShotRecipes);
    }
    if path == "/api/v4/motion/audio-contract" {
        return Some(MotionRoute::AudioContract);
    }
    if path == "/api/v4/motion/cinema/file" {
        return Some(MotionRoute::CinemaFile);
    }
    if path == "/api/v4/motion/cinema/workspace" {
        return Some(MotionRoute::CinemaWorkspace);
    }
    if path == "/api/v4/motion/cinema/slides/manifest" {
        return Some(MotionRoute::CinemaSlidesManifest);
    }
    if path == "/api/v4/motion/cinema/slides/page-html" {
        return Some(MotionRoute::CinemaSlidesPageHtml);
    }
    if path == "/api/v4/motion/cinema/slides/patch" {
        return Some(MotionRoute::CinemaSlidesPatch);
    }
    if path == "/api/v4/motion/cinema/slides/to-video" {
        return Some(MotionRoute::CinemaSlidesToVideo);
    }
    if path == "/api/v4/motion/cinema/video/subtitles" {
        return Some(MotionRoute::CinemaVideoSubtitles);
    }
    if path == "/api/v4/motion/cinema/approve-quote" {
        return Some(MotionRoute::CinemaApproveQuote);
    }
    if path == "/api/v4/motion/cinema/taste" {
        return Some(MotionRoute::CinemaTaste);
    }
    if path == "/api/v4/motion/videos" {
        return Some(MotionRoute::StartVideo);
    }
    let rest = path.strip_prefix("/api/v4/motion/videos/")?;
    let (raw_task, tail) = rest.split_once('/')?;
    if raw_task.is_empty() {
        return None;
    }
    if raw_task == "poll" {
        if !tail.is_empty() && !tail.contains('/') {
            return Some(MotionRoute::PollTask(percent_decode_segment(tail)?));
        }
        return None;
    }
    if raw_task == "abort" {
        if !tail.is_empty() && !tail.contains('/') {
            return Some(MotionRoute::AbortTask(percent_decode_segment(tail)?));
        }
        return None;
    }
    let task_id = percent_decode_segment(raw_task)?;
    if tail == "file" {
        return Some(MotionRoute::VideoFile { task_id });
    }
    if tail == "scenes" {
        return Some(MotionRoute::Scenes { task_id });
    }
    if tail == "subtitle-style" {
        return Some(MotionRoute::SubtitleStyle { task_id });
    }
    if let Some(after_scenes) = tail.strip_prefix("scenes/") {
        let parts: Vec<&str> = after_scenes.split('/').collect();
        if let [raw_scene, action] = parts.as_slice() {
            if !raw_scene.is_empty() {
                let scene_id = percent_decode_segment(raw_scene)?;
                return match *action {
                    "file" => Some(MotionRoute::SceneFile { task_id, scene_id }),
                    "regen" => Some(MotionRoute::SceneRegen { task_id, scene_id }),
                    "edit" => Some(MotionRoute::SceneEdit { task_id, scene_id }),
                    "revert" => Some(MotionRoute::SceneRevert { task_id, scene_id }),
                    _ => None,
                };
            }
        }
    }
    None
}

pub(crate) fn claims_mutation(method: &Method, path: &str) -> bool {
    *method == Method::POST
        && matches!(
            match_route(path),
            Some(
                MotionRoute::StartVideo
                    | MotionRoute::CinemaSlidesPatch
                    | MotionRoute::CinemaSlidesToVideo
                    | MotionRoute::CinemaVideoSubtitles
                    | MotionRoute::CinemaApproveQuote
                    | MotionRoute::CinemaTaste
                    | MotionRoute::AbortTask(_)
                    | MotionRoute::SceneRegen { .. }
                    | MotionRoute::SceneEdit { .. }
                    | MotionRoute::SceneRevert { .. }
                    | MotionRoute::SubtitleStyle { .. }
            )
        )
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

pub fn valid_motion_job_id(id: &str) -> bool {
    if let Some(digest) = id.strip_prefix(INITIAL_TASK_PREFIX) {
        return digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte));
    }
    valid_id(id)
}

fn valid_scene_segment(sid: &str) -> bool {
    !sid.is_empty()
        && sid != "."
        && sid != ".."
        && !sid.contains('/')
        && !sid.contains('\\')
        && !sid.contains('\0')
}

// Lexical classification only; the media owner resolves and opens the file.
fn names_owned_motion_artifact(path: &str, file: &str) -> bool {
    let path = Path::new(path);
    path.file_name().is_some_and(|name| name == file)
        && path
            .parent()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
            .is_some_and(|id| id.starts_with(INITIAL_TASK_PREFIX) && valid_motion_job_id(id))
}

enum WorkdirCheck {
    NotFound,
    Owned(PathBuf),
}

fn motion_tenant_matches(
    routes: &NativeRoutes,
    task: &str,
    tenant: &str,
    manifest: &Value,
) -> bool {
    if task.starts_with(FILM_TASK_PREFIX) {
        return if manifest.get("film_publication_version").is_some()
            || manifest.get("tenant_id").is_some()
        {
            !tenant.is_empty()
                && manifest["tenant_id"].as_str() == Some(tenant)
                && manifest["task_id"] == task
                && manifest["film_publication_version"] == 1
        } else {
            // Pre-tenant film receipts retain the existing owner-only compatibility path.
            true
        };
    }
    if !task.starts_with(INITIAL_TASK_PREFIX) {
        return true;
    }
    let recorded = manifest["tenant_id"].as_u64().filter(|id| *id > 0);
    recorded.is_some()
        && routes
            .motion_subtitle_tasks
            .as_ref()
            .and_then(|runtime| runtime.initial_tenant(tenant))
            == recorded
}

fn owned_motion_job(
    routes: &NativeRoutes,
    task_id: &str,
    owner_id: i64,
    tenant: &str,
) -> Option<(PathBuf, Value)> {
    if !valid_motion_job_id(task_id) {
        return None;
    }
    let workdir = routes
        .data_dir()
        .join("motion_video")
        .join("jobs")
        .join(task_id);
    if !std::fs::symlink_metadata(&workdir).is_ok_and(|metadata| metadata.is_dir()) {
        return None;
    }
    let manifest_path = workdir.join("job.json");
    let Ok(text) = read_regular_nofollow_to_string_bounded(&manifest_path, MAX_FRAME_BODY_BYTES)
    else {
        return None;
    };
    let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else {
        return None;
    };
    let manifest_uid = match manifest.get("user_id") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    let manifest = Value::Object(manifest);
    if manifest_uid != owner_id || !motion_tenant_matches(routes, task_id, tenant, &manifest) {
        return None;
    }
    Some((workdir, manifest))
}

fn resolve_finished_workdir(
    routes: &NativeRoutes,
    task_id: &str,
    owner_id: i64,
    tenant: &str,
) -> WorkdirCheck {
    let Some((workdir, manifest)) = owned_motion_job(routes, task_id, owner_id, tenant) else {
        return WorkdirCheck::NotFound;
    };
    if (task_id.starts_with(INITIAL_TASK_PREFIX) || manifest["film_publication_version"] == 1)
        && !matches!(manifest["state"].as_str(), Some("done" | "degraded"))
    {
        return WorkdirCheck::NotFound;
    }
    WorkdirCheck::Owned(workdir)
}

enum RevisionParentCheck {
    NotFound,
    NotDone,
    ReadyFallthrough,
}

fn check_disk_revision_parent(
    routes: &NativeRoutes,
    task_id: &str,
    owner_id: i64,
    tenant: &str,
) -> RevisionParentCheck {
    let Some((_, manifest)) = owned_motion_job(routes, task_id, owner_id, tenant) else {
        return RevisionParentCheck::NotFound;
    };
    let state = manifest.get("state").and_then(Value::as_str).unwrap_or("");
    if state != "done" && state != "degraded" {
        return RevisionParentCheck::NotDone;
    }
    RevisionParentCheck::ReadyFallthrough
}

fn value_as_py_str(val: Option<&Value>) -> String {
    match val {
        None | Some(Value::Null) => String::new(),
        Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => String::new(),
        Some(Value::Number(n)) => {
            if n.as_i64() == Some(0) || n.as_f64() == Some(0.0) {
                String::new()
            } else {
                n.to_string()
            }
        }
        Some(other) => other.to_string(),
    }
}

fn find_on_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Locate the same configured media tools used by the motion status route.
pub fn motion_codec_paths(data_dir: &Path) -> (Option<PathBuf>, Option<PathBuf>) {
    let configured = |env: &str, bin: &str| {
        std::env::var_os(env)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .filter(|path| path.is_file())
            .or_else(|| find_on_path(bin))
    };
    let ffmpeg = configured("TOFU_FFMPEG", "ffmpeg");
    let ffprobe = configured("TOFU_FFPROBE", "ffprobe").or_else(|| {
        let path = data_dir.join("motion_video").join("bin").join("ffprobe");
        path.is_file().then_some(path)
    });
    (ffmpeg, ffprobe)
}

pub fn motion_renderer_path(data_dir: &Path) -> Option<PathBuf> {
    std::env::var_os("TOFU_HYPERFRAMES_BIN")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file())
        .or_else(|| {
            let managed = data_dir.join("motion_video/node/node_modules/.bin/hyperframes");
            managed.is_file().then_some(managed)
        })
        .or_else(|| find_on_path("hyperframes"))
}

fn find_playwright_chromium(project_root: &Path) -> String {
    if let Ok(explicit) = std::env::var("HYPERFRAMES_BROWSER_PATH") {
        let t = explicit.trim();
        if !t.is_empty() && Path::new(t).is_file() {
            return t.to_owned();
        }
    }
    tofu_browser::pdf_print::managed_chromium(project_root)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn probe_motion_env(data_dir: &Path, project_root: &Path) -> Value {
    let mut issues: Vec<String> = Vec::new();
    let node_path = find_on_path("node");
    let mut node_major: u32 = 0;
    if let Some(ref np) = node_path {
        let mut cmd = std::process::Command::new(np);
        cmd.arg("--version");
        if let Some(out) = crate::routes::update::run_command_bounded(
            &mut cmd,
            std::time::Duration::from_secs(crate::routes::update::VERSION_READ_TIMEOUT_SECS),
            "routes::motion::node_version",
        )
        .filter(|out| out.status.success())
        {
            if let Ok(s) = std::str::from_utf8(&out.stdout) {
                let ver = s.trim().trim_start_matches('v');
                if let Some(first) = ver.split('.').next() {
                    node_major = first.parse::<u32>().unwrap_or(0);
                }
            }
        }
    }
    let node_ver = if node_major > 0 {
        format!("v{node_major}")
    } else {
        String::new()
    };
    if node_path.is_none() {
        issues.push("node not found on PATH (Node.js >= 22 required)".to_owned());
    } else if node_major < 22 {
        issues.push(format!(
            "node too old (need >= 22, found major {node_major})"
        ));
    }

    let hf = motion_renderer_path(data_dir)
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    if hf.is_empty() {
        issues.push(
            "hyperframes CLI not found (call motion_video_env_check with install=true, or set TOFU_HYPERFRAMES_BIN)"
                .to_owned(),
        );
    }

    let (ffmpeg, ffprobe) = motion_codec_paths(data_dir);
    if ffmpeg.is_none() {
        issues
            .push("ffmpeg not found (set TOFU_FFMPEG or install the motion toolchain)".to_owned());
    }

    let chrome = find_playwright_chromium(project_root);
    if chrome.is_empty() {
        issues.push(
            "no Chrome/Chromium found (set HYPERFRAMES_BROWSER_PATH, or install Playwright chromium)"
                .to_owned(),
        );
    }

    json!({
        "ok": issues.is_empty(),
        "node": node_ver,
        "hyperframes": hf,
        "ffmpeg": ffmpeg.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
        "ffprobe": ffprobe.map(|path| path.to_string_lossy().into_owned()).unwrap_or_default(),
        "chrome": chrome,
        "issues": issues,
    })
}

fn json_int_loose(val: Option<&Value>, default: i64) -> Result<i64, ()> {
    match val {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(if *b { 1 } else { default }),
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                Ok(if i == 0 { default } else { i })
            } else if let Some(f) = n.as_f64() {
                let i = f as i64;
                Ok(if i == 0 { default } else { i })
            } else {
                Err(())
            }
        }
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                Ok(default)
            } else {
                t.parse::<i64>()
                    .map(|i| if i == 0 { default } else { i })
                    .map_err(|_| ())
            }
        }
        _ => Err(()),
    }
}

#[inline(never)]
pub(crate) fn handle<'a>(
    routes: &'a NativeRoutes,
    method: &'a Method,
    path: &'a str,
    query: Option<&'a str>,
    headers: &'a HeaderMap,
    body: &'a [u8],
    principal: Option<&'a AuthContext>,
    request_id: &'a str,
) -> crate::routes::DispatchFuture<'a> {
    Box::pin(handle_inner(
        routes, method, path, query, headers, body, principal, request_id,
    ))
}

async fn handle_inner(
    routes: &NativeRoutes,
    method: &Method,
    path: &str,
    query: Option<&str>,
    headers: &HeaderMap,
    body: &[u8],
    principal: Option<&AuthContext>,
    request_id: &str,
) -> Option<Response<BoxBody>> {
    let route = match_route(path)?;
    match route {
        MotionRoute::Status
        | MotionRoute::ShotRecipes
        | MotionRoute::AudioContract
        | MotionRoute::CinemaFile
        | MotionRoute::CinemaWorkspace
        | MotionRoute::CinemaSlidesManifest
        | MotionRoute::CinemaSlidesPageHtml
        | MotionRoute::PollTask(_)
        | MotionRoute::VideoFile { .. }
        | MotionRoute::Scenes { .. }
        | MotionRoute::SceneFile { .. } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
        }
        MotionRoute::CinemaVideoSubtitles => {
            if !matches!(method, &Method::GET | &Method::HEAD | &Method::POST) {
                return None;
            }
        }
        MotionRoute::StartVideo
        | MotionRoute::CinemaSlidesPatch
        | MotionRoute::CinemaSlidesToVideo
        | MotionRoute::CinemaApproveQuote
        | MotionRoute::CinemaTaste
        | MotionRoute::AbortTask(_)
        | MotionRoute::SceneRegen { .. }
        | MotionRoute::SceneEdit { .. }
        | MotionRoute::SceneRevert { .. }
        | MotionRoute::SubtitleStyle { .. } => {
            if *method != Method::POST {
                return None;
            }
        }
    }
    let Some(owner_id) = require_owner_id(principal) else {
        return Some(v4_unauthorized(method, path, request_id));
    };

    let supplied_tenant = tenant_id_str(principal);
    let motion_tenant = if supplied_tenant.is_empty() {
        routes
            .motion_subtitle_tasks
            .as_ref()
            .and_then(|runtime| runtime.initial_tenant(""))
            .map(|tenant| tenant.to_string())
            .unwrap_or_default()
    } else {
        supplied_tenant
    };
    let motion_tenant = motion_tenant.as_str();
    let scene_revision = |parent: String, scene, operation| async move {
        match check_disk_revision_parent(routes, &parent, owner_id, motion_tenant) {
            RevisionParentCheck::NotFound => {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            RevisionParentCheck::NotDone => {
                return Some(v4_bad_request(
                    method,
                    "job must be done before revising a scene",
                    path,
                    request_id,
                ));
            }
            RevisionParentCheck::ReadyFallthrough => {}
        }
        let fallback_model = if matches!(operation, SceneOperation::Rewrite(_)) {
            super::server_config::default_conversation_model(routes)
        } else {
            String::new()
        };
        let request = StartSceneRevision {
            owner: owner_id,
            tenant: motion_tenant.to_owned(),
            parent,
            scene,
            operation,
            fallback_model,
            request_id: request_id.to_owned(),
        };
        subtitle_task::start_scene(routes, method, path, request).await
    };

    if let Some(response) = subtitle_task::control(
        routes,
        method,
        path,
        query,
        motion_tenant,
        owner_id,
        request_id,
    ) {
        return Some(response);
    }
    if let Some(response) = finished_poll::dispatch(
        routes,
        owner_id,
        motion_tenant,
        method,
        path,
        query,
        request_id,
    ) {
        return Some(response);
    }

    match route {
        MotionRoute::Status => {
            let data_dir = routes.data_dir();
            let project_root = routes.project_root();
            let mut env = crate::spawn_blocking(move || probe_motion_env(&data_dir, &project_root))
                .await
                .unwrap_or_else(|_| json!({ "ok": false, "issues": [] }));
            // Check owner TTS availability via model_routing.get (fast-path: 0 offerings -> false).
            let mut mr_payload = Map::new();
            mr_payload.insert("owner_user_id".to_owned(), Value::from(owner_id));
            mr_payload.insert(
                "tenant_id".to_owned(),
                Value::String(motion_tenant.to_owned()),
            );
            let tts_avail = match routes.query("model_routing.get", mr_payload).await {
                Ok(Value::Null) => Some(false),
                Ok(Value::Object(obj)) => {
                    let offerings = obj
                        .get("document")
                        .and_then(Value::as_object)
                        .and_then(|d| d.get("offerings"))
                        .and_then(Value::as_array);
                    let any_tts = offerings.is_some_and(|arr| {
                        arr.iter().any(|o| {
                            o.as_object().is_some_and(|m| {
                                m.get("enabled").and_then(Value::as_bool).unwrap_or(true)
                                    && m.get("capabilities").and_then(Value::as_array).is_some_and(
                                        |caps| {
                                            caps.iter().any(|c| {
                                                matches!(
                                                    c.as_str(),
                                                    Some("tts" | "audio_speech" | "speech")
                                                )
                                            })
                                        },
                                    )
                            })
                        })
                    });
                    Some(any_tts)
                }
                _ => Some(false),
            };
            if let Some(obj) = env.as_object_mut() {
                obj.insert(
                    "tts_available".to_owned(),
                    Value::Bool(tts_avail.unwrap_or(false)),
                );
            }
            Some(v4_conditional_read_response(
                method, headers, &env, request_id,
            ))
        }
        MotionRoute::StartVideo => {
            let parsed =
                match parse_json_body(body, headers, false, false, Some(&START_MOTION_FIELDS)) {
                    Ok(m) => m,
                    Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
                };
            let srt_text = value_as_py_str(parsed.get("srt")).trim().to_owned();
            let srt_path_in = value_as_py_str(parsed.get("srt_path")).trim().to_owned();
            let scenes_path = value_as_py_str(parsed.get("scenes_path")).trim().to_owned();
            let topic = value_as_py_str(parsed.get("topic")).trim().to_owned();
            if srt_text.is_empty()
                && srt_path_in.is_empty()
                && scenes_path.is_empty()
                && topic.is_empty()
            {
                return Some(v4_bad_request(
                    method,
                    "srt, srt_path, scenes_path or topic is required",
                    path,
                    request_id,
                ));
            }
            if topic.chars().count() > 500 {
                return Some(v4_bad_request(
                    method,
                    "topic too long (500 chars max)",
                    path,
                    request_id,
                ));
            }
            if srt_text.len() > 2 * 1024 * 1024 {
                return Some(v4_bad_request(
                    method,
                    "srt too large (2 MB max)",
                    path,
                    request_id,
                ));
            }
            let lang_raw = value_as_py_str(parsed.get("lang"));
            let lang = if lang_raw.trim().is_empty() {
                "zh"
            } else {
                lang_raw.trim()
            };
            if !matches!(lang, "zh" | "en") {
                return Some(v4_bad_request(
                    method,
                    "lang must be zh|en",
                    path,
                    request_id,
                ));
            }
            let creative_raw = value_as_py_str(parsed.get("creative_mode"))
                .trim()
                .to_ascii_lowercase();
            if !creative_raw.is_empty() && !matches!(creative_raw.as_str(), "director" | "standard")
            {
                return Some(v4_bad_request(
                    method,
                    "creative_mode must be director|standard",
                    path,
                    request_id,
                ));
            }
            if json_int_loose(parsed.get("max_scenes"), 8).is_err() {
                return Some(v4_bad_request(
                    method,
                    "max_scenes must be an int",
                    path,
                    request_id,
                ));
            }
            let model = value_as_py_str(parsed.get("model")).trim().to_owned();
            if model.chars().count() > 200 {
                return Some(v4_bad_request(
                    method,
                    "model too long (200 chars max)",
                    path,
                    request_id,
                ));
            }
            let audio_plan = parsed.get("audio_plan");
            let audio_plan_path = value_as_py_str(parsed.get("audio_plan_path"))
                .trim()
                .to_owned();
            let audio_base_dir = value_as_py_str(parsed.get("audio_base_dir"))
                .trim()
                .to_owned();
            if let Some(ap) = audio_plan {
                if !ap.is_null() && !ap.is_object() {
                    return Some(v4_bad_request(
                        method,
                        "audio_plan must be an object",
                        path,
                        request_id,
                    ));
                }
            }
            let has_ap = audio_plan
                .and_then(Value::as_object)
                .is_some_and(|m| !m.is_empty());
            if has_ap && !audio_plan_path.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "provide audio_plan or audio_plan_path, not both",
                    path,
                    request_id,
                ));
            }
            if let Some(ap) = audio_plan.filter(|v| v.is_object()) {
                if let Ok(s) = serde_json::to_string(ap) {
                    if s.len() > 256 * 1024 {
                        return Some(v4_bad_request(
                            method,
                            "audio_plan too large (256 KB max)",
                            path,
                            request_id,
                        ));
                    }
                }
            }
            let font_dir = value_as_py_str(parsed.get("burn_in_fontsdir"));
            let initial_source = if routes.motion_subtitle_tasks.is_some()
                && topic.is_empty()
                && audio_plan_path.is_empty()
                && audio_base_dir.is_empty()
                && !has_ap
                && model.is_empty()
                && font_dir.trim().is_empty()
                && parsed.get("narration") == Some(&Value::Bool(false))
                && parsed
                    .get("scene_author")
                    .is_none_or(|value| value.is_null() || *value == false)
                && parsed
                    .get("burn_in")
                    .is_none_or(|value| value.is_null() || value.is_boolean())
                && creative_raw != "director"
            {
                match (
                    srt_text.is_empty(),
                    srt_path_in.is_empty(),
                    scenes_path.is_empty(),
                ) {
                    (false, true, true) if parsed.get("srt").is_some_and(Value::is_string) => {
                        Some(InitialMotionSource::InlineSrt(srt_text))
                    }
                    (true, false, true)
                        if names_owned_motion_artifact(&srt_path_in, "final.srt") =>
                    {
                        Some(InitialMotionSource::OwnedSubtitles(PathBuf::from(
                            &srt_path_in,
                        )))
                    }
                    (true, true, false)
                        if names_owned_motion_artifact(&scenes_path, "scenes.json") =>
                    {
                        Some(InitialMotionSource::OwnedStoryboard(PathBuf::from(
                            &scenes_path,
                        )))
                    }
                    _ => None,
                }
            } else {
                None
            };
            // The generic owner's administrative file options require scope
            // before any request-supplied path can be inspected.
            if initial_source.is_none()
                && (!srt_path_in.is_empty()
                    || !scenes_path.is_empty()
                    || !audio_plan_path.is_empty()
                    || !audio_base_dir.is_empty()
                    || !font_dir.trim().is_empty()
                    || has_ap)
                && !principal.is_some_and(|principal| principal.has_scope("admin"))
            {
                return Some(crate::routes::v4_forbidden(
                    method, "admin", path, request_id,
                ));
            }
            if !audio_plan_path.is_empty() {
                let p = Path::new(&audio_plan_path);
                if !p.is_file() {
                    return Some(v4_bad_request(
                        method,
                        "audio_plan_path is not a file",
                        path,
                        request_id,
                    ));
                }
                if std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > 256 * 1024 {
                    return Some(v4_bad_request(
                        method,
                        "audio_plan_path exceeds 256 KB",
                        path,
                        request_id,
                    ));
                }
            }
            if !audio_base_dir.is_empty() && !Path::new(&audio_base_dir).is_dir() {
                return Some(v4_bad_request(
                    method,
                    "audio_base_dir is not a directory",
                    path,
                    request_id,
                ));
            }
            let aspect_raw = value_as_py_str(parsed.get("aspect"));
            let aspect = if aspect_raw.trim().is_empty() {
                "1080x1440"
            } else {
                aspect_raw.trim()
            };
            if !matches!(
                aspect,
                "1080x1440" | "1080x1920" | "1920x1080" | "1080x1080"
            ) {
                return Some(v4_bad_request(
                    method,
                    &format!(
                        "unknown aspect '{aspect}' (one of ['1080x1080', '1080x1440', '1080x1920', '1920x1080'])"
                    ),
                    path,
                    request_id,
                ));
            }
            let quality_raw = value_as_py_str(parsed.get("quality"));
            let quality = if quality_raw.trim().is_empty() {
                "standard"
            } else {
                quality_raw.trim()
            };
            if !matches!(quality, "draft" | "standard" | "high") {
                return Some(v4_bad_request(
                    method,
                    "quality must be draft|standard|high",
                    path,
                    request_id,
                ));
            }
            let align_raw = value_as_py_str(parsed.get("alignment"));
            let alignment = if align_raw.trim().is_empty() {
                "loose"
            } else {
                align_raw.trim()
            };
            if !matches!(alignment, "loose" | "strict") {
                return Some(v4_bad_request(
                    method,
                    "alignment must be loose|strict",
                    path,
                    request_id,
                ));
            }
            if let Some(sp) = parsed.get("speed").filter(|v| !v.is_null()) {
                let valid = match sp {
                    Value::Number(_) | Value::Bool(_) => true,
                    Value::String(s) => s.trim().parse::<f64>().is_ok(),
                    _ => false,
                };
                if !valid {
                    return Some(v4_bad_request(
                        method,
                        "speed must be a number",
                        path,
                        request_id,
                    ));
                }
            }
            if json_int_loose(parsed.get("parallel"), 2).is_err() {
                return Some(v4_bad_request(
                    method,
                    "parallel must be an int",
                    path,
                    request_id,
                ));
            }
            if initial_source.is_none()
                && !scenes_path.is_empty()
                && !Path::new(&scenes_path).is_file()
            {
                return Some(v4_bad_request(
                    method,
                    "scenes_path is not a file",
                    path,
                    request_id,
                ));
            }
            if parsed.contains_key("author_rounds") {
                return Some(v4_bad_request(
                    method,
                    "author_rounds has been removed; scene tools run until the model naturally completes",
                    path,
                    request_id,
                ));
            }
            if json_int_loose(parsed.get("author_token_budget"), 0).is_err() {
                return Some(v4_bad_request(
                    method,
                    "author_token_budget must be an int",
                    path,
                    request_id,
                ));
            }
            if let Some(source) = initial_source {
                let (width, height) = match aspect {
                    "1080x1920" => (1080, 1920),
                    "1920x1080" => (1920, 1080),
                    "1080x1080" => (1080, 1080),
                    _ => (1080, 1440),
                };
                return subtitle_task::start_initial(
                    routes,
                    method,
                    path,
                    StartInitialVideo {
                        owner: owner_id,
                        tenant: motion_tenant.to_owned(),
                        source,
                        width,
                        height,
                        quality: quality.to_owned(),
                        burn_in: parsed
                            .get("burn_in")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                        request_id: request_id.to_owned(),
                    },
                )
                .await;
            }
            subtitle_task::start_film(
                routes,
                method,
                path,
                StartMotionFilm {
                    owner: owner_id,
                    tenant: motion_tenant.to_owned(),
                    payload: parsed,
                    fallback_model: super::server_config::default_conversation_model(routes),
                    request_id: request_id.to_owned(),
                },
            )
            .await
        }
        MotionRoute::ShotRecipes => Some(v4_conditional_read_response(
            method,
            headers,
            shot_recipes_value(),
            request_id,
        )),
        MotionRoute::AudioContract => Some(v4_conditional_read_response(
            method,
            headers,
            audio_contract_value(),
            request_id,
        )),
        MotionRoute::CinemaFile => Some(
            cinema_api::handle_file(routes, owner_id, method, path, query, headers, request_id)
                .await,
        ),
        MotionRoute::CinemaWorkspace => Some(
            cinema_api::handle_workspace(
                routes, owner_id, method, path, query, headers, request_id,
            )
            .await,
        ),
        MotionRoute::CinemaSlidesManifest => Some(
            cinema_api::handle_slides_manifest(
                routes, owner_id, method, path, query, headers, request_id,
            )
            .await,
        ),
        MotionRoute::CinemaSlidesPageHtml => Some(
            cinema_api::handle_slides_page_html(routes, owner_id, method, path, query, request_id)
                .await,
        ),
        MotionRoute::CinemaSlidesPatch => Some(
            cinema_api::handle_slides_patch(
                routes, owner_id, method, path, headers, body, request_id,
            )
            .await,
        ),
        MotionRoute::CinemaSlidesToVideo => Some(
            cinema_api::handle_slides_to_video(
                routes, owner_id, method, path, headers, body, request_id,
            )
            .await,
        ),
        MotionRoute::CinemaVideoSubtitles => {
            if *method == Method::POST {
                Some(
                    cinema_api::handle_video_subtitles_post(
                        routes, owner_id, method, path, headers, body, request_id,
                    )
                    .await,
                )
            } else {
                Some(
                    cinema_api::handle_video_subtitles_get(
                        routes, owner_id, method, path, query, headers, request_id,
                    )
                    .await,
                )
            }
        }
        MotionRoute::CinemaApproveQuote => Some(
            cinema_api::handle_approve_quote(
                routes, owner_id, method, path, headers, body, request_id,
            )
            .await,
        ),
        MotionRoute::CinemaTaste => Some(
            cinema_api::handle_taste(routes, owner_id, method, path, headers, body, request_id)
                .await,
        ),
        MotionRoute::PollTask(task_id) => {
            let Some((_, job)) = owned_motion_job(routes, &task_id, owner_id, motion_tenant) else {
                return Some(v4_not_found(method, "not_found", path, request_id));
            };
            Some(v4_json_response(
                method,
                StatusCode::OK,
                &json!({"taskId": task_id, "job": job}),
                request_id,
            ))
        }
        MotionRoute::AbortTask(task_id) => {
            if owned_motion_job(routes, &task_id, owner_id, motion_tenant).is_none() {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            Some(v4_problem_with_code(
                method,
                StatusCode::CONFLICT,
                "motion_runtime_unavailable",
                "Aborting a motion job needs the native motion runtime",
                path,
                request_id,
            ))
        }
        MotionRoute::VideoFile { task_id } => {
            let part = query_param(query, "part")
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "mp4".to_owned());
            let (filename, mime) = match part.as_str() {
                "mp4" => ("final.mp4", "video/mp4"),
                "srt" => ("final.srt", "application/x-subrip"),
                "audio-plan" => ("audio_plan.json", "application/json"),
                "audio-attribution" => ("audio_attribution.txt", "text/plain"),
                "media-attribution" => ("media_attribution.txt", "text/plain"),
                _ => return Some(v4_not_found(method, "not_found", path, request_id)),
            };
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id, motion_tenant)
            {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Owned(dir) => dir,
            };
            let file = workdir.join(filename);
            if !file.is_file() {
                return Some(v4_not_found(method, "file_not_ready", path, request_id));
            }
            Some(
                serve_conditional_file(
                    method,
                    headers,
                    &file,
                    mime,
                    "private, no-cache",
                    &[],
                    "file_not_ready",
                    path,
                    request_id,
                )
                .await,
            )
        }
        MotionRoute::Scenes { task_id } => {
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id, motion_tenant)
            {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Owned(dir) => dir,
            };
            let scene_read_path = workdir.join("scenes.json");
            let text = match crate::spawn_blocking(move || {
                read_regular_nofollow_to_string_bounded(&scene_read_path, MAX_FRAME_BODY_BYTES)
            })
            .await
            {
                Ok(Ok(text)) => text,
                _ => {
                    return Some(v4_not_found(method, "scenes_not_ready", path, request_id));
                }
            };
            let Ok(Value::Array(scenes)) = serde_json::from_str::<Value>(&text) else {
                return Some(v4_not_found(method, "scenes_not_ready", path, request_id));
            };
            let mut out = Vec::with_capacity(scenes.len());
            for sc in scenes {
                let Some(obj) = sc.as_object() else {
                    continue;
                };
                let sid = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let sid_valid = valid_scene_segment(sid);
                let scene_dir = workdir.join("scenes").join(sid);
                let is_regular = |path: PathBuf| {
                    sid_valid
                        && std::fs::symlink_metadata(path)
                            .is_ok_and(|metadata| metadata.file_type().is_file())
                };
                let has_composition = is_regular(scene_dir.join("index.html"));
                let has_video = is_regular(scene_dir.join(format!("{sid}.mp4")));
                let has_narration = is_regular(workdir.join("audio").join(format!("{sid}.wav")));
                out.push(json!({
                    "scene_id": obj.get("id").cloned().unwrap_or(Value::Null),
                    "start": obj.get("start").cloned().unwrap_or(Value::Null),
                    "end": obj.get("end").cloned().unwrap_or(Value::Null),
                    "text": obj.get("text").cloned().unwrap_or(Value::Null),
                    "on_screen": obj.get("on_screen").cloned().unwrap_or(Value::Null),
                    "timeline_start_s": obj.get("timeline_start_s").cloned().unwrap_or(Value::Null),
                    "timeline_end_s": obj.get("timeline_end_s").cloned().unwrap_or(Value::Null),
                    "shot_recipe": obj.get("shot_recipe").and_then(Value::as_str).unwrap_or(""),
                    "motion_family": obj.get("motion_family").and_then(Value::as_str).unwrap_or(""),
                    "shot_energy": obj.get("shot_energy").cloned().unwrap_or(Value::Null),
                    "qa_progresses": obj.get("qa_progresses").and_then(Value::as_array).cloned().unwrap_or_default(),
                    "plan_findings": obj.get("plan_findings").and_then(Value::as_array).cloned().unwrap_or_default(),
                    "timeline_contract_version": obj.get("timeline_contract_version").and_then(Value::as_str).unwrap_or(""),
                    "content_duration_s": obj.get("content_duration_s").cloned().unwrap_or(Value::Null),
                    "render_duration_s": obj.get("render_duration_s").cloned().unwrap_or(Value::Null),
                    "transition_in": obj.get("transition_in").and_then(Value::as_str).unwrap_or(""),
                    "transition_in_duration_s": obj.get("transition_in_duration_s").cloned().unwrap_or(Value::Null),
                    "outgoing_handle_s": obj.get("outgoing_handle_s").cloned().unwrap_or(Value::Null),
                    "has_composition": has_composition,
                    "has_video": has_video,
                    "has_narration": has_narration,
                }));
            }
            Some(v4_conditional_read_response(
                method,
                headers,
                &json!({
                    "task_id": task_id,
                    "status": "done",
                    "scenes": out,
                }),
                request_id,
            ))
        }
        MotionRoute::SceneFile { task_id, scene_id } => {
            if !valid_id(&scene_id) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id, motion_tenant)
            {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Owned(dir) => dir,
            };
            let file = workdir
                .join("scenes")
                .join(&scene_id)
                .join(format!("{scene_id}.mp4"));
            if !file.is_file() {
                return Some(v4_not_found(method, "file_not_ready", path, request_id));
            }
            Some(
                serve_conditional_file(
                    method,
                    headers,
                    &file,
                    "video/mp4",
                    "private, no-cache",
                    &[],
                    "file_not_ready",
                    path,
                    request_id,
                )
                .await,
            )
        }
        MotionRoute::SceneRegen { task_id, scene_id } => {
            if !valid_id(&scene_id) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            scene_revision(task_id, scene_id, SceneOperation::Regenerate).await
        }
        MotionRoute::SceneEdit { task_id, scene_id } => {
            if !valid_id(&scene_id) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let parsed = match parse_json_body(
                body,
                headers,
                false,
                false,
                Some(&["instruction", "op", "style", "asset_kind", "target"]),
            ) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let instruction = value_as_py_str(parsed.get("instruction")).trim().to_owned();
            if instruction.is_empty() {
                return Some(v4_bad_request(
                    method,
                    "instruction is required",
                    path,
                    request_id,
                ));
            }
            if instruction.chars().count() > 2000 {
                return Some(v4_bad_request(
                    method,
                    "instruction exceeds 2000 chars",
                    path,
                    request_id,
                ));
            }
            let op_raw = value_as_py_str(parsed.get("op")).trim().to_owned();
            let op = if op_raw.is_empty() {
                "rewrite"
            } else {
                op_raw.as_str()
            };
            if !matches!(op, "rewrite" | "set_narration" | "swap_asset") {
                return Some(v4_bad_request(
                    method,
                    "op must be 'rewrite', 'set_narration' or 'swap_asset'",
                    path,
                    request_id,
                ));
            }
            if op == "rewrite" {
                return scene_revision(task_id, scene_id, SceneOperation::Rewrite(instruction))
                    .await;
            }
            if op == "set_narration" {
                return scene_revision(
                    task_id,
                    scene_id,
                    SceneOperation::SetNarration(instruction),
                )
                .await;
            }
            let kind = parsed
                .get("asset_kind")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
                .unwrap_or("stock")
                .to_ascii_lowercase();
            let target = parsed
                .get("target")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|target| !target.is_empty())
                .map(str::to_owned);
            if !matches!(kind.as_str(), "stock" | "generate" | "t2v")
                || instruction.chars().count() > 400
            {
                return Some(v4_bad_request(method, "asset_kind must be stock, generate or t2v, with a query of at most 400 characters", path, request_id));
            }
            scene_revision(
                task_id,
                scene_id,
                SceneOperation::SwapAsset {
                    query: instruction,
                    kind,
                    target,
                },
            )
            .await
        }
        MotionRoute::SceneRevert { task_id, scene_id } => {
            if !valid_id(&scene_id) {
                return Some(v4_not_found(method, "not_found", path, request_id));
            }
            let parsed = match parse_json_body(body, headers, false, false, Some(&["version"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let version: i64 = match parsed.get("version") {
                Some(Value::Number(n)) => n
                    .as_i64()
                    .or_else(|| n.as_f64().map(|f| f as i64))
                    .unwrap_or(0),
                Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
                Some(Value::Bool(true)) => 1,
                _ => 0,
            };
            if version < 1 {
                return Some(v4_bad_request(
                    method,
                    "version (1-based snapshot number) is required",
                    path,
                    request_id,
                ));
            }
            scene_revision(task_id, scene_id, SceneOperation::Restore(version as u64)).await
        }
        MotionRoute::SubtitleStyle { task_id } => {
            let parsed = match parse_json_body(body, headers, false, false, Some(&["style"])) {
                Ok(m) => m,
                Err(msg) => return Some(v4_bad_request(method, &msg, path, request_id)),
            };
            let Some(style) = parsed
                .get("style")
                .and_then(Value::as_object)
                .filter(|m| !m.is_empty())
            else {
                return Some(v4_bad_request(
                    method,
                    "style must be a non-empty object (font_scale/font_px/margin_v/outline/font_name)",
                    path,
                    request_id,
                ));
            };
            let mut unknown: Vec<&str> = style
                .keys()
                .map(String::as_str)
                .filter(|k| !SUBTITLE_STYLE_KEYS.contains(k))
                .collect();
            if !unknown.is_empty() {
                unknown.sort_unstable();
                let unk_fmt = unknown
                    .iter()
                    .map(|k| format!("'{k}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                return Some(v4_bad_request(
                    method,
                    &format!(
                        "unknown subtitle style keys [{unk_fmt}]; allowed: ['font_name', 'font_px', 'font_scale', 'margin_v', 'outline']"
                    ),
                    path,
                    request_id,
                ));
            }
            let Some(runtime) = routes.motion_subtitle_tasks.clone() else {
                return match check_disk_revision_parent(routes, &task_id, owner_id, motion_tenant) {
                    RevisionParentCheck::NotFound => {
                        Some(v4_not_found(method, "not_found", path, request_id))
                    }
                    RevisionParentCheck::NotDone => Some(v4_bad_request(
                        method,
                        "job must be done before revising a scene",
                        path,
                        request_id,
                    )),
                    RevisionParentCheck::ReadyFallthrough => Some(v4_problem_with_code(
                        method,
                        StatusCode::CONFLICT,
                        "motion_runtime_unavailable",
                        "Subtitle styling needs the native motion runtime",
                        path,
                        request_id,
                    )),
                };
            };
            let tenant = motion_tenant.to_owned();
            let style = Value::Object(style.clone());
            let origin_request = request_id.to_owned();
            let answer = crate::spawn_blocking(move || {
                runtime.start(owner_id, &tenant, &task_id, &style, &origin_request)
            })
            .await
            .unwrap_or_else(|_| {
                Err(crate::routes::execution::TaskExecutionFailure::new(
                    http::StatusCode::SERVICE_UNAVAILABLE,
                    "motion_worker_unavailable",
                    "Motion worker unavailable",
                    "The subtitle worker could not be started.",
                ))
            });
            Some(subtitle_task::respond(method, path, request_id, answer))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::routes::{ApiStoragePort, RouteStorageError};
    use http_body_util::BodyExt;
    use std::sync::Arc;

    struct NullStore;

    impl ApiStoragePort for NullStore {
        fn query(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }

        fn command(
            &self,
            _operation: &str,
            _payload: &Map<String, Value>,
            _command_id: Option<&str>,
        ) -> Result<Value, RouteStorageError> {
            Ok(Value::Null)
        }
    }

    async fn read_scenes_response(resp: Option<Response<BoxBody>>) -> (StatusCode, Value) {
        let resp = resp.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    #[tokio::test]
    async fn motion_rejects_symlinked_job_scenes_manifests_and_traversal_sid() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let job_dir = data.join("motion_video").join("jobs").join("task1");
        std::fs::create_dir_all(&job_dir).unwrap();
        let real_job = tmp.path().join("real-job.json");
        std::fs::write(&real_job, r#"{"user_id":1,"state":"done"}"#).unwrap();
        let job_link = job_dir.join("job.json");
        std::os::unix::fs::symlink(&real_job, &job_link).unwrap();
        let routes = NativeRoutes::with_store(Arc::new(NullStore)).with_data_dir(data.clone());
        assert!(owned_motion_job(&routes, "task1", 1, "").is_none());
        std::fs::remove_file(&job_link).unwrap();
        std::fs::write(&job_link, r#"{"user_id":1,"state":"done"}"#).unwrap();

        let real_scenes = tmp.path().join("real-scenes.json");
        std::fs::write(&real_scenes, r#"[{"id":"scene-1"}]"#).unwrap();
        let scenes_link = job_dir.join("scenes.json");
        std::os::unix::fs::symlink(&real_scenes, &scenes_link).unwrap();
        let principal = crate::auth::local_admin_context();
        let headers = HeaderMap::new();
        let (status, _) = read_scenes_response(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/motion/videos/task1/scenes",
                None,
                &headers,
                b"",
                Some(&principal),
                "motion-scenes-link",
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        std::fs::remove_file(&scenes_link).unwrap();

        let outside_html = tmp.path().join("outside.html");
        std::fs::write(&outside_html, b"<html></html>").unwrap();
        let outside_mp4 = tmp.path().join("outside.mp4");
        std::fs::write(&outside_mp4, b"video").unwrap();
        let outside_wav = tmp.path().join("outside.wav");
        std::fs::write(&outside_wav, b"wav").unwrap();
        let scene_dir = job_dir.join("scenes").join("scene-1");
        std::fs::create_dir_all(&scene_dir).unwrap();
        std::os::unix::fs::symlink(&outside_html, scene_dir.join("index.html")).unwrap();
        std::os::unix::fs::symlink(&outside_mp4, scene_dir.join("scene-1.mp4")).unwrap();
        let audio_dir = job_dir.join("audio");
        std::fs::create_dir_all(&audio_dir).unwrap();
        std::os::unix::fs::symlink(&outside_wav, audio_dir.join("scene-1.wav")).unwrap();
        let escape_dir = job_dir.join("escape");
        std::fs::create_dir_all(&escape_dir).unwrap();
        std::fs::write(escape_dir.join("index.html"), b"escaped").unwrap();
        std::fs::write(
            job_dir.join("scenes.json"),
            serde_json::to_vec(&json!([
                {"id": "scene-1"},
                {"id": "../escape"},
                {"id": ".."},
                {"id": "a/b"},
                {"id": "a\\b"},
                {"id": ""}
            ]))
            .unwrap(),
        )
        .unwrap();

        let (status, body) = read_scenes_response(
            handle(
                &routes,
                &Method::GET,
                "/api/v4/motion/videos/task1/scenes",
                None,
                &headers,
                b"",
                Some(&principal),
                "motion-scenes",
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let scenes = body["data"]["scenes"].as_array().unwrap();
        let scene = scenes.iter().find(|s| s["scene_id"] == "scene-1").unwrap();
        assert_eq!(scene["has_composition"], false);
        assert_eq!(scene["has_video"], false);
        assert_eq!(scene["has_narration"], false);
        let escape = scenes
            .iter()
            .find(|s| s["scene_id"] == "../escape")
            .unwrap();
        assert_eq!(escape["has_composition"], false);
        for bad in ["..", "a/b", "a\\b", ""] {
            let entry = scenes.iter().find(|s| s["scene_id"] == bad).unwrap();
            assert_eq!(entry["has_composition"], false);
            assert_eq!(entry["has_video"], false);
            assert_eq!(entry["has_narration"], false);
        }
    }
}
