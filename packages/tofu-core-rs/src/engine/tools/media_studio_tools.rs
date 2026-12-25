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

use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use tofu_media_studio::motion::{
    audio::{
        manifest_request_contract, plan_narration_scenes, DEFAULT_TAIL_PAD,
        NARRATION_MANIFEST_VERSION,
    },
    audio_cues::{audio_plan_errors, format_audio_attribution, mix_args, normalise_audio_plan},
    cinema::{
        budget::{
            load_approval_record, record_spend_and_check_budget, verify_approval_token,
            ApprovalToken, LedgerEntry, MediaSpendKind,
        },
        dispatch_cinema_op,
        narrated_deck::{render_narrated_deck, NarratedDeckRequest, SynthesizedClip},
        resolve_binary,
        typography::rasterize_html_batch_default,
        MEDIA_PROBE_TIMEOUT, MEDIA_RENDER_TIMEOUT,
    },
    concat::{normalise_transitions, transition_args, uniform_spec},
    gates::{
        check_composition_html, check_storyboard, check_text_fidelity, parse_ffmpeg_probe_output,
        parse_ffprobe_json, verify_spec,
    },
    render::{classify_failure, parse_render_elapsed},
    shot_recipes::shot_contract_errors,
    srt::{format_timestamp, parse_srt, total_span},
    subtitle::{build_ass_from_cues, style_geometry},
    timeline::{normalise_timeline_contract, timeline_contract_errors},
};
use tofu_media_studio::slides::deck_composer;

use super::command::{COMMAND_POLL_MS, REAP_GRACE_MS};
use super::command_background::{
    read_pipe_bounded_and_drain, wait_child_for_reap_grace, JoinableTask, PIPE_CAPTURE_MAX_BYTES,
};
use super::fs_ops::resolve_confined_path;
use super::media_inspect::load_sheet_as_verified_image;
use super::media_provider_exec::{ensure_regular_file_nofollow, open_regular_file_nofollow};
use super::tool_role_policy::SessionRole;
use super::MediaGenTool;
use crate::engine::types::MessageImage;

fn confined_segment_wav_path(tmp_seg_dir: &Path, seg_id: &str) -> Result<PathBuf, String> {
    if seg_id.is_empty()
        || seg_id == "."
        || seg_id.contains("..")
        || seg_id.contains('/')
        || seg_id.contains('\\')
        || seg_id.bytes().any(|b| b == 0)
    {
        return Err(format!("invalid TTS segment id {seg_id:?}"));
    }
    resolve_confined_path(tmp_seg_dir, &format!("{seg_id}.wav"))
}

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
            "cinema_render_cutlist" | "cinema_mux_av" | "cinema_compose_showcase" => {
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
        std::fs::create_dir_all(&tmp_seg_dir)
            .map_err(|e| format!("failed to create TTS temp dir: {e}"))?;
        let seg_out = confined_segment_wav_path(&tmp_seg_dir, seg_id)?;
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

fn run_media_command_bounded(
    cmd: &mut Command,
    timeout: Duration,
    max_output_bytes: usize,
    context: &str,
) -> io::Result<std::process::Output> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout_task = child
        .stdout
        .take()
        .map(|out| JoinableTask::spawn(move || read_pipe_bounded_and_drain(out, max_output_bytes)));
    let stderr_task = child
        .stderr
        .take()
        .map(|err| JoinableTask::spawn(move || read_pipe_bounded_and_drain(err, max_output_bytes)));
    let deadline = Instant::now() + timeout;
    let poll = Duration::from_millis(COMMAND_POLL_MS);
    let reap_grace = Duration::from_millis(REAP_GRACE_MS);
    let status_res = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    let _ = child.kill();
                    let _ = wait_child_for_reap_grace(&mut child, context);
                    break Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!("{context} timed out after {}ms", timeout.as_millis()),
                    ));
                }
                std::thread::sleep(remaining.min(poll));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = wait_child_for_reap_grace(&mut child, context);
                break Err(err);
            }
        }
    };
    match status_res {
        Ok(status) => {
            let join_deadline = deadline.max(Instant::now() + reap_grace);
            let stdout = stdout_task
                .and_then(|t| t.join_until(join_deadline, context, "stdout"))
                .unwrap_or_default();
            let stderr = stderr_task
                .and_then(|t| t.join_until(join_deadline, context, "stderr"))
                .unwrap_or_default();
            Ok(std::process::Output {
                status,
                stdout,
                stderr,
            })
        }
        Err(err) => {
            let join_deadline = Instant::now() + reap_grace;
            if let Some(t) = stdout_task {
                let _ = t.join_until(join_deadline, context, "stdout");
            }
            if let Some(t) = stderr_task {
                let _ = t.join_until(join_deadline, context, "stderr");
            }
            Err(err)
        }
    }
}

fn probe_media_file(path: &Path) -> Result<Value, String> {
    if !path.is_file() {
        return Err(format!("media file not found: {}", path.display()));
    }
    if let Some(ffprobe) = resolve_binary(None, "TOFU_FFPROBE_PATH", "ffprobe")
        .or_else(|| resolve_binary(None, "TOFU_FFPROBE", "ffprobe"))
    {
        let mut cmd = Command::new(&ffprobe);
        cmd.args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path);
        let out = run_media_command_bounded(
            &mut cmd,
            MEDIA_PROBE_TIMEOUT,
            PIPE_CAPTURE_MAX_BYTES,
            "media_studio_tools::ffprobe",
        )
        .map_err(|e| format!("failed to execute ffprobe: {e}"))?;
        if out.status.success() {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(spec) = parse_ffprobe_json(&stdout, true) {
                return Ok(spec);
            }
        }
    }
    if let Some(ffmpeg) = resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg")
        .or_else(|| resolve_binary(None, "TOFU_FFMPEG", "ffmpeg"))
    {
        let mut cmd = Command::new(&ffmpeg);
        cmd.args(["-hide_banner", "-i"]).arg(path);
        let out = run_media_command_bounded(
            &mut cmd,
            MEDIA_PROBE_TIMEOUT,
            PIPE_CAPTURE_MAX_BYTES,
            "media_studio_tools::ffmpeg_probe",
        )
        .map_err(|e| format!("failed to execute ffmpeg probe: {e}"))?;
        let stderr = String::from_utf8_lossy(&out.stderr);
        if let Some(spec) = parse_ffmpeg_probe_output(&stderr, true) {
            return Ok(spec);
        }
        return Err(format!(
            "unable to parse media metadata for {}: {}",
            path.display(),
            stderr.lines().take(6).collect::<Vec<_>>().join(" | ")
        ));
    }
    Err("ffprobe and ffmpeg are not installed on this host; run motion_video_env_check".into())
}

fn require_ffmpeg_binary() -> Result<PathBuf, String> {
    resolve_binary(None, "TOFU_FFMPEG_PATH", "ffmpeg")
        .or_else(|| resolve_binary(None, "TOFU_FFMPEG", "ffmpeg"))
        .ok_or_else(|| {
            "env_missing: ffmpeg is not installed on this host; run motion_video_env_check".into()
        })
}

fn parse_scenes_json(raw: &str) -> Result<Vec<Value>, String> {
    let val: Value = serde_json::from_str(raw).map_err(|e| format!("invalid scenes JSON: {e}"))?;
    if let Some(arr) = val.as_array() {
        Ok(arr.clone())
    } else if let Some(arr) = val.get("scenes").and_then(Value::as_array) {
        Ok(arr.clone())
    } else {
        Err("scenes JSON must be an array or an object with a 'scenes' array".into())
    }
}

fn atomic_tmp_path(output: &Path, tag: &str) -> PathBuf {
    let parent = output.parent().unwrap_or_else(|| Path::new("."));
    let stem = output
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("output.mp4");
    parent.join(format!(".{stem}.{tag}.{}.tmp.mp4", std::process::id()))
}

/// Native pure-Rust motion video pipeline tools:
/// `motion_video_env_check`, `motion_video_storyboard_check`, `motion_video_check`,
/// `motion_video_probe`, `motion_video_render`, `motion_video_concat`,
/// `motion_video_narrate`, and `motion_video_mux`.
pub fn run_motion_video_tool(
    workspace: &Path,
    tool_name: &str,
    args: &Value,
) -> Result<String, String> {
    run_motion_video_tool_with_media(workspace, 0, tool_name, args, None)
}

/// Media-provider-aware variant of [`run_motion_video_tool`] so `motion_video_narrate`
/// can invoke approved TTS synthesis when configured or degrade gracefully to a silent
/// alignment manifest when no TTS slot is bound.
pub fn run_motion_video_tool_with_media(
    workspace: &Path,
    owner_user_id: u64,
    tool_name: &str,
    args: &Value,
    media_provider: Option<&MediaGenTool>,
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
            let hyperframes = resolve_binary(
                args.get("hyperframes_path").and_then(Value::as_str),
                "TOFU_HYPERFRAMES_PATH",
                "hyperframes",
            );
            let chromium = tofu_browser::pdf_print::managed_chromium(workspace);
            Ok(json!({
                "ok": ffmpeg.is_some(),
                "ffmpeg": ffmpeg.map(|p| p.to_string_lossy().into_owned()),
                "ffprobe": ffprobe.map(|p| p.to_string_lossy().into_owned()),
                "blender": blender.map(|p| p.to_string_lossy().into_owned()),
                "node": node.map(|p| p.to_string_lossy().into_owned()),
                "hyperframes": hyperframes.map(|p| p.to_string_lossy().into_owned()),
                "chromium": chromium.map(|p| p.to_string_lossy().into_owned()),
                "cinema_pure_rust_ready": true,
            })
            .to_string())
        }
        "motion_video_storyboard_check" => {
            // Catalog form: {srt_path, scenes_path, tolerance?}
            if let (Some(srt_rel), Some(scenes_rel)) = (
                args.get("srt_path").and_then(Value::as_str),
                args.get("scenes_path").and_then(Value::as_str),
            ) {
                let srt_file = resolve_confined_path(workspace, srt_rel)?;
                let scenes_file = resolve_confined_path(workspace, scenes_rel)?;
                let srt_raw = std::fs::read_to_string(&srt_file)
                    .map_err(|e| format!("failed to read SRT {}: {e}", srt_file.display()))?;
                let scenes_raw = std::fs::read_to_string(&scenes_file)
                    .map_err(|e| format!("failed to read scenes {}: {e}", scenes_file.display()))?;
                let (entries, skipped) = parse_srt(&srt_raw);
                let srt_rows: Vec<Value> = entries
                    .iter()
                    .map(|e| json!({"start": e.start, "end": e.end, "text": e.text}))
                    .collect();
                let (span_start, span_end) = total_span(&srt_rows);
                let scenes = parse_scenes_json(&scenes_raw)?;
                let scenes_val = Value::Array(scenes.clone());
                let tolerance = args
                    .get("tolerance")
                    .and_then(Value::as_f64)
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .unwrap_or(0.1);
                let findings = check_storyboard(&scenes_val, [span_start, span_end], tolerance);
                let has_timeline_contract = scenes.iter().any(|s| {
                    s.get("timeline_contract_version").is_some()
                        || s.get("timeline_start_s").is_some()
                        || s.get("render_duration_s").is_some()
                });
                let timeline_errs = if has_timeline_contract {
                    timeline_contract_errors(&scenes_val)
                } else {
                    Vec::new()
                };
                let has_shot_contract = scenes.iter().any(|s| {
                    s.get("shot_contract_version").is_some()
                        || s.get("shot_recipe").is_some()
                        || s.get("narrative_role").is_some()
                });
                let shot_errors = if has_shot_contract {
                    shot_contract_errors(&scenes_val)
                } else {
                    Vec::new()
                };
                let ok = findings.is_empty()
                    && timeline_errs.is_empty()
                    && shot_errors.is_empty()
                    && skipped == 0;
                return Ok(json!({
                    "ok": ok,
                    "srt_entries": entries.len(),
                    "srt_skipped": skipped,
                    "srt_span": [span_start, span_end],
                    "tolerance": tolerance,
                    "storyboard_findings": findings,
                    "timeline_errors": timeline_errs,
                    "shot_contract_errors": shot_errors,
                })
                .to_string());
            }

            let storyboard_val: Value = if let Some(path_str) = args
                .get("path")
                .or_else(|| args.get("storyboard_path"))
                .or_else(|| args.get("scenes_path"))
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
            let has_timeline_contract = scenes_val.as_array().is_some_and(|arr| {
                arr.iter().any(|s| {
                    s.get("timeline_contract_version").is_some()
                        || s.get("timeline_start_s").is_some()
                        || s.get("render_duration_s").is_some()
                })
            });
            let timeline_errs = if has_timeline_contract {
                timeline_contract_errors(scenes_val)
            } else {
                Vec::new()
            };
            let has_shot_contract = scenes_val.as_array().is_some_and(|arr| {
                arr.iter().any(|s| {
                    s.get("shot_contract_version").is_some()
                        || s.get("shot_recipe").is_some()
                        || s.get("narrative_role").is_some()
                })
            });
            let shot_errors = if has_shot_contract {
                shot_contract_errors(scenes_val)
            } else {
                Vec::new()
            };
            Ok(json!({
                "ok": findings.is_empty() && timeline_errs.is_empty() && shot_errors.is_empty(),
                "storyboard_findings": findings,
                "timeline_errors": timeline_errs,
                "shot_contract_errors": shot_errors,
            })
            .to_string())
        }
        "motion_video_check" => {
            if let Some(project_dir_raw) = args.get("project_dir").and_then(Value::as_str) {
                let project_dir = resolve_confined_path(workspace, project_dir_raw)?;
                if !project_dir.is_dir() {
                    return Err(format!(
                        "motion_video_check project_dir not found: {}",
                        project_dir.display()
                    ));
                }
                let index_html = project_dir.join("index.html");
                if !index_html.is_file() {
                    return Err(format!(
                        "motion_video_check requires index.html inside {}",
                        project_dir.display()
                    ));
                }
                let html = std::fs::read_to_string(&index_html)
                    .map_err(|e| format!("failed to read {}: {e}", index_html.display()))?;
                let composition_findings = check_composition_html(&html);
                let mut text_fidelity_findings = Vec::new();
                if let Some(scene) = args.get("scene") {
                    text_fidelity_findings = check_text_fidelity(&html, scene);
                } else if project_dir.join("scene.json").is_file() {
                    if let Ok(raw) = std::fs::read_to_string(project_dir.join("scene.json")) {
                        if let Ok(scene_val) = serde_json::from_str::<Value>(&raw) {
                            text_fidelity_findings = check_text_fidelity(&html, &scene_val);
                        }
                    }
                }
                let continuity_path = project_dir.join("continuity.json");
                let continuity = if continuity_path.is_file() {
                    let raw = std::fs::read_to_string(&continuity_path).map_err(|e| {
                        format!("failed to read {}: {e}", continuity_path.display())
                    })?;
                    let parsed: Value = serde_json::from_str(&raw)
                        .map_err(|e| format!("invalid continuity.json: {e}"))?;
                    let handoffs = parsed
                        .get("handoffs")
                        .and_then(Value::as_array)
                        .map(Vec::len)
                        .unwrap_or(0);
                    let verified = parsed
                        .get("verified")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    json!({"present": true, "handoffs": handoffs, "verified": verified})
                } else {
                    json!({"present": false})
                };
                let ok = composition_findings.is_empty() && text_fidelity_findings.is_empty();
                let category = if ok {
                    "ok".to_owned()
                } else {
                    classify_failure("lint", &composition_findings.join("; "), "")
                };
                return Ok(json!({
                    "ok": ok,
                    "category": category,
                    "project_dir": project_dir.to_string_lossy(),
                    "composition_findings": composition_findings,
                    "text_fidelity_findings": text_fidelity_findings,
                    "continuity": continuity,
                })
                .to_string());
            }
            // Fallback: storyboard validation when path/storyboard supplied without project_dir.
            run_motion_video_tool_with_media(
                workspace,
                owner_user_id,
                "motion_video_storyboard_check",
                args,
                media_provider,
            )
        }
        "motion_video_probe" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_probe requires 'path'".to_owned())?;
            let path = resolve_confined_path(workspace, raw_path)?;
            let spec = probe_media_file(&path)?;
            Ok(json!({
                "ok": true,
                "path": path.to_string_lossy(),
                "codec": spec["codec"],
                "width": spec["width"],
                "height": spec["height"],
                "fps": spec["fps"],
                "duration": spec["duration"],
                "has_audio": spec["has_audio"],
                "spec": spec,
            })
            .to_string())
        }
        "motion_video_render" => {
            let project_dir_raw = args
                .get("project_dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_render requires 'project_dir'".to_owned())?;
            let output_raw = args
                .get("output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_render requires 'output'".to_owned())?;
            let quality = args
                .get("quality")
                .and_then(Value::as_str)
                .unwrap_or("standard");
            if !matches!(quality, "draft" | "standard" | "high") {
                return Err(format!(
                    "motion_video_render quality must be draft, standard, or high (got '{quality}')"
                ));
            }
            let fps = args.get("fps").and_then(Value::as_i64).unwrap_or(30);
            if !matches!(fps, 24 | 30 | 60) {
                return Err(format!(
                    "motion_video_render fps must be 24, 30, or 60 (got {fps})"
                ));
            }

            let project_dir = resolve_confined_path(workspace, project_dir_raw)?;
            let output_path = resolve_confined_path(workspace, output_raw)?;
            let index_html = project_dir.join("index.html");
            if !index_html.is_file() {
                return Err(format!(
                    "motion_video_render requires index.html inside {}",
                    project_dir.display()
                ));
            }
            let html = std::fs::read_to_string(&index_html)
                .map_err(|e| format!("failed to read {}: {e}", index_html.display()))?;
            let composition_findings = check_composition_html(&html);
            if !composition_findings.is_empty() {
                return Err(format!(
                    "composition gate failed ({}): {}",
                    classify_failure("lint", &composition_findings.join("; "), ""),
                    composition_findings.join("; ")
                ));
            }
            let continuity_path = project_dir.join("continuity.json");
            if continuity_path.is_file() {
                let raw = std::fs::read_to_string(&continuity_path)
                    .map_err(|e| format!("failed to read continuity.json: {e}"))?;
                let parsed: Value = serde_json::from_str(&raw)
                    .map_err(|e| format!("invalid continuity.json: {e}"))?;
                if parsed.get("verified").and_then(Value::as_bool) != Some(true) {
                    return Err(
                        "continuity_failure: continuity.json handoffs have not passed verified browser checks; run motion_video_check first"
                            .into(),
                    );
                }
            }

            let hyperframes = resolve_binary(
                args.get("hyperframes_path").and_then(Value::as_str),
                "TOFU_HYPERFRAMES_PATH",
                "hyperframes",
            )
            .ok_or_else(|| {
                "env_missing: hyperframes CLI is not installed on this host (composition pre-check passed); run motion_video_env_check or use cinema_render_cutlist for native FFmpeg rendering".to_owned()
            })?;

            if let Some(parent) = output_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create output directory: {e}"))?;
            }
            let tmp_out = atomic_tmp_path(&output_path, "render");
            let mut cmd = Command::new(&hyperframes);
            cmd.arg("render")
                .arg(&project_dir)
                .arg("--output")
                .arg(&tmp_out)
                .arg("--quality")
                .arg(quality)
                .arg("--fps")
                .arg(fps.to_string());
            let out = run_media_command_bounded(
                &mut cmd,
                MEDIA_RENDER_TIMEOUT,
                PIPE_CAPTURE_MAX_BYTES,
                "media_studio_tools::hyperframes_render",
            )
            .map_err(|e| {
                let _ = std::fs::remove_file(&tmp_out);
                format!("failed to invoke hyperframes: {e}")
            })?;
            let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
            let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
            if !out.status.success() {
                let _ = std::fs::remove_file(&tmp_out);
                let category = classify_failure("render", &stderr, &stdout);
                return Err(format!(
                    "motion_video_render failed ({category}): {}",
                    stderr.trim()
                ));
            }
            std::fs::rename(&tmp_out, &output_path)
                .map_err(|e| format!("failed to commit rendered MP4: {e}"))?;
            let probe = probe_media_file(&output_path)?;
            let elapsed_s = parse_render_elapsed(&stdout);
            Ok(json!({
                "ok": true,
                "output": output_path.to_string_lossy(),
                "quality": quality,
                "fps": fps,
                "elapsed_s": elapsed_s,
                "probe": probe,
            })
            .to_string())
        }
        "motion_video_concat" => {
            let inputs_raw = args
                .get("inputs")
                .and_then(Value::as_array)
                .ok_or_else(|| "motion_video_concat requires 'inputs' array".to_owned())?;
            if inputs_raw.is_empty() {
                return Err("motion_video_concat requires at least one input clip".into());
            }
            let output_raw = args
                .get("output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_concat requires 'output'".to_owned())?;
            let output_path = resolve_confined_path(workspace, output_raw)?;

            let mut resolved_inputs = Vec::with_capacity(inputs_raw.len());
            for (idx, item) in inputs_raw.iter().enumerate() {
                let raw = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        format!("motion_video_concat input #{idx} must be a non-empty path string")
                    })?;
                let p = resolve_confined_path(workspace, raw)?;
                if !p.is_file() {
                    return Err(format!(
                        "motion_video_concat input not found: {}",
                        p.display()
                    ));
                }
                resolved_inputs.push(p);
            }

            let transitions = normalise_transitions(args.get("transitions"), resolved_inputs.len())
                .map_err(|e| e.to_string())?;
            let ffmpeg = require_ffmpeg_binary()?;
            let mut probes = Vec::with_capacity(resolved_inputs.len());
            for p in &resolved_inputs {
                probes.push(probe_media_file(p)?);
            }

            let has_overlap = transitions
                .iter()
                .any(|t| t["duration_s"].as_f64().unwrap_or(0.0) > 0.0);
            let is_uniform = uniform_spec(&probes);

            if let Some(parent) = output_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create output directory: {e}"))?;
            }
            let tmp_out = atomic_tmp_path(&output_path, "concat");
            let tmp_out_str = tmp_out.to_string_lossy().into_owned();
            let input_strs: Vec<String> = resolved_inputs
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();

            let (method, expected_duration_s) = if resolved_inputs.len() == 1 {
                let mut cmd = Command::new(&ffmpeg);
                cmd.args(["-y", "-i"]).arg(&input_strs[0]).args([
                    "-c",
                    "copy",
                    "-movflags",
                    "+faststart",
                    &tmp_out_str,
                ]);
                let status = run_media_command_bounded(
                    &mut cmd,
                    MEDIA_RENDER_TIMEOUT,
                    PIPE_CAPTURE_MAX_BYTES,
                    "media_studio_tools::ffmpeg_copy",
                )
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_out);
                    format!("failed to run ffmpeg: {e}")
                })?;
                if !status.status.success() {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(format!(
                        "ffmpeg single-clip copy failed: {}",
                        String::from_utf8_lossy(&status.stderr).trim()
                    ));
                }
                ("copy", probes[0]["duration"].as_f64().unwrap_or(0.0))
            } else if is_uniform && !has_overlap {
                let list_path = output_path
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(format!(".concat-list-{}.txt", std::process::id()));
                let mut list_body = String::new();
                for path_str in &input_strs {
                    let escaped = path_str.replace('\'', "'\\''");
                    list_body.push_str(&format!("file '{escaped}'\n"));
                }
                std::fs::write(&list_path, &list_body)
                    .map_err(|e| format!("failed to write concat list: {e}"))?;
                let mut cmd = Command::new(&ffmpeg);
                cmd.args(["-y", "-f", "concat", "-safe", "0", "-i"])
                    .arg(&list_path)
                    .args(["-c", "copy", "-movflags", "+faststart", &tmp_out_str]);
                let out_res = run_media_command_bounded(
                    &mut cmd,
                    MEDIA_RENDER_TIMEOUT,
                    PIPE_CAPTURE_MAX_BYTES,
                    "media_studio_tools::ffmpeg_concat",
                );
                let _ = std::fs::remove_file(&list_path);
                let out = out_res.map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_out);
                    format!("failed to run ffmpeg concat: {e}")
                })?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(format!(
                        "ffmpeg lossless concat failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                let total_dur: f64 = probes
                    .iter()
                    .map(|p| p["duration"].as_f64().unwrap_or(0.0))
                    .sum();
                ("copy", total_dur)
            } else {
                let ffmpeg_str = ffmpeg.to_string_lossy().into_owned();
                let (argv, expected_dur) = transition_args(
                    &ffmpeg_str,
                    &input_strs,
                    &probes,
                    &transitions,
                    &tmp_out_str,
                )
                .map_err(|e| e.to_string())?;
                let mut cmd = Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                let out = run_media_command_bounded(
                    &mut cmd,
                    MEDIA_RENDER_TIMEOUT,
                    PIPE_CAPTURE_MAX_BYTES,
                    "media_studio_tools::ffmpeg_xfade",
                )
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_out);
                    format!("failed to run ffmpeg transition concat: {e}")
                })?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(format!(
                        "ffmpeg transition concat failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                ("xfade", expected_dur)
            };

            std::fs::rename(&tmp_out, &output_path)
                .map_err(|e| format!("failed to commit concatenated MP4: {e}"))?;
            let out_probe = probe_media_file(&output_path)?;
            let expected_w = probes[0]["width"].as_i64().unwrap_or(0);
            let expected_h = probes[0]["height"].as_i64().unwrap_or(0);
            let expected_fps = probes[0]["fps"].as_f64().unwrap_or(30.0);
            let spec_errors = verify_spec(
                &out_probe,
                expected_w,
                expected_h,
                expected_fps,
                expected_duration_s,
                0.5,
                false,
            );
            Ok(json!({
                "ok": spec_errors.is_empty(),
                "output": output_path.to_string_lossy(),
                "method": method,
                "input_count": resolved_inputs.len(),
                "expected_duration_s": expected_duration_s,
                "transitions": transitions,
                "probe": out_probe,
                "spec_errors": spec_errors,
            })
            .to_string())
        }
        "motion_video_narrate" => {
            let scenes_rel = args
                .get("scenes_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_narrate requires 'scenes_path'".to_owned())?;
            let out_dir_rel = args
                .get("out_dir")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_narrate requires 'out_dir'".to_owned())?;
            let alignment = args
                .get("alignment")
                .and_then(Value::as_str)
                .unwrap_or("loose");
            if !matches!(alignment, "loose" | "strict") {
                return Err(format!(
                    "motion_video_narrate alignment must be 'loose' or 'strict' (got '{alignment}')"
                ));
            }
            let voice = args.get("voice").cloned().unwrap_or(Value::Null);
            let speed = args.get("speed").cloned().unwrap_or(Value::Null);
            let tail_pad = args
                .get("tail_pad")
                .cloned()
                .unwrap_or_else(|| json!(DEFAULT_TAIL_PAD));
            let contract = manifest_request_contract(&voice, &speed, alignment, &tail_pad)
                .map_err(|e| e.to_string())?;

            let scenes_file = resolve_confined_path(workspace, scenes_rel)?;
            let out_dir = resolve_confined_path(workspace, out_dir_rel)?;
            let scenes_raw = std::fs::read_to_string(&scenes_file)
                .map_err(|e| format!("failed to read {}: {e}", scenes_file.display()))?;
            let scenes = parse_scenes_json(&scenes_raw)?;
            let plan = plan_narration_scenes(&scenes, 400);
            if plan.get("ok").and_then(Value::as_bool) != Some(true) {
                return Err(plan
                    .get("detail")
                    .and_then(Value::as_str)
                    .unwrap_or("invalid narration storyboard")
                    .to_owned());
            }

            let (normalized_scenes, program) = normalise_timeline_contract(&scenes, None, 30.0);
            std::fs::create_dir_all(&out_dir)
                .map_err(|e| format!("failed to create out_dir {}: {e}", out_dir.display()))?;

            // Build synced SRT + ASS preview cues from the normalized timeline.
            let mut cues = Vec::with_capacity(normalized_scenes.len());
            let mut srt_text = String::new();
            for (idx, sc) in normalized_scenes.iter().enumerate() {
                let start = sc["timeline_start_s"].as_f64().unwrap_or(0.0);
                let end = sc["timeline_end_s"].as_f64().unwrap_or(start);
                let text = sc["text"].as_str().unwrap_or_default();
                if !text.trim().is_empty() {
                    cues.push(json!({"start": start, "end": end, "text": text}));
                    srt_text.push_str(&format!(
                        "{}\n{} --> {}\n{}\n\n",
                        idx + 1,
                        format_timestamp(start),
                        format_timestamp(end),
                        text
                    ));
                }
            }
            let srt_out = out_dir.join("narration.srt");
            if !srt_text.is_empty() {
                std::fs::write(&srt_out, &srt_text)
                    .map_err(|e| format!("failed to write {}: {e}", srt_out.display()))?;
            }
            let ass_preview = build_ass_from_cues(&cues, &style_geometry(1080, 1920, "MiSans", ""));

            // If a TTS provider + budget approval is explicitly provided, synthesize voiced scenes;
            // otherwise degrade gracefully per catalog contract (ok=false, degraded=true).
            let has_approved_tts = media_provider.is_some()
                && args
                    .get("quote_hash")
                    .and_then(Value::as_str)
                    .is_some_and(|s| !s.trim().is_empty())
                && args
                    .get("estimated_cost_usd")
                    .and_then(Value::as_f64)
                    .is_some();

            if !has_approved_tts {
                let manifest = json!({
                    "version": NARRATION_MANIFEST_VERSION,
                    "ok": false,
                    "degraded": true,
                    "detail": "No TTS slot or approved speech budget configured; deliver silent video or run cinema_cost_quote + generate_speech.",
                    "contract": contract,
                    "entries": plan["entries"],
                    "silent_indexes": plan["silent_indexes"],
                    "voiced_plans": plan["voiced_plans"],
                    "timeline": normalized_scenes,
                    "program": program,
                    "srt_path": srt_out.to_string_lossy(),
                    "subtitle_events": ass_preview["events"],
                });
                let manifest_path = out_dir.join("narration_manifest.json");
                std::fs::write(
                    &manifest_path,
                    serde_json::to_string_pretty(&manifest).unwrap_or_default(),
                )
                .map_err(|e| format!("failed to write narration_manifest.json: {e}"))?;
                let mut out = manifest;
                if let Some(obj) = out.as_object_mut() {
                    obj.insert(
                        "manifest_path".into(),
                        json!(manifest_path.to_string_lossy()),
                    );
                }
                return Ok(out.to_string());
            }

            let mut entries = plan["entries"].as_array().cloned().unwrap_or_default();
            let tail_pad_s = contract["tail_pad"].as_f64().unwrap_or(DEFAULT_TAIL_PAD);
            let mut overflows = Vec::new();
            for entry in &mut entries {
                let scene_id = entry["scene_id"].as_str().unwrap_or("scene");
                let text = scenes
                    .iter()
                    .find(|s| s["id"].as_str() == Some(scene_id))
                    .and_then(|s| s["text"].as_str())
                    .unwrap_or("")
                    .trim();
                if text.is_empty() {
                    continue;
                }
                let wav_path = out_dir.join(format!("{scene_id}.wav"));
                let mut tts_args = args.clone();
                if let Some(obj) = tts_args.as_object_mut() {
                    obj.insert("text".into(), json!(text));
                    obj.insert(
                        "output_path".into(),
                        json!(wav_path
                            .strip_prefix(workspace)
                            .unwrap_or(&wav_path)
                            .to_string_lossy()),
                    );
                }
                let (resp_str, _) = run_paid_media_generation_with_context(
                    workspace,
                    owner_user_id,
                    SessionRole::Unspecified,
                    &[],
                    "generate_speech",
                    &tts_args,
                    media_provider,
                )?;
                let resp: Value = serde_json::from_str(&resp_str).unwrap_or_else(|_| json!({}));
                let audio_dur = resp["duration_s"]
                    .as_f64()
                    .or_else(|| {
                        probe_media_file(&wav_path)
                            .ok()
                            .and_then(|p| p["duration"].as_f64())
                    })
                    .unwrap_or(0.0);
                let srt_dur = entry["srt_duration"].as_f64().unwrap_or(0.0);
                let target_dur = if alignment == "loose" {
                    srt_dur.max(audio_dur + tail_pad_s)
                } else {
                    srt_dur
                };
                let overflow = (audio_dur - srt_dur).max(0.0);
                if alignment == "strict" && overflow > 0.05 {
                    overflows.push(json!({
                        "scene_id": scene_id,
                        "audio_duration": audio_dur,
                        "srt_duration": srt_dur,
                        "overflow": overflow,
                    }));
                }
                entry["wav"] = json!(wav_path.to_string_lossy());
                entry["audio_duration"] = json!(audio_dur);
                entry["target_duration"] = json!(target_dur);
                entry["overflow"] = json!(overflow);
            }
            let manifest_path = out_dir.join("narration_manifest.json");
            let manifest = json!({
                "version": NARRATION_MANIFEST_VERSION,
                "ok": overflows.is_empty(),
                "degraded": false,
                "contract": contract,
                "entries": entries,
                "overflows": overflows,
                "timeline": normalized_scenes,
                "program": program,
                "srt_path": srt_out.to_string_lossy(),
                "manifest_path": manifest_path.to_string_lossy(),
            });
            std::fs::write(
                &manifest_path,
                serde_json::to_string_pretty(&manifest).unwrap_or_default(),
            )
            .map_err(|e| format!("failed to write narration_manifest.json: {e}"))?;
            Ok(manifest.to_string())
        }
        "motion_video_mux" => {
            let video_rel = args
                .get("video")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_mux requires 'video'".to_owned())?;
            let output_rel = args
                .get("output")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "motion_video_mux requires 'output'".to_owned())?;
            let video_path = resolve_confined_path(workspace, video_rel)?;
            let output_path = resolve_confined_path(workspace, output_rel)?;
            if !video_path.is_file() {
                return Err(format!(
                    "motion_video_mux video not found: {}",
                    video_path.display()
                ));
            }
            let audio_path = match args
                .get("audio")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => {
                    let p = resolve_confined_path(workspace, raw)?;
                    if !p.is_file() {
                        return Err(format!("motion_video_mux audio not found: {}", p.display()));
                    }
                    Some(p)
                }
                None => None,
            };
            let audio_plan_path = match args
                .get("audio_plan_path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => Some(resolve_confined_path(workspace, raw)?),
                None => None,
            };
            if audio_plan_path.is_none() && audio_path.is_none() {
                return Err("motion_video_mux requires either 'audio' or 'audio_plan_path'".into());
            }

            let ffmpeg = require_ffmpeg_binary()?;
            let video_probe = probe_media_file(&video_path)?;
            let program_duration = video_probe["duration"]
                .as_f64()
                .filter(|d| d.is_finite() && *d > 0.0)
                .ok_or_else(|| "motion_video_mux could not determine video duration".to_owned())?;

            if let Some(parent) = output_path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("failed to create output directory: {e}"))?;
            }
            let tmp_out = atomic_tmp_path(&output_path, "mux");
            let tmp_out_str = tmp_out.to_string_lossy().into_owned();
            let ffmpeg_str = ffmpeg.to_string_lossy().into_owned();
            let video_str = video_path.to_string_lossy().into_owned();
            let audio_str = audio_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();

            let mut plan_receipt = Value::Null;
            let mut attribution_path_out = Value::Null;

            if let Some(plan_file) = audio_plan_path {
                let raw_plan = std::fs::read_to_string(&plan_file).map_err(|e| {
                    format!("failed to read audio plan {}: {e}", plan_file.display())
                })?;
                let plan_val: Value = serde_json::from_str(&raw_plan)
                    .map_err(|e| format!("invalid audio_plan JSON: {e}"))?;
                let scenes_norm = if let Some(scenes_rel) = args
                    .get("scenes_path")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let sp = resolve_confined_path(workspace, scenes_rel)?;
                    let raw_sc = std::fs::read_to_string(&sp)
                        .map_err(|e| format!("failed to read scenes_path {}: {e}", sp.display()))?;
                    let parsed = parse_scenes_json(&raw_sc)?;
                    normalise_timeline_contract(&parsed, None, 30.0).0
                } else {
                    Vec::new()
                };
                let base_dir = plan_file
                    .parent()
                    .unwrap_or(workspace)
                    .to_string_lossy()
                    .into_owned();
                let out_parent = output_path.parent().unwrap_or(workspace);
                let stage_dir = out_parent
                    .join(".audio-stage")
                    .to_string_lossy()
                    .into_owned();
                let norm_plan = normalise_audio_plan(
                    &plan_val,
                    &scenes_norm,
                    &base_dir,
                    &stage_dir,
                    program_duration,
                )
                .map_err(|e| e.to_string())?;
                let plan_errs = audio_plan_errors(Some(&norm_plan));
                if !plan_errs.is_empty() {
                    return Err(format!("invalid audio plan: {}", plan_errs.join("; ")));
                }
                let (argv, _filter) = mix_args(
                    &ffmpeg_str,
                    &video_str,
                    &audio_str,
                    &norm_plan,
                    &tmp_out_str,
                )
                .map_err(|e| e.to_string())?;
                let mut cmd = Command::new(&argv[0]);
                cmd.args(&argv[1..]);
                let out = run_media_command_bounded(
                    &mut cmd,
                    MEDIA_RENDER_TIMEOUT,
                    PIPE_CAPTURE_MAX_BYTES,
                    "media_studio_tools::ffmpeg_audio_mix",
                )
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_out);
                    format!("failed to run ffmpeg audio mix: {e}")
                })?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(format!(
                        "ffmpeg audio_plan mux failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
                let emitted_plan = out_parent.join("audio_plan.json");
                let _ = std::fs::write(
                    &emitted_plan,
                    serde_json::to_string_pretty(&norm_plan).unwrap_or_default(),
                );
                let attr_text = format_audio_attribution(&norm_plan);
                let attr_path = out_parent.join("audio_attribution.txt");
                let _ = std::fs::write(&attr_path, &attr_text);
                plan_receipt = norm_plan;
                attribution_path_out = json!(attr_path.to_string_lossy());
            } else {
                let loudnorm = args
                    .get("loudnorm")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                let mut cmd = Command::new(&ffmpeg);
                cmd.args(["-y", "-i", &video_str, "-i", &audio_str])
                    .args(["-map", "0:v:0", "-map", "1:a:0", "-c:v", "copy"]);
                if loudnorm {
                    cmd.args(["-af", "loudnorm=I=-14:TP=-1.5:LRA=11"]);
                }
                cmd.args([
                    "-c:a",
                    "aac",
                    "-b:a",
                    "192k",
                    "-shortest",
                    "-movflags",
                    "+faststart",
                    &tmp_out_str,
                ]);
                let out = run_media_command_bounded(
                    &mut cmd,
                    MEDIA_RENDER_TIMEOUT,
                    PIPE_CAPTURE_MAX_BYTES,
                    "media_studio_tools::ffmpeg_mux",
                )
                .map_err(|e| {
                    let _ = std::fs::remove_file(&tmp_out);
                    format!("failed to run ffmpeg mux: {e}")
                })?;
                if !out.status.success() {
                    let _ = std::fs::remove_file(&tmp_out);
                    return Err(format!(
                        "ffmpeg mux failed: {}",
                        String::from_utf8_lossy(&out.stderr).trim()
                    ));
                }
            }

            std::fs::rename(&tmp_out, &output_path)
                .map_err(|e| format!("failed to commit muxed MP4: {e}"))?;
            let out_probe = probe_media_file(&output_path)?;
            let expected_w = video_probe["width"].as_i64().unwrap_or(0);
            let expected_h = video_probe["height"].as_i64().unwrap_or(0);
            let expected_fps = video_probe["fps"].as_f64().unwrap_or(30.0);
            let spec_errors = verify_spec(
                &out_probe,
                expected_w,
                expected_h,
                expected_fps,
                program_duration,
                0.5,
                true,
            );
            Ok(json!({
                "ok": out_probe["has_audio"] == true && spec_errors.is_empty(),
                "output": output_path.to_string_lossy(),
                "has_audio": out_probe["has_audio"],
                "duration_s": out_probe["duration"],
                "probe": out_probe,
                "audio_plan": plan_receipt,
                "attribution_path": attribution_path_out,
                "spec_errors": spec_errors,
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
        "generate_music" | "generate_audio_stem" => MediaSpendKind::Audio,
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
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let resolved_ff = resolve_confined_path(workspace, ff)?;
        if let Some(expected_sha) = args
            .get("expected_first_frame_sha256")
            .and_then(Value::as_str)
        {
            let (mut file, _) =
                open_regular_file_nofollow(&resolved_ff, "generate_video first_frame_path")?;
            let mut hasher = Sha256::new();
            io::copy(&mut file, &mut hasher)
                .map_err(|e| format!("failed to read first_frame_path: {e}"))?;
            let actual = hex::encode(hasher.finalize());
            if !actual.eq_ignore_ascii_case(expected_sha) {
                return Err(format!(
                    "first_frame_path SHA-256 mismatch (expected {expected_sha}, got {actual}); re-run cinema_prepare_first_frame"
                ));
            }
        } else {
            ensure_regular_file_nofollow(&resolved_ff, "generate_video first_frame_path")?;
        }
        forwarded.insert(
            "first_frame_path".into(),
            json!(resolved_ff.to_string_lossy()),
        );
    }
    if let Some(lf) = args
        .get("last_frame_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let resolved_lf = resolve_confined_path(workspace, lf)?;
        ensure_regular_file_nofollow(&resolved_lf, "generate_video last_frame_path")?;
        forwarded.insert(
            "last_frame_path".into(),
            json!(resolved_lf.to_string_lossy()),
        );
    }
    if let Some(refs_val) = args.get("reference_images").filter(|v| !v.is_null()) {
        let refs = refs_val
            .as_array()
            .ok_or_else(|| format!("{tool_name} reference_images must be an array of strings"))?;
        let mut confined_refs = Vec::with_capacity(refs.len());
        for (idx, item) in refs.iter().enumerate() {
            let raw = item
                .as_str()
                .ok_or_else(|| format!("{tool_name} reference_images[{idx}] must be a string"))?;
            let trimmed = raw.trim();
            if trimmed.starts_with("data:")
                || trimmed.starts_with("http://")
                || trimmed.starts_with("https://")
                || trimmed.starts_with("masset_")
            {
                confined_refs.push(Value::String(raw.to_owned()));
            } else {
                let resolved_ref = resolve_confined_path(workspace, trimmed)?;
                ensure_regular_file_nofollow(
                    &resolved_ref,
                    &format!("{tool_name} reference_images[{idx}]"),
                )?;
                confined_refs.push(json!(resolved_ref.to_string_lossy()));
            }
        }
        forwarded.insert("reference_images".into(), Value::Array(confined_refs));
    }
    for out_key in ["output_path", "srt_path", "vtt_path"] {
        if let Some(out) = args
            .get(out_key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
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

    #[test]
    fn paid_media_generation_confines_reference_images_and_streams_first_frame_sha256() {
        use sha2::{Digest, Sha256};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        };

        let root = temp_ws("ref-confinement");
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).expect("create ws");
        std::fs::create_dir_all(ws.join("subdir")).expect("create subdir");
        let outside = root.join("outside.png");
        std::fs::write(&outside, b"\x89PNG\r\n\x1a\noutside").expect("write outside");
        let in_ws = ws.join("in_ws.png");
        let in_ws_bytes = b"\x89PNG\r\n\x1a\ninside-workspace-plate";
        std::fs::write(&in_ws, in_ws_bytes).expect("write in_ws");

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, ws.join("escape_link.png"))
                .expect("create escape symlink");
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let last_args = Arc::new(Mutex::new(serde_json::Value::Null));
        let calls_c = Arc::clone(&calls);
        let last_args_c = Arc::clone(&last_args);
        let provider: Arc<crate::engine::tools::MediaGenTool> =
            Arc::new(move |tool_name, _owner_id, args| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                *last_args_c.lock().unwrap_or_else(|e| e.into_inner()) = args.clone();
                Ok(json!({
                    "ok": true,
                    "tool": tool_name,
                    "cost_usd": 0.01,
                    "request_id": "mock-ref-req"
                }))
            });

        let qhash = "qhash-ref-confinement";
        let token = issue_approval_token(qhash, "owner-1", 10.0);
        let base_args = |refs: serde_json::Value| {
            json!({
                "prompt": "test prompt",
                "quote_hash": qhash,
                "approval_token": token,
                "estimated_cost_usd": 0.01,
                "reference_images": refs
            })
        };

        let mut rejected_cases: Vec<(&str, serde_json::Value)> = vec![
            ("abs_outside", json!(["/etc/passwd"])),
            ("parent_traversal", json!(["../outside.png"])),
            ("padded_abs_outside", json!(["  /etc/passwd  "])),
            ("non_array", json!("in_ws.png")),
            ("non_string", json!([42])),
            ("null_entry", json!([null])),
            ("directory", json!(["subdir"])),
            ("empty_entry", json!([""])),
        ];
        #[cfg(unix)]
        rejected_cases.push(("escaping_symlink", json!(["escape_link.png"])));

        for (label, refs) in rejected_cases {
            let res = super::run_paid_media_generation(
                &ws,
                1,
                "generate_image",
                &base_args(refs),
                Some(provider.as_ref()),
            );
            assert!(
                res.is_err(),
                "case '{label}' should be rejected before invoking media_provider, got: {res:?}"
            );
            assert_eq!(
                calls.load(Ordering::SeqCst),
                0,
                "case '{label}' must not invoke media_provider"
            );
        }

        let valid_refs = json!([
            "in_ws.png",
            "https://example.com/a.png",
            "http://example.com/b.png",
            "data:image/png;base64,iVBORw0=",
            "masset_abc123"
        ]);
        let expected_sha = hex::encode(Sha256::digest(in_ws_bytes));
        let ok_res = super::run_paid_media_generation(
            &ws,
            1,
            "generate_video",
            &json!({
                "prompt": "animate plate",
                "quote_hash": qhash,
                "approval_token": token,
                "estimated_cost_usd": 0.01,
                "first_frame_path": "in_ws.png",
                "expected_first_frame_sha256": expected_sha,
                "reference_images": valid_refs
            }),
            Some(provider.as_ref()),
        );
        assert!(ok_res.is_ok(), "valid refs should succeed, got: {ok_res:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let forwarded = last_args.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let canonical_in_ws = std::fs::canonicalize(&in_ws)
            .expect("canonicalize in_ws")
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            forwarded["reference_images"],
            json!([
                canonical_in_ws,
                "https://example.com/a.png",
                "http://example.com/b.png",
                "data:image/png;base64,iVBORw0=",
                "masset_abc123"
            ])
        );

        let bad_sha = super::run_paid_media_generation(
            &ws,
            1,
            "generate_video",
            &json!({
                "prompt": "animate plate",
                "quote_hash": qhash,
                "approval_token": token,
                "estimated_cost_usd": 0.01,
                "first_frame_path": "in_ws.png",
                "expected_first_frame_sha256": "0000000000000000000000000000000000000000000000000000000000000000"
            }),
            Some(provider.as_ref()),
        );
        assert!(bad_sha.is_err(), "mismatched sha256 must fail");
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn confined_segment_wav_path_rejects_traversal_and_separators() {
        let dir = temp_ws("seg-id-confinement");
        for bad in [
            "../escape",
            "a/b",
            "a\\b",
            "..",
            ".",
            "a\0b",
            "",
            "sub/../x",
        ] {
            let res = super::confined_segment_wav_path(&dir, bad);
            assert!(res.is_err(), "seg_id {bad:?} must be rejected, got {res:?}");
        }
        let ok = super::confined_segment_wav_path(&dir, "seg-01").expect("valid seg_id");
        let canon_dir = std::fs::canonicalize(&dir).expect("canonicalize dir");
        assert_eq!(ok, canon_dir.join("seg-01.wav"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    fn write_exec_script(path: &std::path::Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).expect("write script");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .expect("chmod script");
    }

    #[cfg(unix)]
    fn pid_is_alive(pid: &str) -> bool {
        std::process::Command::new("kill")
            .args(["-0", pid])
            .status()
            .is_ok_and(|s| s.success())
    }

    #[cfg(unix)]
    #[test]
    fn media_command_bounded_kills_hung_child_on_timeout() {
        let dir = temp_ws("bounded-timeout");
        let script = dir.join("hang.sh");
        let pidfile = dir.join("child.pid");
        write_exec_script(
            &script,
            &format!(
                "#!/bin/sh\nprintf '%s' \"$$\" > '{}'\nexec sleep 5\n",
                pidfile.display()
            ),
        );
        let script_clone = script.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let handle = std::thread::spawn(move || {
            let mut cmd = std::process::Command::new(&script_clone);
            let res = super::run_media_command_bounded(
                &mut cmd,
                std::time::Duration::from_millis(80),
                1024,
                "test_hang",
            );
            let _ = tx.send(res);
        });
        let received = rx.recv_timeout(std::time::Duration::from_millis(1500));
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
                    let _ = std::process::Command::new("kill")
                        .args(["-9", pid])
                        .status();
                }
                let _ = handle.join();
                let _ = std::fs::remove_dir_all(&dir);
                panic!("run_media_command_bounded did not time out hung child promptly");
            }
        };
        let err = res.expect_err("hung child must time out");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut, "err={err}");
        if let Some(pid) = recorded_pid
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        {
            assert!(!pid_is_alive(pid), "hung child pid {pid} survived timeout");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn media_command_bounded_caps_oversized_stdout_and_stderr_without_deadlocking() {
        let dir = temp_ws("bounded-output");
        let script = dir.join("chatty.sh");
        write_exec_script(
            &script,
            "#!/bin/sh\n(dd if=/dev/zero bs=4096 count=32 2>/dev/null) &\n(dd if=/dev/zero bs=4096 count=32 2>/dev/null) >&2 &\nwait\n",
        );
        let mut cmd = std::process::Command::new(&script);
        let out = super::run_media_command_bounded(
            &mut cmd,
            std::time::Duration::from_secs(5),
            64,
            "test_chatty",
        )
        .expect("chatty child should finish without deadlock");
        assert!(out.status.success());
        assert_eq!(out.stdout.len(), 64);
        assert_eq!(out.stderr.len(), 64);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
