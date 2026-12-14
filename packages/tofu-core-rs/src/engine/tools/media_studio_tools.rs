//! Live Cinema Director, Motion Video validation, and budget-gated Media Generation
//! tools wired directly into `ProductionToolPort`.
//!
//! All pure-Rust cinema analysis, anchor locking, optical-flow retiming, cut-list
//! compositing, and stem/score engines execute natively in-process via
//! `tofu_media_studio::motion::cinema`. Paid media generation tools
//! (`generate_image`, `generate_video`, `generate_audio_stem`) enforce a hard
//! pre-spend approval-token + `ledger.jsonl` budget gate BEFORE dispatching through
//! the owner-scoped `MediaGenTool` port.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_media_studio::motion::{
    cinema::{
        budget::{
            load_approval_record, record_spend_and_check_budget, verify_approval_token,
            ApprovalToken, LedgerEntry, MediaSpendKind,
        },
        dispatch_cinema_op,
        narrated_deck::{render_narrated_deck, NarratedDeckRequest, SynthesizedClip},
        resolve_binary,
        typography::rasterize_html_batch_default,
    },
    gates::check_storyboard,
    shot_recipes::shot_contract_errors,
};
use tofu_media_studio::slides::deck_composer;

use super::fs_ops::resolve_confined_path;
use super::media_inspect::load_sheet_as_verified_image;
use super::tool_role_policy::SessionRole;
use super::MediaGenTool;
use crate::engine::types::MessageImage;

/// Normalize relative file path fields in a cinema tool payload against `workspace`
/// while preserving workspace confinement.
fn resolve_payload_paths(
    workspace: &Path,
    args: &Value,
    path_keys: &[&str],
) -> Result<Value, String> {
    let mut map = args.as_object().cloned().unwrap_or_default();
    for key in path_keys {
        if let Some(raw) = map.get(*key).and_then(Value::as_str) {
            if !raw.trim().is_empty() {
                let resolved = resolve_confined_path(workspace, raw)?;
                map.insert((*key).to_string(), json!(resolved.to_string_lossy()));
            }
        }
    }
    // Also resolve `plates[].path` if present
    if let Some(plates) = map.get("plates").and_then(Value::as_array).cloned() {
        let mut resolved_plates = Vec::with_capacity(plates.len());
        for mut item in plates {
            if let Some(raw) = item.get("path").and_then(Value::as_str) {
                let resolved = resolve_confined_path(workspace, raw)?;
                if let Some(obj) = item.as_object_mut() {
                    obj.insert("path".into(), json!(resolved.to_string_lossy()));
                }
            }
            resolved_plates.push(item);
        }
        map.insert("plates".into(), Value::Array(resolved_plates));
    }
    map.entry("base_dir".to_string())
        .or_insert_with(|| json!(workspace.to_string_lossy()));
    Ok(Value::Object(map))
}

/// Execute any `cinema_*` tool natively in-process, automatically returning any
/// generated contact-sheet image (`lock_sheet`, `clip_sheet`, `lines_sheet`, `cut_sheet`)
/// for immediate vision inspection when `attach_sheet` is not explicitly `false`.
pub fn run_cinema_tool(
    workspace: &Path,
    tool_name: &str,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    run_cinema_tool_for_role(workspace, SessionRole::Unspecified, tool_name, args)
}

/// Role-aware variant of [`run_cinema_tool`] so delegated `TaskWorkerL2` sessions
/// receive Coordinator-escalation guidance instead of human-wait hints.
pub fn run_cinema_tool_for_role(
    workspace: &Path,
    session_role: SessionRole,
    tool_name: &str,
    args: &Value,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let mut resolved_args = resolve_payload_paths(
        workspace,
        args,
        &[
            "video_path",
            "rules_out",
            "lines_sheet_out",
            "lock_json_out",
            "lock_json_path",
            "sheet_out",
            "plate_path",
            "out_path",
            "clip_path",
            "out_dir",
            "cutlist_path",
            "save_version_dir",
            "out_mp4",
            "prev_video",
            "curr_video",
            "audio_path",
            "narration_path",
            "bgm_path",
            "subtitle_path",
            "spec_path",
            "out_wav",
            "stems_dir",
            "project_dir",
            "script_path",
            "output_dir",
            "blend_file",
            "base_dir",
        ],
    )?;

    // Ensure cinema_cost_quote always records quotes under a deterministic project_dir
    // inside the workspace so one-click UI approvals bind cleanly to the same directory.
    if tool_name == "cinema_cost_quote" {
        if let Some(obj) = resolved_args.as_object_mut() {
            let needs_default = obj
                .get("project_dir")
                .and_then(Value::as_str)
                .map(|s| s.trim().is_empty())
                .unwrap_or(true);
            if needs_default {
                obj.insert(
                    "project_dir".into(),
                    json!(workspace.join(".tofu_cinema").to_string_lossy()),
                );
            }
        }
    }

    let mut result = dispatch_cinema_op(tool_name, &resolved_args)?;

    // Self-guiding next-step hints so lightweight vision models (e.g. DeepSeek Flash)
    // and delegated Workers follow the exact verification discipline without a mode switch.
    if let Some(obj) = result.as_object_mut() {
        match tool_name {
            "cinema_cost_quote" => {
                let hint = if session_role == SessionRole::TaskWorkerL2 {
                    "Return this quote_hash, itemised cost, and estimated_cost_usd to your Coordinator (never ask the human directly) so the Coordinator can obtain owner approval under the canonical project's .tofu_cinema/approvals.json before resuming paid generation. Note: zero-cost local PPT/editing/compositing/local-TTS operations do NOT require budget approval."
                } else {
                    "Present this quote for owner budget approval and STOP until approval is recorded; then pass this quote_hash and estimated_cost_usd to paid tools (generate_image / generate_video / generate_audio_stem / generate_speech / slides_to_video with tts_backend='provider') or pass them to parallel Workers. Zero-cost local PPTX and local-TTS paths skip approval."
                };
                obj.entry("next_step_hint".to_string())
                    .or_insert_with(|| json!(hint));
                obj.entry("budget_mode".to_string())
                    .or_insert_with(|| json!("paid_api_quote"));
            }
            "cinema_lock_anchor" => {
                obj.entry("budget_mode".to_string())
                    .or_insert_with(|| json!("zero_cost_local"));
                obj.entry("next_step_hint".to_string()).or_insert_with(|| {
                    json!("Visually inspect the attached lock_sheet.jpg; gather candidate taste ratings if selecting hero plates, then call cinema_prepare_first_frame before any generate_video I2V call.")
                });
            }
            "cinema_render_cutlist" | "cinema_mux_av" => {
                obj.entry("budget_mode".to_string())
                    .or_insert_with(|| json!("zero_cost_local"));
                obj.entry("next_step_hint".to_string()).or_insert_with(|| {
                    json!("Check av_qa (has_audio, av_drift_s, subtitle_vtt_path) and call inspect_video on the rendered MP4 to visually verify framing, transitions, and CJK/Latin typography before delivering.")
                });
            }
            _ => {
                obj.entry("budget_mode".to_string())
                    .or_insert_with(|| json!("zero_cost_local"));
            }
        }
    }

    let attach_sheet = args
        .get("attach_sheet")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let mut staged: Option<(String, MessageImage)> = None;
    if attach_sheet {
        let sheet_path_str = result
            .get("contact_sheet")
            .or_else(|| result.get("sheet_path"))
            .or_else(|| result.get("lines_sheet"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned);
        if let Some(sp) = sheet_path_str {
            let p = Path::new(&sp);
            if let Some(img) = load_sheet_as_verified_image(p) {
                if let Some(obj) = result.as_object_mut() {
                    obj.insert("attached_sheet_for_vision".into(), json!(true));
                }
                staged = Some((format!("{tool_name} contact sheet ({sp})"), img));
            }
        }
    }

    Ok((slim_tool_receipt(result).to_string(), staged))
}

/// Keep LLM-facing deliverable tool receipts lean while full details remain persisted on disk
/// (`.pptd.json`, `.narrated.json`, `ledger.jsonl`), avoiding token bloat for Leads & Workers.
pub fn slim_tool_receipt(mut val: Value) -> Value {
    if let Some(obj) = val.as_object_mut() {
        for big_array in ["timeline_cues", "pages_outline", "slides_summary"] {
            if let Some(arr) = obj.get(big_array).and_then(Value::as_array) {
                if arr.len() > 20 {
                    let total = arr.len();
                    let head: Vec<Value> = arr.iter().take(20).cloned().collect();
                    obj.insert(big_array.to_owned(), Value::Array(head));
                    obj.insert(format!("{big_array}_total"), json!(total));
                }
            }
        }
        if let Some(arr) = obj.get("validation_findings").and_then(Value::as_array) {
            if arr.len() > 10 {
                let total = arr.len();
                let head: Vec<Value> = arr.iter().take(10).cloned().collect();
                obj.insert("validation_findings".into(), Value::Array(head));
                obj.insert("validation_findings_total".into(), json!(total));
            }
        }
    }
    val
}

/// Render and attach a multi-slide visual contact sheet (`<stem>_contact_sheet.jpg`) for an
/// editable `.pptx` deck when headless Chromium is installed on the host, enabling mandatory
/// visual QA for Workers (self-check) and Coordinators (final acceptance).
pub fn attach_deck_contact_sheet_if_possible(
    pptx_path: &Path,
    enabled: bool,
) -> Option<(String, String, MessageImage)> {
    if !enabled {
        return None;
    }
    let sidecar = deck_composer::sidecar_path_for_pptx(pptx_path);
    if !sidecar.is_file() {
        return None;
    }
    let sheet_path = pptx_path.with_extension("contact_sheet.jpg");
    let rendered = deck_composer::render_deck_contact_sheet_with(
        pptx_path,
        &sheet_path,
        None,
        480,
        rasterize_html_batch_default,
    )
    .ok()?;
    let sp = rendered
        .get("contact_sheet")
        .and_then(Value::as_str)
        .map(str::to_owned)?;
    let img = load_sheet_as_verified_image(Path::new(&sp))?;
    Some((
        sp.clone(),
        format!("Slide deck visual contact sheet ({sp})"),
        img,
    ))
}

/// One-shot deterministic `slides_to_video` tool with strict zero-cost vs paid-API separation:
/// - `tts_backend="local" | "paced"` (or `auto` with no paid TTS approval/provider): runs
///   immediately with ZERO budget approval (`budget_mode: "zero_cost_local"`).
/// - `tts_backend="provider"` (or `auto` with `quote_hash` + `media_provider`): verifies
///   pre-spend budget approval (inheriting Lead-approved `.tofu_cinema/approvals.json` across
///   worktrees) before synthesizing paid TTS segments, and automatically attaches the rendered
///   frame contact sheet for vision acceptance QA.
pub fn run_slides_to_video_with_context(
    workspace: &Path,
    owner_user_id: u64,
    session_role: SessionRole,
    fallback_approval_roots: &[PathBuf],
    args: &Value,
    media_provider: Option<&MediaGenTool>,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let resolved_args = resolve_payload_paths(
        workspace,
        args,
        &[
            "deck_path",
            "pptx_path",
            "path",
            "out_mp4",
            "output_path",
            "out_path",
            "bgm_path",
            "project_dir",
            "base_dir",
        ],
    )?;
    let req = NarratedDeckRequest::from_payload(&resolved_args, workspace)?;
    let ffmpeg = resolve_binary(
        resolved_args.get("ffmpeg_path").and_then(Value::as_str),
        "TOFU_FFMPEG_PATH",
        "ffmpeg",
    )
    .or_else(|| resolve_binary(None, "TOFU_FFMPEG", "ffmpeg"))
    .ok_or_else(|| {
        "ffmpeg binary not found on PATH, TOFU_FFMPEG_PATH, or TOFU_FFMPEG (pass ffmpeg_path explicitly if installed elsewhere)".to_string()
    })?;

    let wants_paid_provider = req.tts_backend == "provider"
        || (req.tts_backend == "auto"
            && media_provider.is_some()
            && args
                .get("quote_hash")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty()));

    let mut paid_ledger: Option<(PathBuf, String, f64, Option<f64>)> = None;
    if wants_paid_provider {
        let primary_project_dir: PathBuf = match args.get("project_dir").and_then(Value::as_str) {
            Some(dir) if !dir.trim().is_empty() => resolve_confined_path(workspace, dir)?,
            _ => workspace.join(".tofu_cinema"),
        };
        let is_worker = session_role == SessionRole::TaskWorkerL2;
        let quote_hash = args
            .get("quote_hash")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| {
                if is_worker {
                    "budget_approval_required: slides_to_video with tts_backend='provider' requires an approved 'quote_hash'. Call cinema_cost_quote and escalate to your Coordinator (or pass tts_backend='local' for zero-cost local/cached synthesis).".to_string()
                } else {
                    "budget gate refused slides_to_video (tts_backend='provider'): missing 'quote_hash'. Call cinema_cost_quote for owner approval first, or pass tts_backend='local' for zero-cost local synthesis.".to_string()
                }
            })?;
        let estimated_cost_usd = args
            .get("estimated_cost_usd")
            .and_then(Value::as_f64)
            .unwrap_or(0.05);
        let mut ledger_dir = primary_project_dir.clone();
        let token: ApprovalToken = if let Some(val) =
            args.get("approval_token").filter(|v| !v.is_null())
        {
            serde_json::from_value(val.clone()).map_err(|e| {
                format!("budget gate refused slides_to_video: invalid approval_token: {e}")
            })?
        } else {
            let mut dirs = vec![primary_project_dir];
            for root in fallback_approval_roots {
                let dot = root.join(".tofu_cinema");
                if !dirs.contains(&dot) {
                    dirs.push(dot);
                }
                if !dirs.contains(root) {
                    dirs.push(root.clone());
                }
            }
            let mut found = None;
            for d in &dirs {
                if d.is_dir() {
                    if let Ok(Some(rec)) = load_approval_record(d, quote_hash) {
                        found = Some((d.clone(), rec));
                        break;
                    }
                }
            }
            let (matched_dir, persisted) = found.ok_or_else(|| {
                if is_worker {
                    format!(
                        "budget_approval_required: slides_to_video quote_hash '{quote_hash}' is not approved yet. Escalate to your Coordinator (or use tts_backend='local' for zero-cost local synthesis)."
                    )
                } else {
                    format!(
                        "budget gate refused slides_to_video: quote_hash '{quote_hash}' has not been approved yet. Approve the quote card first, or use tts_backend='local'."
                    )
                }
            })?;
            let expected_owner = format!("user:{owner_user_id}");
            if persisted.approved_by != expected_owner {
                return Err(
                    "budget gate refused slides_to_video: approval belongs to another owner"
                        .to_string(),
                );
            }
            ledger_dir = matched_dir;
            persisted
        };
        verify_approval_token(&token, quote_hash, estimated_cost_usd)
            .map_err(|e| format!("budget gate refused slides_to_video: {e}"))?;
        let cap = args
            .get("budget_cap_usd")
            .and_then(Value::as_f64)
            .map(|c| c.min(token.max_usd))
            .or(Some(token.max_usd));
        paid_ledger = Some((ledger_dir, quote_hash.to_owned(), estimated_cost_usd, cap));
    }

    let tmp_seg_dir = req
        .out_mp4
        .parent()
        .unwrap_or(workspace)
        .join(".narrated_cache")
        .join("provider_tmp");
    let paid_calls = std::cell::Cell::new(0usize);
    let synth_cb = |seg_id: &str,
                    _speaker: Option<&str>,
                    voice: &str,
                    speed: Option<f64>,
                    instructions: Option<&str>,
                    text: &str|
     -> Result<SynthesizedClip, String> {
        let provider = media_provider.ok_or_else(|| "no TTS provider configured".to_string())?;
        let _ = std::fs::create_dir_all(&tmp_seg_dir);
        let seg_out = tmp_seg_dir.join(format!("{seg_id}.wav"));
        let mut tts_args = json!({
            "text": text,
            "voice": voice,
            "output_path": seg_out.to_string_lossy(),
        });
        if let Some(sp) = speed {
            tts_args["speed"] = json!(sp);
        }
        if let Some(ins) = instructions {
            tts_args["instructions"] = json!(ins);
        }
        if let Some(mid) = args.get("model_id").and_then(Value::as_str) {
            tts_args["model_id"] = json!(mid);
        }
        if let Some(cid) = args.get("creator_id").and_then(Value::as_str) {
            tts_args["creator_id"] = json!(cid);
        }
        let resp = provider("generate_speech", owner_user_id, &tts_args)?;
        paid_calls.set(paid_calls.get() + 1);
        let produced = resp
            .get("output_path")
            .and_then(Value::as_str)
            .map(PathBuf::from)
            .unwrap_or(seg_out);
        let bytes =
            std::fs::read(&produced).map_err(|e| format!("failed reading TTS output: {e}"))?;
        let ext = produced
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("wav")
            .to_owned();
        Ok(SynthesizedClip {
            bytes,
            ext,
            tier: "provider".to_owned(),
            provider: resp
                .get("provider")
                .and_then(Value::as_str)
                .unwrap_or("configured")
                .to_owned(),
            model: resp
                .get("model")
                .and_then(Value::as_str)
                .unwrap_or("tts")
                .to_owned(),
        })
    };

    let mut receipt = render_narrated_deck(
        &req,
        &ffmpeg,
        None,
        if wants_paid_provider && media_provider.is_some() {
            Some(&synth_cb)
        } else {
            None
        },
    )?;

    if let (Some((ledger_dir, qhash, est_usd, cap)), true) = (paid_ledger, paid_calls.get() > 0) {
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let entry = LedgerEntry {
            timestamp_ms: ts_ms,
            owner_id: owner_user_id.to_string(),
            quote_hash: qhash,
            kind: MediaSpendKind::Speech,
            creator_id: args
                .get("creator_id")
                .and_then(Value::as_str)
                .unwrap_or("configured")
                .to_owned(),
            model_id: args
                .get("model_id")
                .and_then(Value::as_str)
                .unwrap_or("tts")
                .to_owned(),
            units: paid_calls.get() as f64,
            cost_usd: est_usd,
            provider_request_id: None,
        };
        if let Ok(lr) = record_spend_and_check_budget(&ledger_dir, &entry, cap) {
            if let Some(obj) = receipt.as_object_mut() {
                obj.insert("ledger".into(), lr);
            }
        }
    }

    let mut staged = None;
    let attach_sheet = args
        .get("attach_sheet")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    if attach_sheet {
        if let Some(sp) = receipt
            .get("contact_sheet")
            .and_then(Value::as_str)
            .map(str::to_owned)
        {
            if let Some(img) = load_sheet_as_verified_image(Path::new(&sp)) {
                if let Some(obj) = receipt.as_object_mut() {
                    obj.insert("attached_sheet_for_vision".into(), json!(true));
                }
                staged = Some((format!("slides_to_video contact sheet ({sp})"), img));
            }
        }
    }

    if let Some(obj) = receipt.as_object_mut() {
        obj.insert(
            "next_step_hint".into(),
            json!("Review the attached contact sheet, av_qa (has_audio, av_drift_s), and audio_qa (integrated_lufs, ducked_buses) before delivering; users can edit any slide or re-dub any segment directly in Slide Studio / Video Theater."),
        );
    }

    Ok((slim_tool_receipt(receipt).to_string(), staged))
}

/// Native pure-Rust `motion_video_env_check`, `motion_video_storyboard_check`,
/// and `motion_video_check` tools.
pub fn run_motion_video_tool(
    workspace: &Path,
    tool_name: &str,
    args: &Value,
) -> Result<String, String> {
    match tool_name {
        "motion_video_env_check" => {
            let ffmpeg = resolve_binary(
                args.get("ffmpeg_path").and_then(Value::as_str),
                "TOFU_FFMPEG_PATH",
                "ffmpeg",
            )
            .or_else(|| resolve_binary(None, "TOFU_FFMPEG", "ffmpeg"));
            let ffprobe = resolve_binary(
                args.get("ffprobe_path").and_then(Value::as_str),
                "TOFU_FFPROBE_PATH",
                "ffprobe",
            )
            .or_else(|| resolve_binary(None, "TOFU_FFPROBE", "ffprobe"));
            let blender = resolve_binary(
                args.get("blender_path").and_then(Value::as_str),
                "TOFU_BLENDER_PATH",
                "blender",
            );
            let node = resolve_binary(None, "TOFU_NODE_PATH", "node");
            Ok(json!({
                "ok": ffmpeg.is_some(),
                "ffmpeg": ffmpeg.map(|p| p.to_string_lossy().into_owned()),
                "ffprobe": ffprobe.map(|p| p.to_string_lossy().into_owned()),
                "blender": blender.map(|p| p.to_string_lossy().into_owned()),
                "node": node.map(|p| p.to_string_lossy().into_owned()),
                "cinema_pure_rust_ready": true,
            })
            .to_string())
        }
        "motion_video_storyboard_check" | "motion_video_check" => {
            let storyboard_val: Value = if let Some(path_str) = args
                .get("path")
                .or_else(|| args.get("storyboard_path"))
                .and_then(Value::as_str)
            {
                let p = resolve_confined_path(workspace, path_str)?;
                let raw = std::fs::read_to_string(&p)
                    .map_err(|e| format!("failed to read storyboard {}: {e}", p.display()))?;
                serde_json::from_str(&raw).map_err(|e| format!("invalid storyboard JSON: {e}"))?
            } else if let Some(sb) = args.get("storyboard") {
                sb.clone()
            } else {
                args.clone()
            };

            let scenes_val = storyboard_val.get("scenes").unwrap_or(&storyboard_val);
            let findings = check_storyboard(scenes_val, [0.5, 18.0], 0.25);
            let mut shot_errors = Vec::new();
            if let Some(scenes) = scenes_val.as_array() {
                for (idx, scene) in scenes.iter().enumerate() {
                    let errs = shot_contract_errors(scene);
                    if !errs.is_empty() {
                        shot_errors.push(json!({
                            "scene_index": idx,
                            "errors": errs,
                        }));
                    }
                }
            }
            Ok(json!({
                "ok": findings.is_empty() && shot_errors.is_empty(),
                "storyboard_findings": findings,
                "shot_contract_errors": shot_errors,
            })
            .to_string())
        }
        other => Err(format!("unsupported motion_video tool '{other}'")),
    }
}

/// Execute budget-gated paid media generation (`generate_image`, `generate_video`,
/// `generate_audio_stem`, `generate_speech`). Refuses before network entry unless a valid
/// `approval_token` matching `quote_hash` is provided (or persisted by the owner under
/// `<project_dir>/approvals.json` or an inherited canonical project root) and cumulative
/// spend in `ledger.jsonl` stays within `budget_cap_usd`.
pub fn run_paid_media_generation(
    workspace: &Path,
    owner_user_id: u64,
    tool_name: &str,
    args: &Value,
    media_provider: Option<&MediaGenTool>,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    run_paid_media_generation_with_context(
        workspace,
        owner_user_id,
        SessionRole::Unspecified,
        &[],
        tool_name,
        args,
        media_provider,
    )
}

/// Role- & worktree-aware paid media generation gate. Delegated `TaskWorkerL2`
/// sessions running in isolated git worktrees automatically check `fallback_approval_roots`
/// (e.g. canonical parent project root's `.tofu_cinema/approvals.json`) so Lead-approved
/// budgets flow seamlessly to parallel Workers without deadlocking on the L2 human gate.
pub fn run_paid_media_generation_with_context(
    workspace: &Path,
    owner_user_id: u64,
    session_role: SessionRole,
    fallback_approval_roots: &[PathBuf],
    tool_name: &str,
    args: &Value,
    media_provider: Option<&MediaGenTool>,
) -> Result<(String, Option<(String, MessageImage)>), String> {
    let spend_kind = match tool_name {
        "generate_image" => MediaSpendKind::Image,
        "generate_video" => MediaSpendKind::Video,
        "generate_audio_stem" => MediaSpendKind::Audio,
        "generate_speech" => MediaSpendKind::Speech,
        other => return Err(format!("unknown media generation tool '{other}'")),
    };

    // 1. Pre-spend approval token & budget cap enforcement (hard gate).
    let primary_project_dir: PathBuf = match args.get("project_dir").and_then(Value::as_str) {
        Some(dir) if !dir.trim().is_empty() => resolve_confined_path(workspace, dir)?,
        _ => workspace.join(".tofu_cinema"),
    };
    let is_worker = session_role == SessionRole::TaskWorkerL2;
    let quote_hash = args
        .get("quote_hash")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            if is_worker {
                format!(
                    "budget_approval_required: budget gate refused {tool_name} because 'quote_hash' is missing. Call cinema_cost_quote and report the quote_hash & estimated_cost_usd to your Coordinator (never ask the human directly) so the Coordinator can obtain owner approval."
                )
            } else {
                format!(
                    "budget gate refused {tool_name}: missing 'quote_hash'. Call cinema_cost_quote first, present the itemised cost and retry ceiling to the user, wait for user approval in the UI card, and then pass the approved quote_hash."
                )
            }
        })?;
    let estimated_cost_usd = args
        .get("estimated_cost_usd")
        .and_then(Value::as_f64)
        .ok_or_else(|| {
            format!(
                "budget gate refused {tool_name}: missing numeric 'estimated_cost_usd' from cinema_cost_quote"
            )
        })?;
    let mut ledger_dir = primary_project_dir.clone();
    let token: ApprovalToken = if let Some(approval_val) =
        args.get("approval_token").filter(|v| !v.is_null())
    {
        serde_json::from_value(approval_val.clone())
            .map_err(|e| format!("budget gate refused {tool_name}: invalid approval_token: {e}"))?
    } else {
        let mut candidate_dirs = vec![primary_project_dir.clone()];
        for root in fallback_approval_roots {
            let dot = root.join(".tofu_cinema");
            if !candidate_dirs.contains(&dot) {
                candidate_dirs.push(dot);
            }
            if !candidate_dirs.contains(root) {
                candidate_dirs.push(root.clone());
            }
        }
        let mut found: Option<(PathBuf, ApprovalToken)> = None;
        for dir in &candidate_dirs {
            if !dir.is_dir() {
                continue;
            }
            if let Some(rec) = load_approval_record(dir, quote_hash).map_err(|e| {
                format!("budget gate refused {tool_name}: failed reading approvals.json: {e}")
            })? {
                found = Some((dir.clone(), rec));
                break;
            }
        }
        let (matched_dir, persisted) = found.ok_or_else(|| {
            if is_worker {
                format!(
                    "budget_approval_required: budget gate refused {tool_name} because quote_hash '{quote_hash}' has not been approved yet. Report this quote_hash and estimated_cost_usd (${estimated_cost_usd:.4}) to your Coordinator (never ask the human directly) so the Coordinator can request owner approval."
                )
            } else {
                format!(
                    "budget gate refused {tool_name}: quote_hash '{quote_hash}' has not been approved yet. Ask the user to click 'Approve Budget' on the quote card (or provide a signed approval_token) before calling paid media generation."
                )
            }
        })?;
        let expected_owner = format!("user:{owner_user_id}");
        if persisted.approved_by != expected_owner {
            return Err(format!(
                "budget gate refused {tool_name}: persisted approval for '{quote_hash}' belongs to a different owner"
            ));
        }
        ledger_dir = matched_dir;
        persisted
    };
    verify_approval_token(&token, quote_hash, estimated_cost_usd)
        .map_err(|e| format!("budget gate refused {tool_name}: {e}"))?;

    let budget_cap_usd = args
        .get("budget_cap_usd")
        .and_then(Value::as_f64)
        .or(Some(token.max_usd));

    // 2. Confine workspace file path parameters & verify I2V first_frame SHA-256 binding.
    let mut forwarded = args.as_object().cloned().unwrap_or_else(Map::new);
    if let Some(ff) = args
        .get("first_frame_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let resolved_ff = resolve_confined_path(workspace, ff)?;
        if !resolved_ff.is_file() {
            return Err(format!(
                "generate_video first_frame_path not found: {}",
                resolved_ff.display()
            ));
        }
        if let Some(expected_sha) = args
            .get("expected_first_frame_sha256")
            .and_then(Value::as_str)
        {
            let bytes = std::fs::read(&resolved_ff)
                .map_err(|e| format!("failed to read first_frame_path: {e}"))?;
            let actual = hex::encode(Sha256::digest(&bytes));
            if !actual.eq_ignore_ascii_case(expected_sha) {
                return Err(format!(
                    "first_frame_path SHA-256 mismatch (expected {expected_sha}, got {actual}); re-run cinema_prepare_first_frame"
                ));
            }
        }
        forwarded.insert(
            "first_frame_path".into(),
            json!(resolved_ff.to_string_lossy()),
        );
    }
    if let Some(lf) = args
        .get("last_frame_path")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
    {
        let resolved_lf = resolve_confined_path(workspace, lf)?;
        if !resolved_lf.is_file() {
            return Err(format!(
                "generate_video last_frame_path not found: {}",
                resolved_lf.display()
            ));
        }
        forwarded.insert(
            "last_frame_path".into(),
            json!(resolved_lf.to_string_lossy()),
        );
    }
    for out_key in ["output_path", "srt_path", "vtt_path"] {
        if let Some(out) = args
            .get(out_key)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let resolved_out = resolve_confined_path(workspace, out)?;
            forwarded.insert(out_key.into(), json!(resolved_out.to_string_lossy()));
        }
    }

    // Check ledger headroom BEFORE calling provider
    let (spent_before, _) =
        tofu_media_studio::motion::cinema::budget::read_ledger_total_usd(&ledger_dir)
            .map_err(|e| format!("failed to read budget ledger: {e}"))?;
    if let Some(cap) = budget_cap_usd {
        if spent_before + estimated_cost_usd > cap + 1e-6 {
            return Err(format!(
                "budget gate refused {tool_name}: cumulative spend ${:.4} + estimated ${:.4} exceeds cap ${:.4}",
                spent_before, estimated_cost_usd, cap
            ));
        }
    }

    // 3. Dispatch through owner-scoped MediaGenTool port.
    let provider = media_provider.ok_or_else(|| {
        format!(
            "no live media provider port is bound for {tool_name}; configure an image/video/audio/tts provider in ToFu Settings or bind ProductionToolPort::with_media_provider"
        )
    })?;
    let mut provider_resp = provider(tool_name, owner_user_id, &Value::Object(forwarded))?;

    // 4. Record actual (or quoted) spend into append-only ledger.jsonl.
    let actual_cost = provider_resp
        .get("cost_usd")
        .and_then(Value::as_f64)
        .unwrap_or(estimated_cost_usd);
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let entry = LedgerEntry {
        timestamp_ms: ts_ms,
        owner_id: owner_user_id.to_string(),
        quote_hash: quote_hash.to_string(),
        kind: spend_kind,
        creator_id: args
            .get("creator_id")
            .and_then(Value::as_str)
            .unwrap_or("configured")
            .to_string(),
        model_id: args
            .get("model_id")
            .and_then(Value::as_str)
            .unwrap_or("default")
            .to_string(),
        units: args.get("count").and_then(Value::as_f64).unwrap_or(1.0),
        cost_usd: actual_cost,
        provider_request_id: provider_resp
            .get("request_id")
            .and_then(Value::as_str)
            .map(str::to_owned),
    };
    let ledger_receipt = record_spend_and_check_budget(&ledger_dir, &entry, budget_cap_usd)
        .map_err(|e| format!("spend recorded warning / budget refusal: {e}"))?;

    if let Some(obj) = provider_resp.as_object_mut() {
        obj.insert("ledger".into(), ledger_receipt);
    }

    // Optionally stage generated image directly into vision inspection loop.
    let mut staged = None;
    if tool_name == "generate_image"
        && args
            .get("attach_result")
            .and_then(Value::as_bool)
            .unwrap_or(true)
    {
        if let Some(out_str) = provider_resp.get("output_path").and_then(Value::as_str) {
            if let Some(img) = load_sheet_as_verified_image(Path::new(out_str)) {
                staged = Some((format!("generate_image output ({out_str})"), img));
            }
        }
    }

    Ok((provider_resp.to_string(), staged))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use tofu_media_studio::motion::cinema::{
        budget::issue_approval_token,
        image_ops::{save_rgb_f32, RgbF32},
    };

    use crate::engine::cancel::CancelToken;
    use crate::engine::ports::{ProviderRequest, ToolPort};
    use crate::engine::provider_wire::{self, RequestOptions};
    use crate::engine::tools::{
        registry::{effect_class_for_tool, route_for_tool, ToolRoute},
        DomainCliPool, DomainKind, ProductionToolPort,
    };
    use crate::engine::types::{EffectClass, Message, Role, ToolCall, ToolRun};
    use crate::route::RouteSpec;
    use crate::wire::Protocol;

    fn temp_ws(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("tofu-core-cinema-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp workspace");
        dir
    }

    fn write_test_plate(path: &std::path::Path) {
        let mut img = RgbF32::zeros(160, 90);
        for y in 0..90 {
            for x in 0..160 {
                let u = (x as f64 / 159.0) * 2.0 - 1.0;
                let arc = 0.45 + 0.12 * u * u;
                let yn = y as f64 / 90.0;
                img.set(
                    x,
                    y,
                    if yn < arc {
                        [0.85, 0.90, 0.96]
                    } else {
                        [0.14, 0.16, 0.22]
                    },
                );
            }
        }
        save_rgb_f32(&img, path, 95).expect("save test plate");
    }

    #[test]
    fn inspect_image_stages_verified_image_into_openai_chat_wire_payload() {
        let ws = temp_ws("inspect");
        let plate_path = ws.join("plate.png");
        write_test_plate(&plate_path);

        let port = ProductionToolPort::new(ws.clone(), 42, "task-1", None, None);
        assert_eq!(
            effect_class_for_tool("inspect_image"),
            EffectClass::ReadOnly
        );
        assert_eq!(route_for_tool("inspect_image"), Some(ToolRoute::Native));

        let call = ToolCall {
            id: "call_1".into(),
            name: "inspect_image".into(),
            arguments: json!({
                "path": "plate.png",
                "grid": true,
                "anchor_y": 0.505
            })
            .to_string(),
        };
        let run = port.run(&call, &CancelToken::new());
        match run {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "inspect_image failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["attached_for_vision"], true);
            }
            other => panic!("unexpected run: {other:?}"),
        }

        let staged = port.drain_pending_tool_images();
        assert_eq!(staged.len(), 1);
        let (caption, msg_img) = staged.into_iter().next().unwrap();
        assert!(caption.contains("plate.png"));

        // Verify the staged image encodes cleanly into Protocol::OpenAi (OpenCode Go DeepSeek wire)
        let req = ProviderRequest::new(
            "deepseek-v4.1-flash".into(),
            vec![Message {
                role: Role::User,
                content: format!("[Visual inspection output]\n{caption}"),
                images: vec![msg_img],
                is_meta: true,
                ..Message::default()
            }],
            2,
            true,
        );
        let opts = RequestOptions {
            protocol: Protocol::OpenAi,
            route: RouteSpec::plain("https://opencode.ai/zen/go/v1", "test-key"),
            max_tokens: 1024,
            temperature: None,
            tools: None,
            reasoning: None,
        };
        let prepared = provider_wire::prepare(&req, &opts).expect("prepare OpenAI wire");
        let body: serde_json::Value =
            serde_json::from_slice(&prepared.sealed.payload).expect("valid JSON wire body");
        let content = body["messages"][0]["content"]
            .as_array()
            .expect("multimodal content array");
        assert!(content.iter().any(|part| {
            part["type"] == "image_url"
                && part["image_url"]["url"]
                    .as_str()
                    .is_some_and(|u| u.starts_with("data:image/png;base64,"))
        }));

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn cinema_lock_and_budget_gated_generation_work_end_to_end() {
        let ws = temp_ws("cinema-e2e");
        let plate_path = ws.join("p1.png");
        write_test_plate(&plate_path);

        let port = ProductionToolPort::new(ws.clone(), 7, "task-2", None, None)
            .with_media_provider(Arc::new(|tool_name, owner_id, args| {
                assert_eq!(owner_id, 7);
                let out = args["output_path"].as_str().unwrap();
                let mut img = RgbF32::zeros(64, 36);
                img.set(10, 10, [0.9, 0.5, 0.2]);
                save_rgb_f32(&img, std::path::Path::new(out), 90).unwrap();
                Ok(json!({
                    "ok": true,
                    "tool": tool_name,
                    "output_path": out,
                    "cost_usd": 0.05,
                    "request_id": "mock-req-1"
                }))
            }));

        // 1. cinema_lock_anchor auto-stages lock_sheet.jpg for vision inspection
        let lock_call = ToolCall {
            id: "c_lock".into(),
            name: "cinema_lock_anchor".into(),
            arguments: json!({
                "plates": [{"name": "p1", "path": "p1.png"}],
                "lock_json_out": "lock.json",
                "sheet_out": "lock_sheet.jpg",
                "canvas_w": 320,
                "canvas_h": 180
            })
            .to_string(),
        };
        let lock_run = port.run(&lock_call, &CancelToken::new());
        match lock_run {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "cinema_lock_anchor failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["attached_sheet_for_vision"], true);
            }
            other => panic!("unexpected lock run: {other:?}"),
        }
        assert_eq!(port.drain_pending_tool_images().len(), 1);

        // 2. Paid generate_image without approval_token is REFUSED before provider call
        let unapproved = ToolCall {
            id: "c_unapproved".into(),
            name: "generate_image".into(),
            arguments: json!({
                "prompt": "architectural concrete vault",
                "output_path": "out1.png"
            })
            .to_string(),
        };
        match port.run(&unapproved, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error);
                assert!(output.contains("budget gate refused"));
            }
            other => panic!("unexpected run: {other:?}"),
        }

        // 3. Quote -> approve -> generate_image succeeds and records ledger.jsonl; second call exceeds cap -> refused
        let quote_call = ToolCall {
            id: "c_quote".into(),
            name: "cinema_cost_quote".into(),
            arguments: json!({
                "items": [{
                    "kind": "image",
                    "creator_id": "openai",
                    "model_id": "gpt-image-2",
                    "tier": "medium",
                    "count": 1
                }],
                "budget_cap_usd": 0.08
            })
            .to_string(),
        };
        let quote_json: serde_json::Value = match port.run(&quote_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "quote failed: {output}");
                serde_json::from_str(&output).unwrap()
            }
            other => panic!("unexpected quote run: {other:?}"),
        };
        let qhash = quote_json["quote_hash"].as_str().unwrap();
        let token = issue_approval_token(qhash, "owner-7", 0.08);

        let approved_call = ToolCall {
            id: "c_gen1".into(),
            name: "generate_image".into(),
            arguments: json!({
                "prompt": "clean porcelain arch",
                "output_path": "gen1.png",
                "quote_hash": qhash,
                "approval_token": token,
                "estimated_cost_usd": 0.05,
                "budget_cap_usd": 0.08,
                "project_dir": "proj"
            })
            .to_string(),
        };
        match port.run(&approved_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "approved generate_image failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ledger"]["cumulative_usd"], 0.05);
            }
            other => panic!("unexpected gen1 run: {other:?}"),
        }
        assert_eq!(port.drain_pending_tool_images().len(), 1);

        // Second call pushes spend to 0.10 > 0.08 -> refused before provider runs!
        match port.run(&approved_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error);
                assert!(output.contains("budget gate refused"));
            }
            other => panic!("unexpected gen2 run: {other:?}"),
        }

        // 4. DomainKind::MediaStudio dispatches live in-process
        let pool = DomainCliPool::new();
        match pool.run_tool(
            DomainKind::MediaStudio,
            "cinema_taste_summary",
            &json!({"ratings": [{"candidate_id": "a", "verdict": "like", "moving": true}]}),
            &CancelToken::new(),
        ) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "DomainKind::MediaStudio failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["liked"], 1);
            }
            other => panic!("unexpected domain cli run: {other:?}"),
        }

        // 5. Durable approvals.json unlocks generation with ONLY quote_hash for matching owner,
        // and refuses cross-owner persisted approvals fail-closed!
        let persisted_dir = ws.join("persisted_proj");
        let owner_token = issue_approval_token(qhash, "user:7", 0.25);
        tofu_media_studio::motion::cinema::budget::save_approval_record(
            &persisted_dir,
            &owner_token,
        )
        .unwrap();
        let disk_approved_call = ToolCall {
            id: "c_gen_disk".into(),
            name: "generate_image".into(),
            arguments: json!({
                "prompt": "clean porcelain arch disk approval",
                "output_path": "gen_disk.png",
                "quote_hash": qhash,
                "estimated_cost_usd": 0.05,
                "project_dir": "persisted_proj"
            })
            .to_string(),
        };
        match port.run(&disk_approved_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "disk-approved generate_image failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ledger"]["cumulative_usd"], 0.05);
            }
            other => panic!("unexpected disk-approved run: {other:?}"),
        }
        // Foreign owner's approval record MUST be refused fail-closed
        let foreign_dir = ws.join("foreign_proj");
        let foreign_token = issue_approval_token(qhash, "user:99", 0.25);
        tofu_media_studio::motion::cinema::budget::save_approval_record(
            &foreign_dir,
            &foreign_token,
        )
        .unwrap();
        let foreign_call = ToolCall {
            id: "c_gen_foreign".into(),
            name: "generate_image".into(),
            arguments: json!({
                "prompt": "should be refused",
                "output_path": "gen_foreign.png",
                "quote_hash": qhash,
                "estimated_cost_usd": 0.05,
                "project_dir": "foreign_proj"
            })
            .to_string(),
        };
        match port.run(&foreign_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error);
                assert!(output.contains("different owner"), "got: {output}");
            }
            other => panic!("unexpected foreign run: {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&ws);
    }

    #[test]
    fn delegated_worker_inherits_lead_budget_approval_and_escalates_when_unapproved() {
        let canonical = temp_ws("lead-canonical");
        let worktree = temp_ws("worker-wt");

        let provider: Arc<crate::engine::tools::MediaGenTool> =
            Arc::new(|tool_name, owner_id, args| {
                assert_eq!(owner_id, 7);
                assert_eq!(tool_name, "generate_speech");
                Ok(json!({
                    "ok": true,
                    "tool": tool_name,
                    "output_path": args["output_path"],
                    "cost_usd": 0.02,
                    "request_id": "tts-req-1"
                }))
            });

        // 1. Worker without approval receives Coordinator-escalation diagnostic (never human-wait)
        let worker_port = ProductionToolPort::new(worktree.clone(), 7, "w-1", None, None)
            .with_session_role(crate::engine::tools::SessionRole::TaskWorkerL2)
            .with_workspace_roots(vec![canonical.clone()], vec![])
            .with_media_provider(Arc::clone(&provider));

        let unapproved = ToolCall {
            id: "w_unapproved".into(),
            name: "generate_speech".into(),
            arguments: json!({
                "text": "Welcome to ToFu.",
                "output_path": "audio/narration.wav",
                "quote_hash": "qhash-lead-1",
                "estimated_cost_usd": 0.02
            })
            .to_string(),
        };
        match worker_port.run(&unapproved, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(is_error);
                assert!(
                    output.contains("budget_approval_required") && output.contains("Coordinator"),
                    "expected Coordinator escalation, got: {output}"
                );
            }
            other => panic!("unexpected run: {other:?}"),
        }

        // 2. Lead records owner approval in canonical `<project>/.tofu_cinema/approvals.json`
        // -> Worker in isolated worktree inherits it seamlessly and charges canonical ledger!
        let lead_token = issue_approval_token("qhash-lead-1", "user:7", 0.50);
        tofu_media_studio::motion::cinema::budget::save_approval_record(
            &canonical.join(".tofu_cinema"),
            &lead_token,
        )
        .unwrap();

        match worker_port.run(&unapproved, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(
                    !is_error,
                    "expected inherited approval to succeed: {output}"
                );
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ledger"]["cumulative_usd"], 0.02);
            }
            other => panic!("unexpected run: {other:?}"),
        }
        let (canonical_spent, count) =
            tofu_media_studio::motion::cinema::budget::read_ledger_total_usd(
                &canonical.join(".tofu_cinema"),
            )
            .unwrap();
        assert!((canonical_spent - 0.02).abs() < 1e-6 && count == 1);

        let _ = std::fs::remove_dir_all(&canonical);
        let _ = std::fs::remove_dir_all(&worktree);
    }

    #[test]
    fn editable_slides_lifecycle_and_lead_vs_worker_guardrails_work_end_to_end() {
        let ws = temp_ws("slides-lifecycle");
        let pool = Arc::new(DomainCliPool::new());

        // 1. Coordinator (Lead) CAN run slides_plan & slides_qa, CANNOT run produce_slides / patch_slides
        let lead_port = ProductionToolPort::new(ws.clone(), 7, "lead-1", None, None)
            .with_session_role(crate::engine::tools::SessionRole::ProjectCoordinatorL1)
            .with_domain_cli(Arc::clone(&pool));

        let plan_call = ToolCall {
            id: "lead_plan".into(),
            name: "slides_plan".into(),
            arguments: json!({
                "topic": "Q4 AI Product Review",
                "page_count": 4,
                "theme_preset": "midnight_tech"
            })
            .to_string(),
        };
        match lead_port.run(&plan_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "Lead slides_plan failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], true);
                assert!(v["theme_presets"].as_array().unwrap().len() >= 8);
            }
            other => panic!("unexpected lead plan run: {other:?}"),
        }

        let produce_call = ToolCall {
            id: "prod_1".into(),
            name: "produce_slides".into(),
            arguments: json!({
                "out_path": "slides/q4.pptx",
                "title": "Q4 AI Product Review",
                "theme_preset": "midnight_tech",
                "slides": [
                    {
                        "layout": "cover",
                        "title": "Q4 AI Product Review",
                        "subtitle": "Editable Native Deck",
                        "notes": "Welcome everyone to our Q4 review."
                    },
                    {
                        "layout": "kpi_grid",
                        "title": "Growth Highlights",
                        "metrics": [
                            {"value": "$4.2M", "label": "ARR", "delta": "+48%"},
                            {"value": "99.95%", "label": "Uptime", "delta": "+0.1%"}
                        ],
                        "notes": "Revenue grew forty eight percent year over year."
                    }
                ]
            })
            .to_string(),
        };
        // Lead is REFUSED before entry when attempting direct PPTX production
        match lead_port.run(&produce_call, &CancelToken::new()) {
            ToolRun::RefusedBeforeEntry { reason } => {
                assert!(reason.contains("delegate_project_work"), "got: {reason}");
            }
            other => panic!("expected Lead refusal on produce_slides, got: {other:?}"),
        }

        // 2. Writable Worker produces PPTX + .pptd.json sidecar, patches slide 2, restyles deck
        let worker_port = ProductionToolPort::new(ws.clone(), 7, "worker-1", None, None)
            .with_session_role(crate::engine::tools::SessionRole::TaskWorkerL2)
            .with_domain_cli(Arc::clone(&pool));

        match worker_port.run(&produce_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "Worker produce_slides failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], true);
                assert_eq!(v["editable"], true);
                assert_eq!(v["page_count"], 2);
                assert_eq!(v["pptx_qa"]["ok"], true);
            }
            other => panic!("unexpected worker produce run: {other:?}"),
        }
        assert!(ws.join("slides/q4.pptx").is_file());
        assert!(ws.join("slides/q4.pptd.json").is_file());

        let patch_call = ToolCall {
            id: "patch_1".into(),
            name: "patch_slides".into(),
            arguments: json!({
                "path": "slides/q4.pptx",
                "page": 1,
                "notes": "Updated executive keynote opening script."
            })
            .to_string(),
        };
        match worker_port.run(&patch_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "patch_slides failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], true);
                assert_eq!(v["pptx_qa"]["ok"], true);
            }
            other => panic!("unexpected patch run: {other:?}"),
        }

        let restyle_call = ToolCall {
            id: "restyle_1".into(),
            name: "restyle_slides".into(),
            arguments: json!({
                "path": "slides/q4.pptx",
                "theme_preset": "executive_navy"
            })
            .to_string(),
        };
        match worker_port.run(&restyle_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "restyle_slides failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], true);
                assert_eq!(v["theme_preset"], "executive_navy");
            }
            other => panic!("unexpected restyle run: {other:?}"),
        }

        // 3. Lead inspects the Worker's exported PPTX via slides_qa (read-only + visual contact sheet)
        let qa_call = ToolCall {
            id: "lead_qa".into(),
            name: "slides_qa".into(),
            arguments: json!({
                "path": "slides/q4.pptx",
                "expected_pages": 2
            })
            .to_string(),
        };
        match lead_port.run(&qa_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "Lead slides_qa failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], true);
                assert_eq!(v["editable"], true);
                assert_eq!(v["theme_preset"], "executive_navy");
                if tofu_media_studio::motion::cinema::typography::find_headless_chromium().is_some()
                {
                    assert_eq!(v["attached_sheet_for_vision"], true);
                    assert_eq!(lead_port.drain_pending_tool_images().len(), 1);
                }
            }
            other => panic!("unexpected lead qa run: {other:?}"),
        }

        // 4. Worker can undo via revert_slides; Coordinator is refused on slides_to_video & revert_slides
        let revert_call = ToolCall {
            id: "revert_1".into(),
            name: "revert_slides".into(),
            arguments: json!({
                "path": "slides/q4.pptx",
                "history_action": "undo"
            })
            .to_string(),
        };
        assert!(matches!(
            lead_port.run(&revert_call, &CancelToken::new()),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        match worker_port.run(&revert_call, &CancelToken::new()) {
            ToolRun::Finished { output, is_error } => {
                assert!(!is_error, "Worker revert_slides failed: {output}");
                let v: serde_json::Value = serde_json::from_str(&output).unwrap();
                assert_eq!(v["ok"], true);
                assert_eq!(v["history"]["can_redo"], true);
            }
            other => panic!("unexpected worker revert run: {other:?}"),
        }

        let s2v_call = ToolCall {
            id: "s2v_1".into(),
            name: "slides_to_video".into(),
            arguments: json!({
                "deck_path": "slides/q4.pptx",
                "tts_backend": "provider"
            })
            .to_string(),
        };
        assert!(matches!(
            lead_port.run(&s2v_call, &CancelToken::new()),
            ToolRun::RefusedBeforeEntry { .. }
        ));
        // Even if ffmpeg is absent or present, paid provider slides_to_video enforces approval gate or reports ffmpeg cleanly
        if tofu_media_studio::motion::cinema::resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg")
            .is_some()
        {
            match worker_port.run(&s2v_call, &CancelToken::new()) {
                ToolRun::Finished { output, is_error } => {
                    assert!(is_error);
                    assert!(output.contains("budget_approval_required"), "got: {output}");
                }
                other => panic!("unexpected worker s2v run: {other:?}"),
            }
        }

        let _ = std::fs::remove_dir_all(&ws);
    }
}
