//! Native Rust handlers for motion-video static contracts and finished job delivery
//! (mirrors `routes/api_v1/motion.py`):
//! - `GET` / `HEAD` `/api/v4/motion/shot-recipes` (static catalog)
//! - `GET` / `HEAD` `/api/v4/motion/audio-contract` (static audio plan template)
//! - `GET` / `HEAD` `/api/v4/motion/videos/{task_id}/file` (raw conditional/Range)
//! - `GET` / `HEAD` `/api/v4/motion/videos/{task_id}/scenes` (finished job `scenes.json`)
//! - `GET` / `HEAD` `/api/v4/motion/videos/{task_id}/scenes/{scene_id}/file` (raw MP4)
//!
//! Dynamic fallthrough: if `<data_dir>/motion_video/jobs/{task_id}` exists with
//! missing `job.json` or `state == "running"`, returns `None` so Python's live
//! `_motion_runtime` answers authoritatively.

use crate::auth::AuthContext;
use crate::routes::{
    is_personal_deployment, parse_json_body, percent_decode_segment, query_param, require_owner_id,
    serve_conditional_file, v4_bad_request, v4_conditional_read_response, v4_not_found,
    v4_unauthorized, NativeRoutes,
};
use crate::BoxBody;
use http::{HeaderMap, Method, Response};
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::OnceLock;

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

enum MotionRoute {
    ShotRecipes,
    AudioContract,
    PollTask,
    AbortTask,
    VideoFile { task_id: String },
    Scenes { task_id: String },
    SceneFile { task_id: String, scene_id: String },
    SceneRegen { task_id: String, scene_id: String },
    SceneEdit { task_id: String, scene_id: String },
    SceneRevert { task_id: String, scene_id: String },
    SubtitleStyle { task_id: String },
}

fn match_route(path: &str) -> Option<MotionRoute> {
    if path == "/api/v4/motion/shot-recipes" {
        return Some(MotionRoute::ShotRecipes);
    }
    if path == "/api/v4/motion/audio-contract" {
        return Some(MotionRoute::AudioContract);
    }
    let rest = path.strip_prefix("/api/v4/motion/videos/")?;
    let (raw_task, tail) = rest.split_once('/')?;
    if raw_task.is_empty() {
        return None;
    }
    if raw_task == "poll" {
        if !tail.is_empty() && !tail.contains('/') {
            let _ = percent_decode_segment(tail)?;
            return Some(MotionRoute::PollTask);
        }
        return None;
    }
    if raw_task == "abort" {
        if !tail.is_empty() && !tail.contains('/') {
            let _ = percent_decode_segment(tail)?;
            return Some(MotionRoute::AbortTask);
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
                MotionRoute::AbortTask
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

enum WorkdirCheck {
    NotFound,
    Fallthrough,
    Owned(PathBuf),
}

fn resolve_finished_workdir(routes: &NativeRoutes, task_id: &str, owner_id: i64) -> WorkdirCheck {
    if !valid_id(task_id) {
        return WorkdirCheck::NotFound;
    }
    let workdir = routes
        .data_dir()
        .join("motion_video")
        .join("jobs")
        .join(task_id);
    if !workdir.is_dir() {
        return WorkdirCheck::NotFound;
    }
    let manifest_path = workdir.join("job.json");
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return WorkdirCheck::Fallthrough;
    };
    let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else {
        return WorkdirCheck::NotFound;
    };
    let manifest_uid = match manifest.get("user_id") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if manifest_uid != owner_id {
        return WorkdirCheck::NotFound;
    }
    if manifest.get("state").and_then(Value::as_str) == Some("running") {
        return WorkdirCheck::Fallthrough;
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
) -> RevisionParentCheck {
    if routes.has_recent_motion_start() {
        return RevisionParentCheck::ReadyFallthrough;
    }
    if !valid_id(task_id) {
        return RevisionParentCheck::NotFound;
    }
    let workdir = routes
        .data_dir()
        .join("motion_video")
        .join("jobs")
        .join(task_id);
    if !workdir.is_dir() {
        return RevisionParentCheck::NotFound;
    }
    let manifest_path = workdir.join("job.json");
    let Ok(text) = std::fs::read_to_string(&manifest_path) else {
        return RevisionParentCheck::NotFound;
    };
    let Ok(Value::Object(manifest)) = serde_json::from_str::<Value>(&text) else {
        return RevisionParentCheck::NotFound;
    };
    let manifest_uid = match manifest.get("user_id") {
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
        Some(Value::String(s)) => s.trim().parse::<i64>().unwrap_or(0),
        _ => 0,
    };
    if manifest_uid != owner_id {
        return RevisionParentCheck::NotFound;
    }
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

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle(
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
        MotionRoute::ShotRecipes
        | MotionRoute::AudioContract
        | MotionRoute::PollTask
        | MotionRoute::VideoFile { .. }
        | MotionRoute::Scenes { .. }
        | MotionRoute::SceneFile { .. } => {
            if !matches!(method, &Method::GET | &Method::HEAD) {
                return None;
            }
        }
        MotionRoute::AbortTask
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

    match route {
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
        MotionRoute::PollTask => {
            if routes.has_recent_motion_start() {
                return None;
            }
            Some(v4_not_found(method, "not_found", path, request_id))
        }
        MotionRoute::AbortTask => {
            if routes.has_recent_motion_start() || !is_personal_deployment() {
                return None;
            }
            Some(v4_not_found(method, "not_found", path, request_id))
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
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id) {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Fallthrough => return None,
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
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id) {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Fallthrough => return None,
                WorkdirCheck::Owned(dir) => dir,
            };
            let scenes_file = workdir.join("scenes.json");
            if !scenes_file.is_file() {
                return Some(v4_not_found(method, "scenes_not_ready", path, request_id));
            }
            let Ok(text) = std::fs::read_to_string(&scenes_file) else {
                return Some(v4_not_found(method, "scenes_not_ready", path, request_id));
            };
            let Ok(Value::Array(scenes)) = serde_json::from_str::<Value>(&text) else {
                return None;
            };
            let mut out = Vec::with_capacity(scenes.len());
            for sc in scenes {
                let Some(obj) = sc.as_object() else {
                    continue;
                };
                let sid = obj.get("id").and_then(Value::as_str).unwrap_or("");
                let scene_dir = workdir.join("scenes").join(sid);
                let has_composition = scene_dir.join("index.html").is_file();
                let has_video = scene_dir.join(format!("{sid}.mp4")).is_file();
                let has_narration = workdir.join("audio").join(format!("{sid}.wav")).is_file();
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
            let workdir = match resolve_finished_workdir(routes, &task_id, owner_id) {
                WorkdirCheck::NotFound => {
                    return Some(v4_not_found(method, "not_found", path, request_id));
                }
                WorkdirCheck::Fallthrough => return None,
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
            match check_disk_revision_parent(routes, &task_id, owner_id) {
                RevisionParentCheck::NotFound => {
                    Some(v4_not_found(method, "not_found", path, request_id))
                }
                RevisionParentCheck::NotDone => Some(v4_bad_request(
                    method,
                    "job must be done before revising a scene",
                    path,
                    request_id,
                )),
                RevisionParentCheck::ReadyFallthrough => None,
            }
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
            match check_disk_revision_parent(routes, &task_id, owner_id) {
                RevisionParentCheck::NotFound => {
                    Some(v4_not_found(method, "not_found", path, request_id))
                }
                RevisionParentCheck::NotDone => Some(v4_bad_request(
                    method,
                    "job must be done before revising a scene",
                    path,
                    request_id,
                )),
                RevisionParentCheck::ReadyFallthrough => None,
            }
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
            match check_disk_revision_parent(routes, &task_id, owner_id) {
                RevisionParentCheck::NotFound => {
                    Some(v4_not_found(method, "not_found", path, request_id))
                }
                RevisionParentCheck::NotDone => Some(v4_bad_request(
                    method,
                    "job must be done before revising a scene",
                    path,
                    request_id,
                )),
                RevisionParentCheck::ReadyFallthrough => None,
            }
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
            match check_disk_revision_parent(routes, &task_id, owner_id) {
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
            None
        }
    }
}
